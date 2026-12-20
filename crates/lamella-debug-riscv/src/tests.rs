//! The backend against the model Debug Module of `lamella-riscv-debug`'s `sim` feature: a hart with
//! four triggers, a system bus, and a watchdog that resets the chip when the hart is held too long
//! with it running.

use super::*;
use lamella_debug_device::program::{LocalSections, UnwindTables};
use lamella_riscv_debug::sim::{Config, EBREAK, MISA_F, Model, RAM_BASE, RESET_PC, Triggers, Watchdog};

/// The model's watchdog word, outside its RAM as a chip's watchdog registers are.
const WDT: u32 = 0x6000_9048;
/// How many DMI accesses the model's hart may stay halted with the watchdog running.
const LIMIT: u32 = 200;
/// Where the model's program runs, outside its RAM.
const CODE: u32 = 0x4200_0000;

/// Stops the model's watchdog as the hart halts and starts it again before it runs, and counts both.
#[derive(Default)]
struct StopsTheWatchdog {
    halts: u32,
    runs: u32,
}

impl HaltHook<RiscvTarget<Model>> for StopsTheWatchdog {
    fn halted(&mut self, target: &mut RiscvTarget<Model>) -> Result<(), String> {
        assert!(target.is_halted().unwrap(), "told of a halt while the hart runs");
        target.write_word(WDT, 0).map_err(|error| error.to_string())?;
        self.halts += 1;
        Ok(())
    }

    fn resuming(&mut self, target: &mut RiscvTarget<Model>) -> Result<(), String> {
        assert!(target.is_halted().unwrap(), "told of a run while the hart already runs");
        target.write_word(WDT, 1).map_err(|error| error.to_string())?;
        self.runs += 1;
        Ok(())
    }
}

/// A board whose hart runs along `path`, each run taking `run_reads` dmstatus reads to its stop.
fn board(path: Vec<u32>, run_reads: u32, limit: u32) -> Model {
    let config = Config {
        bus: Some(false),
        triggers: Triggers::MatchOnly(4),
        watchdog: Some(Watchdog { address: WDT, limit }),
        ..Config::new()
    };
    let mut model = Model::new(config);
    model.path = path;
    model.run_reads = run_reads;
    model.dpc = CODE;
    model.halted = false;
    model.havereset = true;
    model
}

fn backend(path: Vec<u32>, run_reads: u32) -> RiscvBackend<Model, StopsTheWatchdog> {
    RiscvBackend::by_address(RiscvTarget::new(board(path, run_reads, LIMIT)), StopsTheWatchdog::default())
}

/// The model, reached without [`RiscvBackend::target`], which would have the session read its
/// registers afresh.
fn model<H: HaltHook<RiscvTarget<Model>>>(backend: &mut RiscvBackend<Model, H>) -> &mut Model {
    backend.target.get_mut().dm().dmi_mut()
}

/// A board whose hart runs along consecutive instructions from [`CODE`].
fn straight_line() -> Vec<u32> {
    (0..32).map(|index| CODE + 4 * index).collect()
}

/// Polls until the run stops, at most `limit` times.
fn poll_until_stopped<H: HaltHook<RiscvTarget<Model>>>(backend: &mut RiscvBackend<Model, H>, limit: u32) -> Stop {
    for _ in 0..limit {
        match backend.poll() {
            Stop::Running => {}
            stop => return stop,
        }
    }
    panic!("the run did not stop in {limit} polls");
}

fn pc<H: HaltHook<RiscvTarget<Model>>>(backend: &mut RiscvBackend<Model, H>) -> u32 {
    backend.target().read_core_reg(32).unwrap()
}

/// Whether the model has an execute trigger armed at `address`.
fn armed_at(model: &Model, address: u32) -> bool {
    model.tdata1.iter().zip(&model.tdata2).any(|(&tdata1, &tdata2)| tdata1 & 0x4 != 0 && tdata2 == address)
}

#[test]
fn a_launch_halts_the_hart_tells_the_hook_has_ebreak_halt_and_counts_the_triggers() {
    let mut backend = backend(Vec::new(), 0);
    backend.launch().unwrap();
    assert_eq!((backend.hook().halts, backend.hook().runs), (1, 0));
    let model = model(&mut backend);
    assert!(model.halted && !model.watchdog_running);
    assert_ne!(model.dcsr & (1 << 15), 0, "dcsr.ebreakm");
    assert_eq!(backend.max_breakpoints(), Some(4));
}

#[test]
fn a_breakpoint_reached_while_running_is_found_by_a_poll_and_the_hook_stops_the_watchdog_at_that_poll() {
    let (a, b) = (CODE + 0x100, CODE + 0x200);
    let mut backend = backend(vec![a, b], 5);
    backend.set_breakpoints(&[u64::from(b)]).unwrap();
    backend.launch().unwrap();
    assert!(armed_at(model(&mut backend), b), "a breakpoint set before the launch is armed by it");
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(model(&mut backend).watchdog_running, "started again before the hart ran");
    assert!(matches!(poll_until_stopped(&mut backend, 20), Stop::Breakpoint));
    assert_eq!(pc(&mut backend), b);
    assert_eq!((backend.hook().halts, backend.hook().runs), (2, 1));
    let unguarded = model(&mut backend).most_unguarded;
    assert!(unguarded <= 6, "the hart was halted {unguarded} accesses with the watchdog running");
    let before = model(&mut backend).accesses;
    for _ in 0..LIMIT / 10 {
        let _ = backend.read_memory(u64::from(RAM_BASE), 0x100);
    }
    assert!(model(&mut backend).accesses - before > u64::from(LIMIT) * 4, "a hold several times the limit");
    assert_eq!(model(&mut backend).watchdog_resets, 0);
}

#[test]
fn a_resume_from_a_breakpoint_steps_off_it_with_the_triggers_lifted_and_runs_on_to_the_next() {
    let (a, b, c) = (CODE + 0x100, CODE + 0x200, CODE + 0x300);
    let mut backend = backend(vec![a, b, c], 3);
    backend.set_breakpoints(&[u64::from(b), u64::from(c)]).unwrap();
    backend.launch().unwrap();
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(matches!(poll_until_stopped(&mut backend, 20), Stop::Breakpoint));
    assert_eq!(pc(&mut backend), b);
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(matches!(poll_until_stopped(&mut backend, 20), Stop::Breakpoint));
    assert_eq!(pc(&mut backend), c, "the run went on past the breakpoint it was continued from");
    assert_eq!((backend.hook().halts, backend.hook().runs), (3, 2));
    let model = model(&mut backend);
    assert!(armed_at(model, b) && armed_at(model, c), "both breakpoints armed again");
}

#[test]
fn a_step_at_a_breakpoint_runs_one_instruction_and_keeps_the_watchdog_stopped() {
    let b = CODE + 0x200;
    let mut backend = backend(vec![b], 2);
    backend.set_breakpoints(&[u64::from(b)]).unwrap();
    backend.launch().unwrap();
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(matches!(poll_until_stopped(&mut backend, 20), Stop::Breakpoint));
    assert!(matches!(backend.step(), Stop::Step));
    assert_eq!(pc(&mut backend), b + 4);
    assert_eq!((backend.hook().halts, backend.hook().runs), (2, 1), "a step tells the hook nothing");
    let model = model(&mut backend);
    assert!(!model.watchdog_running);
    assert!(armed_at(model, b), "the breakpoint is armed again after the step");
}

#[test]
fn a_pause_halts_the_running_hart_and_tells_the_hook() {
    let mut backend = backend(Vec::new(), 0);
    backend.launch().unwrap();
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(matches!(backend.poll(), Stop::Running));
    assert!(backend.pause());
    assert_eq!((backend.hook().halts, backend.hook().runs), (2, 1));
    let model = model(&mut backend);
    assert!(model.halted && !model.watchdog_running);
}

#[test]
fn a_release_removes_the_breakpoints_hands_ebreak_back_starts_the_watchdog_and_turns_the_module_off() {
    let b = CODE + 0x200;
    let mut backend = backend(vec![b], 2);
    backend.set_breakpoints(&[u64::from(b)]).unwrap();
    backend.launch().unwrap();
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(matches!(poll_until_stopped(&mut backend, 20), Stop::Breakpoint));
    backend.release().unwrap();
    assert_eq!((backend.hook().halts, backend.hook().runs), (2, 2));
    let model = model(&mut backend);
    assert!(!model.halted, "running");
    assert!(model.tdata1.iter().all(|&tdata1| tdata1 & 0x4 == 0), "no trigger left armed");
    assert_eq!(model.dcsr & (1 << 15), 0, "dcsr.ebreakm handed back");
    assert!(model.watchdog_running);
    assert_eq!(model.dmcontrol & 1, 0, "dmactive cleared");
}

#[test]
fn a_release_of_a_running_hart_halts_it_only_to_let_it_go() {
    let mut backend = backend(Vec::new(), 0);
    backend.launch().unwrap();
    assert!(matches!(backend.resume(), Stop::Running));
    backend.release().unwrap();
    assert_eq!((backend.hook().halts, backend.hook().runs), (1, 1), "the hook is told of no halt it did not see");
    let model = model(&mut backend);
    assert!(!model.halted && model.watchdog_running);
    assert_eq!(model.dcsr & (1 << 15), 0);
}

#[test]
fn a_chip_that_resets_itself_ends_the_session_and_a_release_resets_it_to_run() {
    let mut backend = RiscvBackend::by_address(RiscvTarget::new(board(Vec::new(), 0, 1000)), NoHook);
    backend.launch().unwrap();
    for _ in 0..40 {
        let _ = backend.read_memory(u64::from(RAM_BASE), 0x100);
    }
    assert_eq!(model(&mut backend).watchdog_resets, 1, "held past the limit");
    let Stop::Fault(words) = backend.resume() else {
        panic!("the reset was not reported as the end of the session");
    };
    assert!(words.contains("reset itself"), "{words}");
    assert!(matches!(backend.poll(), Stop::Fault(_)), "and again at the next poll");
    assert_eq!(model(&mut backend).watchdog_resets, 1);
    backend.release().unwrap();
    let model = model(&mut backend);
    assert!(!model.halted && !model.stale, "running, and reported running");
    assert!(!model.havereset);
    assert_eq!(model.dmcontrol & 1, 0);
}

#[test]
fn breakpoints_past_the_triggers_are_kept_out_and_one_past_32_bits_is_refused() {
    let mut backend = backend(Vec::new(), 0);
    backend.launch().unwrap();
    let five: Vec<u64> = (0..5).map(|index| u64::from(CODE + 0x10 * index)).collect();
    backend.set_breakpoints(&five).unwrap();
    let model_now = model(&mut backend);
    assert_eq!((0..4).filter(|&index| armed_at(model_now, CODE + 0x10 * index)).count(), 4);
    assert!(!armed_at(model_now, CODE + 0x40));
    let refused = backend.set_breakpoints(&[1 << 32]).unwrap_err();
    assert!(refused.contains("32-bit"), "{refused}");
}

#[test]
fn registers_are_named_as_the_abi_names_them_memory_reads_between_words_and_disassembly_takes_each_length() {
    let mut target = RiscvTarget::new(board(Vec::new(), 0, LIMIT));
    let model_now = target.dm().dmi_mut();
    model_now.gprs[2] = RAM_BASE + 0x300;
    assert!(model_now.store(RAM_BASE, 0x4501, 2));
    assert!(model_now.store(RAM_BASE + 2, EBREAK & 0xFFFF, 2));
    assert!(model_now.store(RAM_BASE + 4, EBREAK >> 16, 2));
    let mut backend = RiscvBackend::by_address(target, StopsTheWatchdog::default());
    backend.launch().unwrap();
    let registers = backend.read_registers();
    assert_eq!(registers.len(), 33);
    assert_eq!((registers[0].name.as_str(), registers[2].name.as_str()), ("zero", "sp"));
    assert_eq!(registers[2].value, u64::from(RAM_BASE + 0x300));
    assert_eq!((registers[32].name.as_str(), registers[32].value), ("pc", u64::from(CODE)));
    assert_eq!(backend.read_memory(u64::from(RAM_BASE + 1), 4), vec![0x45, 0x73, 0x00, 0x10]);
    let listed = backend.disassemble(u64::from(RAM_BASE), 0, 2);
    let listed: Vec<(u64, &str)> = listed.iter().map(|line| (line.address, line.text.as_str())).collect();
    assert_eq!(listed, vec![(u64::from(RAM_BASE), "li a0, 0"), (u64::from(RAM_BASE + 2), "ebreak")]);
}

#[test]
fn a_jump_in_the_disassembly_names_the_function_it_goes_to() {
    // `outer` calls `inner` with `jal ra, +0x38` at `outer+0x08` (halted_in_inner).
    let backend = halted_in_inner(true);
    let listed = backend.disassemble(u64::from(RAM_BASE + 0x08), 0, 1);
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].address, listed[0].text.as_str()), (u64::from(RAM_BASE + 0x08), "jal 0x40800040 <inner>"));
}

#[test]
fn a_listing_that_runs_past_readable_memory_shows_what_it_could_read_and_marks_the_rest() {
    let mut target = RiscvTarget::new(board(Vec::new(), 0, LIMIT));
    let end = RAM_BASE + u32::try_from(lamella_riscv_debug::sim::RAM_LEN).unwrap();
    assert!(target.dm().dmi_mut().store(end - 2, 0x0001, 2));
    let mut backend = RiscvBackend::by_address(target, StopsTheWatchdog::default());
    backend.launch().unwrap();
    let listed = backend.disassemble(u64::from(end - 2), 0, 2);
    let listed: Vec<(u64, &str)> = listed.iter().map(|line| (line.address, line.text.as_str())).collect();
    assert_eq!(listed, vec![(u64::from(end - 2), "nop"), (u64::from(end), "????")]);
}

#[test]
fn a_program_maps_a_source_line_to_its_address_and_a_stop_back_to_its_line() {
    let program = DebugProgram {
        image: Vec::new(),
        image_base: CODE,
        lines: vec![LineRow { offset: 0, line: 10, file: 0 }, LineRow { offset: 8, line: 11, file: 0 }],
        names: vec![(0, 0x20, String::from("main"))],
        files: vec![String::from("src/main.rs")],
        entry: String::from("main"),
        frames: Vec::new(),
        locals: LocalSections::default(),
        unwind: UnwindTables::default(),
        console: None,
    };
    let mut target = RiscvTarget::new(board(Vec::new(), 0, LIMIT));
    target.dm().dmi_mut().dpc = CODE + 0xA;
    let mut backend = RiscvBackend::new(target, StopsTheWatchdog::default(), program);
    backend.launch().unwrap();
    assert_eq!(backend.resolve_source_breakpoint("C:\\work\\src\\main.rs", 11), Some(u64::from(CODE + 8)));
    assert_eq!(backend.resolve_source_breakpoint("src/main.rs", 12), None);
    let location = backend.source_location(u64::from(CODE + 0xA)).unwrap();
    assert_eq!((location.file.as_str(), location.line), ("src/main.rs", 11));
    assert!(backend.source_location(u64::from(CODE + 0x20)).is_none(), "past every function");
    let stack = backend.stack();
    assert_eq!((stack[0].name.as_str(), stack[0].line, stack[0].address), ("main", 11, u64::from(CODE + 0xA)));
    assert!(backend.has_source() && !backend.at_source_boundary());
}

/// What one iteration of a source step costs on the link, as the debug adapter runs a step in: the
/// backend's single step, then the depth, asked whether the step entered a call and again whether
/// the step is done, and whether the pc is at a statement. A source step from code no line row
/// covers runs the adapter's whole step budget of these, each access a round trip, so the count is
/// held to what it is and lowered by any change that makes a step cheaper.
#[test]
fn one_iteration_of_a_source_step_costs_no_more_dmi_accesses_than_it_did() {
    let mut backend = backend((0..64).map(|index| CODE + 4 * index).collect(), 0);
    backend.attach().unwrap();
    let mut costs = Vec::new();
    for _ in 0..4 {
        let before = model(&mut backend).accesses;
        assert!(matches!(backend.step(), Stop::Step));
        let _ = backend.depth();
        let _ = backend.depth();
        let _ = backend.at_source_boundary();
        costs.push(model(&mut backend).accesses - before);
    }
    assert!(costs[0] <= 19 && costs[1..].iter().all(|&cost| cost <= 10), "DMI accesses per iteration: {costs:?}");
}

#[test]
fn a_continue_after_single_steps_runs_on_to_a_breakpoint_further_along() {
    let b = CODE + 0x40;
    let mut backend = backend(straight_line(), 0);
    backend.set_breakpoints(&[u64::from(b)]).unwrap();
    backend.attach().unwrap();
    for _ in 0..3 {
        assert!(matches!(backend.step(), Stop::Step));
    }
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(matches!(poll_until_stopped(&mut backend, 20), Stop::Breakpoint));
    assert_eq!(pc(&mut backend), b, "a run that stops one instruction on was a step");
    assert_eq!(model(&mut backend).dcsr & (1 << 2), 0, "dcsr.step cleared");
}

#[test]
fn a_release_after_single_steps_lets_the_hart_run() {
    let mut backend = backend(straight_line(), 0);
    backend.attach().unwrap();
    for _ in 0..3 {
        assert!(matches!(backend.step(), Stop::Step));
    }
    backend.release().unwrap();
    let model = model(&mut backend);
    assert!(!model.halted, "running, not halted one instruction on");
    assert_eq!(model.dcsr & (1 << 2), 0, "dcsr.step cleared");
    assert!(model.watchdog_running);
}

#[test]
fn an_attach_clears_a_single_step_a_debugger_before_it_left_set() {
    let b = CODE + 0x40;
    let mut board = board(straight_line(), 0, LIMIT);
    board.halted = true;
    board.dcsr |= 1 << 2;
    let mut backend = RiscvBackend::by_address(RiscvTarget::new(board), StopsTheWatchdog::default());
    backend.set_breakpoints(&[u64::from(b)]).unwrap();
    backend.attach().unwrap();
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(matches!(poll_until_stopped(&mut backend, 20), Stop::Breakpoint));
    assert_eq!(pc(&mut backend), b, "the first continue ran on");
}

#[test]
fn registers_are_read_once_a_halt_and_afresh_after_a_step_a_continue_a_handover_and_a_release() {
    let b = CODE + 0x40;
    let mut backend = backend(straight_line(), 0);
    backend.set_breakpoints(&[u64::from(b)]).unwrap();
    backend.attach().unwrap();
    model(&mut backend).gprs[2] = RAM_BASE + 0x100;
    assert_eq!(backend.stack()[0].address, u64::from(CODE));
    assert_eq!(backend.depth(), (RAM_BASE + 0x100).wrapping_neg() as usize);
    let before = model(&mut backend).accesses;
    let _ = (backend.stack(), backend.depth(), backend.at_source_boundary());
    assert_eq!(model(&mut backend).accesses, before, "the pc and sp are not read again within the halt");
    let _ = (backend.read_registers(), backend.read_registers());
    assert_eq!(model(&mut backend).accesses - before, 31 * 3, "each register not read yet, read once");
    assert!(matches!(backend.step(), Stop::Step));
    assert_eq!(backend.stack()[0].address, u64::from(CODE + 4), "after the step");
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(matches!(poll_until_stopped(&mut backend, 20), Stop::Breakpoint));
    assert_eq!(backend.stack()[0].address, u64::from(b), "after the continue");
    assert_eq!(backend.depth(), (RAM_BASE + 0x100).wrapping_neg() as usize);
    backend.target().write_core_reg(2, RAM_BASE + 0x80).unwrap();
    assert_eq!(backend.depth(), (RAM_BASE + 0x80).wrapping_neg() as usize, "after a write through the target");
    assert_eq!(backend.stack()[0].address, u64::from(b));
    backend.release().unwrap();
    assert!(backend.stack().is_empty(), "the hart runs, so there is no frame to show");
}

/// `.debug_frame`'s pieces in the 32-bit format (DWARF 5, section 6.4.1), and the call-frame
/// instructions the tests use (section 6.4.2).
mod frame_table {
    /// `DW_CFA_def_cfa` sp, 0: the frame starts where the stack pointer is.
    pub const CFA_AT_SP: [u8; 3] = [0x0c, 2, 0];
    /// `DW_CFA_def_cfa_offset` 16.
    pub const CFA_16_ABOVE_SP: [u8; 2] = [0x0e, 16];
    /// `DW_CFA_offset` ra, 1: `ra` saved one data alignment (-4 bytes) below the frame address.
    pub const RA_SAVED_4_BELOW: [u8; 2] = [0x80 | 1, 1];

    /// `DW_CFA_advance_loc` by `bytes`, the code alignment being 1.
    pub const fn advance(bytes: u8) -> u8 {
        0x40 | bytes
    }

    /// A version 1 CIE: code alignment 1, data alignment -4, the return address in `ra` (x1), and
    /// `program` as its initial instructions.
    pub fn cie(program: &[u8]) -> Vec<u8> {
        let mut body = u32::MAX.to_le_bytes().to_vec();
        body.extend_from_slice(&[1, 0, 1, 0x7c, 1]);
        body.extend_from_slice(program);
        with_length(body)
    }

    /// An FDE of the CIE at section offset 0, for `length` bytes from `start`.
    pub fn fde(start: u32, length: u32, program: &[u8]) -> Vec<u8> {
        let mut body = 0u32.to_le_bytes().to_vec();
        body.extend_from_slice(&start.to_le_bytes());
        body.extend_from_slice(&length.to_le_bytes());
        body.extend_from_slice(program);
        with_length(body)
    }

    fn with_length(body: Vec<u8>) -> Vec<u8> {
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend(body);
        out
    }
}

/// Where the innermost of the three frames has its stack pointer.
const INNER_SP: u32 = RAM_BASE + 0x3E0;

/// A program of three functions in the model's RAM, `main` calling `outer` calling the leaf `inner`,
/// with its frame descriptions: `main` and `outer` push a 16-byte frame with `c.addi16sp` (two
/// bytes), then save `ra` four bytes below its top with `sw` (four), and `inner` saves nothing.
/// `outer` calls `inner` from `+0x08` and `main` calls `outer` from `+0x88`, each with a `jal`.
fn three_functions(with_frames: bool) -> DebugProgram {
    use frame_table::*;
    let prologue = [&[advance(2)][..], &CFA_16_ABOVE_SP, &[advance(4)], &RA_SAVED_4_BELOW].concat();
    let frames = if with_frames {
        [cie(&CFA_AT_SP), fde(RAM_BASE, 0x40, &prologue), fde(RAM_BASE + 0x40, 0x20, &[]), fde(RAM_BASE + 0x80, 0x40, &prologue)]
            .concat()
    } else {
        Vec::new()
    };
    let rows = [(0x00, 10), (0x08, 11), (0x0C, 12), (0x40, 20), (0x44, 21), (0x80, 30), (0x88, 31), (0x8C, 32)];
    DebugProgram {
        image: Vec::new(),
        image_base: RAM_BASE,
        lines: rows.iter().map(|&(offset, line)| LineRow { offset, line, file: 0 }).collect(),
        names: vec![(0x00, 0x40, String::from("outer")), (0x40, 0x60, String::from("inner")), (0x80, 0xC0, String::from("main"))],
        files: vec![String::from("src/main.rs")],
        entry: String::from("main"),
        frames,
        locals: LocalSections::default(),
        unwind: UnwindTables::default(),
        console: None,
    }
}

/// A backend over [`three_functions`], attached, its hart halted in `inner` at `+0x44` with the
/// stack as the two calls left it: the `ra` that `outer` saved returns into `main` at `+0x8C`, and
/// the one `main` saved is 0, the end of the stack.
fn halted_in_inner(with_frames: bool) -> RiscvBackend<Model, StopsTheWatchdog> {
    halted_in_inner_with(three_functions(with_frames))
}

/// [`halted_in_inner`] over `program`.
fn halted_in_inner_with(program: DebugProgram) -> RiscvBackend<Model, StopsTheWatchdog> {
    let target = RiscvTarget::new(board(Vec::new(), 0, LIMIT));
    let mut backend = RiscvBackend::new(target, StopsTheWatchdog::default(), program);
    backend.attach().unwrap();
    let model = model(&mut backend);
    assert!(model.store(RAM_BASE + 0x08, 0x0380_00EF, 4));
    assert!(model.store(INNER_SP + 12, RAM_BASE + 0x8C, 4));
    assert!(model.store(INNER_SP + 28, 0, 4));
    model.dpc = RAM_BASE + 0x44;
    model.gprs[1] = RAM_BASE + 0x0C;
    model.gprs[2] = INNER_SP;
    backend
}

#[test]
fn the_stack_is_unwound_through_the_frame_descriptions_with_each_outer_frame_at_its_call() {
    let backend = halted_in_inner(true);
    let stack = backend.stack();
    let frames: Vec<(&str, u32, u64)> = stack.iter().map(|frame| (frame.name.as_str(), frame.line, frame.address)).collect();
    assert_eq!(
        frames,
        vec![
            ("inner", 21, u64::from(RAM_BASE + 0x44)),
            ("outer", 11, u64::from(RAM_BASE + 0x0C)),
            ("main", 31, u64::from(RAM_BASE + 0x8C)),
        ],
        "the leaf's return address from ra, the others' from their frames, and the zero main saved ends it"
    );
    assert_eq!(backend.frame_source_location(1, u64::from(RAM_BASE + 0x0C)).map(|at| at.line), Some(11), "at the call");
    assert_eq!(backend.source_location(u64::from(RAM_BASE + 0x0C)).map(|at| at.line), Some(12), "the return address's own line");
    assert!(backend.tracks_depth());
}

#[test]
fn the_depth_is_the_frame_address_which_a_prologue_leaves_alone_and_a_call_lowers() {
    let mut backend = halted_in_inner(true);
    let in_the_leaf = backend.depth();
    assert_eq!(in_the_leaf, INNER_SP.wrapping_neg() as usize, "a leaf's frame starts at its stack pointer");
    let model = backend.target().dm().dmi_mut();
    model.dpc = RAM_BASE;
    model.gprs[2] = INNER_SP + 16;
    let at_entry = backend.depth();
    let model = backend.target().dm().dmi_mut();
    model.dpc = RAM_BASE + 0x02;
    model.gprs[2] = INNER_SP;
    assert_eq!(backend.depth(), at_entry, "the prologue's push moved sp and not the frame");
    assert!(in_the_leaf > at_entry, "the call into the leaf made it deeper");
}

#[test]
fn without_frame_descriptions_the_stack_is_the_frame_the_hart_is_in_and_the_depth_is_not_tracked() {
    let backend = halted_in_inner(false);
    let stack = backend.stack();
    assert_eq!((stack.len(), stack[0].name.as_str()), (1, "inner"));
    assert!(!backend.tracks_depth());
    assert_eq!(backend.depth(), INNER_SP.wrapping_neg() as usize, "the stack pointer stands in");
    assert!(!backend_by_address().tracks_depth());
}

#[test]
fn a_leaf_s_ra_is_its_return_address_only_where_it_follows_a_call_and_leaves_the_function() {
    let mut backend = halted_in_inner(true);
    backend.target().dm().dmi_mut().gprs[1] = RAM_BASE + 0x10;
    assert_eq!(backend.stack().len(), 1, "a leftover ra makes no frame");
    let model = backend.target().dm().dmi_mut();
    assert!(model.store(RAM_BASE + 0x44, 0x0380_00EF, 4));
    model.gprs[1] = RAM_BASE + 0x48;
    assert_eq!(backend.stack().len(), 1, "a return into the same function makes no frame");
}

#[test]
fn a_return_address_follows_a_jal_or_jalr_that_writes_ra_or_a_c_jal_or_c_jalr() {
    let mut backend = halted_in_inner(true);
    let cases = [
        (0x0380_00EF, 4, true),
        (0x0005_00E7, 4, true),
        (0x2001, 2, true),
        (0x9082, 2, true),
        (0x0380_006F, 4, false),
        (0x8082, 2, false),
        (0x9002, 2, false),
    ];
    for (index, &(instruction, length, call)) in cases.iter().enumerate() {
        let at = RAM_BASE + 0x100 + 8 * index as u32;
        let model = backend.target().dm().dmi_mut();
        assert!(model.store(at, 0, 4) && model.store(at + 4, 0, 4));
        assert!(model.store(at + 4 - length, instruction, length));
        assert_eq!(backend.follows_a_call(at + 4), call, "{instruction:#x}");
    }
}

#[test]
fn a_frame_that_starts_below_its_stack_pointer_or_a_row_read_only_in_part_ends_the_walk() {
    use frame_table::*;
    let mut program = three_functions(true);
    let prologue = [&[advance(2)][..], &CFA_16_ABOVE_SP, &[advance(4)], &RA_SAVED_4_BELOW].concat();
    program.frames =
        [cie(&CFA_AT_SP), fde(RAM_BASE, 0x40, &prologue), fde(RAM_BASE + 0x40, 0x20, &[0x12, 2, 1]), fde(RAM_BASE + 0x80, 0x40, &prologue)]
            .concat();
    let mut backend = halted_in_inner_with(program);
    assert_eq!(backend.stack().len(), 1, "a frame below its stack pointer");
    let mut program = three_functions(true);
    let truncated = [&prologue[..], &[0x3f]].concat();
    program.frames =
        [cie(&CFA_AT_SP), fde(RAM_BASE, 0x40, &truncated), fde(RAM_BASE + 0x40, 0x20, &[]), fde(RAM_BASE + 0x80, 0x40, &prologue)]
            .concat();
    backend = halted_in_inner_with(program);
    let names: Vec<String> = backend.stack().into_iter().map(|frame| frame.name).collect();
    assert_eq!(names, ["inner", "outer"], "no caller from a row read in part");
}

#[test]
fn a_call_that_ends_its_function_is_unwound_by_its_own_row() {
    use frame_table::*;
    let mut program = three_functions(true);
    let prologue = [&[advance(2)][..], &CFA_16_ABOVE_SP, &[advance(4)], &RA_SAVED_4_BELOW].concat();
    program.frames =
        [cie(&CFA_AT_SP), fde(RAM_BASE, 0x0C, &prologue), fde(RAM_BASE + 0x40, 0x20, &[]), fde(RAM_BASE + 0x80, 0x40, &prologue)]
            .concat();
    program.names[0] = (0x00, 0x0C, String::from("outer"));
    let backend = halted_in_inner_with(program);
    let names: Vec<String> = backend.stack().into_iter().map(|frame| frame.name).collect();
    assert_eq!(names, ["inner", "outer", "main"]);
}

/// [`halted_in_inner`] with the user's breakpoints at `breakpoints`, and a run from there that goes
/// on along `inner` and back into `outer` at its return address, as the leaf returning would.
fn returning_from_inner(breakpoints: &[u32]) -> RiscvBackend<Model, StopsTheWatchdog> {
    let mut backend = halted_in_inner(true);
    let addresses: Vec<u64> = breakpoints.iter().map(|&address| u64::from(address)).collect();
    backend.set_breakpoints(&addresses).unwrap();
    let model = model(&mut backend);
    model.path = [0x44, 0x48, 0x4C, 0x0C, 0x10].iter().map(|offset| RAM_BASE + offset).collect();
    model.run_reads = 5;
    backend
}

#[test]
fn a_run_to_return_runs_the_frame_to_its_return_address_and_takes_its_trigger_away() {
    let mut backend = returning_from_inner(&[]);
    assert!(matches!(backend.run_to_return(), Stop::Step));
    assert_eq!(pc(&mut backend), RAM_BASE + 0x0C);
    assert_eq!((backend.hook().halts, backend.hook().runs), (2, 1), "let go for the run, held at its stop");
    let model = model(&mut backend);
    assert!(!armed_at(model, RAM_BASE + 0x0C), "the trigger that stopped it is gone");
    assert!(!model.watchdog_running);
}

#[test]
fn a_run_to_return_stops_at_a_breakpoint_on_the_way_and_keeps_it() {
    let mut backend = returning_from_inner(&[RAM_BASE + 0x48]);
    assert!(matches!(backend.run_to_return(), Stop::Breakpoint));
    assert_eq!(pc(&mut backend), RAM_BASE + 0x48);
    let model = model(&mut backend);
    assert!(armed_at(model, RAM_BASE + 0x48) && !armed_at(model, RAM_BASE + 0x0C));
}

#[test]
fn with_no_trigger_free_a_run_to_return_or_a_step_out_leaves_the_stepping_to_the_adapter() {
    let mut backend = returning_from_inner(&[0x200, 0x204, 0x208, 0x20C].map(|offset| RAM_BASE + offset));
    assert!(matches!(backend.run_to_return(), Stop::Step));
    assert!(backend.step_out().is_none());
    assert_eq!(pc(&mut backend), RAM_BASE + 0x44, "the hart did not run");
}

#[test]
fn a_step_out_runs_to_the_caller_where_the_walk_finds_one() {
    let mut backend = returning_from_inner(&[]);
    assert!(matches!(backend.step_out(), Some(Stop::Step)));
    assert_eq!(pc(&mut backend), RAM_BASE + 0x0C);
    let mut without = halted_in_inner(false);
    assert!(without.step_out().is_none(), "no frame descriptions, so no caller");
    assert!(matches!(without.run_to_return(), Stop::Step));
    assert_eq!(pc(&mut without), RAM_BASE + 0x44);
}

#[test]
fn a_call_that_does_not_return_is_stopped_inside_after_a_bounded_wait_and_the_console_says_so() {
    let mut backend = halted_in_inner(true);
    model(&mut backend).path = vec![RAM_BASE + 0x44, RAM_BASE + 0x48];
    assert!(matches!(backend.run_to_return(), Stop::Breakpoint));
    let notes = backend.take_debug_output().unwrap_or_default();
    assert!(notes.contains("had not returned"), "{notes}");
    let model = model(&mut backend);
    assert!(model.halted && !model.watchdog_running, "stopped inside, and held");
    assert!(!armed_at(model, RAM_BASE + 0x0C));
}

fn backend_by_address() -> RiscvBackend<Model, StopsTheWatchdog> {
    backend(Vec::new(), 0)
}

/// Where the tests' console ring sits in the model's RAM, clear of the three functions and their
/// stack, and its buffer's size.
const RING: u32 = RAM_BASE + 0x200;
const RING_BUFFER: u32 = 64;

/// The ring as an image's symbol table would name it.
fn ring() -> lamella_debug_device::program::DataObject {
    lamella_debug_device::program::DataObject { address: RING, size: lamella_probe_console::HEADER + RING_BUFFER }
}

/// Writes the ring's header: `magic`, the buffer's size, the count of bytes written, and `code`.
fn ring_header(model: &mut Model, magic: u32, written: u32, code: u32) {
    for (offset, value) in [(0, magic), (4, RING_BUFFER), (8, written), (12, code)] {
        assert!(model.store(RING + offset, value, 4));
    }
}

/// Writes `bytes` into the ring's buffer from byte `from` of the count.
fn ring_bytes(model: &mut Model, from: u32, bytes: &[u8]) {
    for (index, byte) in (from..).zip(bytes) {
        assert!(model.store(RING + lamella_probe_console::HEADER + index % RING_BUFFER, u32::from(*byte), 1));
    }
}

#[test]
fn the_console_ring_is_read_while_the_hart_runs_and_its_end_ends_the_session_with_its_code() {
    let mut backend = backend(straight_line(), 1_000).with_console(ring());
    backend.launch().unwrap();
    assert_eq!(backend.take_output(), None, "a ring not set up yet is no output yet");
    ring_header(model(&mut backend), lamella_probe_console::RUNNING, 0, 0);
    assert!(matches!(backend.resume(), Stop::Running));
    ring_bytes(model(&mut backend), 0, b"hello \xC3");
    ring_header(model(&mut backend), lamella_probe_console::RUNNING, 7, 0);
    assert!(matches!(backend.poll(), Stop::Running));
    assert_eq!(backend.take_output().as_deref(), Some("hello "), "read while the hart runs, the character held back");
    ring_bytes(model(&mut backend), 7, b"\xA9!");
    ring_header(model(&mut backend), lamella_probe_console::END_MAGICS.returned, 9, 3);
    assert_eq!(backend.take_output().as_deref(), Some("\u{e9}!"));
    ring_header(model(&mut backend), 0, 0, 0);
    assert!(matches!(backend.poll(), Stop::Done), "the end the ring reported, seen by the look before");
    assert_eq!(backend.exit_code(), 3);
}

#[test]
fn a_program_the_board_stopped_ends_the_session_with_its_code_in_words() {
    let mut backend = backend(straight_line(), 1_000).with_console(ring());
    backend.launch().unwrap();
    ring_header(model(&mut backend), lamella_probe_console::END_MAGICS.aborted, 0, 0x2A);
    assert!(matches!(backend.resume(), Stop::Running));
    match backend.poll() {
        Stop::Fault(words) => assert!(words.starts_with("The program ended with code 42"), "{words}"),
        _ => panic!("the end in words was not reported as a fault"),
    }
    assert_eq!(backend.fault_exit_code(), Some(42));
}

#[test]
fn a_halt_after_the_program_ended_is_its_end_and_not_a_breakpoint() {
    let (a, b) = (CODE + 0x100, CODE + 0x200);
    let mut backend = backend(vec![a, b], 0).with_console(ring());
    backend.set_breakpoints(&[u64::from(b)]).unwrap();
    backend.launch().unwrap();
    ring_header(model(&mut backend), lamella_probe_console::END_MAGICS.returned, 0, 0);
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(model(&mut backend).halted, "the hart halted before the first poll");
    assert!(matches!(backend.poll(), Stop::Done), "the halt after the end was not reported as the end");
}

#[test]
fn a_run_to_a_return_waits_on_the_run_state_alone_and_leaves_the_ring_for_the_step_s_end() {
    let mut plain = returning_from_inner(&[]);
    let mut following = returning_from_inner(&[]).with_console(ring());
    ring_header(model(&mut following), lamella_probe_console::RUNNING, 0, 0);
    let before = (model(&mut plain).accesses, model(&mut following).accesses);
    assert!(matches!(plain.run_to_return(), Stop::Step));
    assert!(matches!(following.run_to_return(), Stop::Step));
    let costs = (model(&mut plain).accesses - before.0, model(&mut following).accesses - before.1);
    assert_eq!(costs.0, costs.1, "no look at the ring while the run was waited on");
}

#[test]
fn a_session_leaves_the_program_s_registers_as_they_were_on_a_module_that_loses_them_to_an_exception() {
    let b = CODE + 0x200;
    let mut board = board(vec![b], 2, LIMIT);
    board.config.loses_registers_on_exception = true;
    let program: [u32; 32] = core::array::from_fn(|n| if n == 0 { 0 } else { 0x5A00_0000 | n as u32 });
    board.gprs = program;
    let mut backend = RiscvBackend::by_address(RiscvTarget::new(board), StopsTheWatchdog::default());
    backend.set_breakpoints(&[u64::from(b)]).unwrap();
    backend.launch().unwrap();
    assert_eq!(model(&mut backend).gprs, program, "after the launch, which lists the triggers");
    assert!(matches!(backend.resume(), Stop::Running));
    assert!(matches!(poll_until_stopped(&mut backend, 20), Stop::Breakpoint));
    assert!(matches!(backend.step(), Stop::Step));
    assert_eq!(model(&mut backend).gprs, program, "after a step off the breakpoint, which arms it again");
    backend.set_breakpoints(&[]).unwrap();
    backend.release().unwrap();
    let model = model(&mut backend);
    assert_eq!(model.gprs, program, "after the release");
    assert!(model.exceptions <= 1, "tinfo asked once at most: {} exceptions", model.exceptions);
}

/// Where the tests' program starts: its first instruction, where the chip's boot code enters it, as
/// an ESP32-C6's ROM enters a program that boots directly from its flash.
const ENTRY: u32 = CODE + 8;

/// The addresses a boot passes from the reset vector: two in the chip's boot code, then the program
/// from its entry on.
fn boot_path() -> Vec<u32> {
    [RESET_PC + 0x100, RESET_PC + 0x200].into_iter().chain((0..16).map(|index| ENTRY + 4 * index)).collect()
}

/// A board running its program, under a session that starts the program from a reset, running on to
/// `main` where it is given; each run takes several polls to its stop, as a boot does.
fn from_reset(path: Vec<u32>, main: Option<u32>) -> RiscvBackend<Model, StopsTheWatchdog> {
    backend(path, 5).starting_from_reset(ENTRY, main)
}

#[test]
fn a_launch_from_a_reset_resets_the_chip_and_holds_the_program_at_its_entry_telling_the_hook_of_each_halt_and_the_boot() {
    let mut backend = from_reset(boot_path(), None);
    model(&mut backend).gprs[8] = 0x5A5A_5A5A;
    let (in_the_boot, breakpoint) = (RESET_PC + 0x100, ENTRY + 0x20);
    backend.set_breakpoints(&[u64::from(in_the_boot), u64::from(breakpoint)]).unwrap();
    backend.launch().unwrap();
    assert_eq!(pc(&mut backend), ENTRY);
    assert_eq!(
        (backend.hook().halts, backend.hook().runs),
        (2, 1),
        "held at the reset vector, let go for the boot, held at the entry"
    );
    let model = model(&mut backend);
    assert_eq!(model.gprs[8], 0, "the chip was reset");
    assert!(model.halted && !model.watchdog_running);
    assert!(!model.havereset, "the launch's own reset is acknowledged, so the session does not end for it");
    let unguarded = model.most_unguarded;
    assert!(unguarded <= 8, "the hart was halted {unguarded} accesses with the watchdog running");
    assert!(armed_at(model, in_the_boot) && armed_at(model, breakpoint), "the session's breakpoints are armed");
    assert!(!armed_at(model, ENTRY), "the entry's trigger is gone");
}

#[test]
fn an_attach_takes_the_program_where_it_runs_even_where_a_launch_would_start_it_from_a_reset() {
    let mut backend = from_reset(boot_path(), None);
    model(&mut backend).gprs[8] = 0x5A5A_5A5A;
    backend.attach().unwrap();
    assert_eq!(pc(&mut backend), CODE, "halted where it ran");
    assert_eq!((backend.hook().halts, backend.hook().runs), (1, 0));
    assert_eq!(model(&mut backend).gprs[8], 0x5A5A_5A5A, "the chip was not reset");
}

#[test]
fn a_boot_that_stops_before_the_entry_ends_the_launch_naming_where_it_stopped_with_the_hart_held() {
    let stray = RAM_BASE + 0x10;
    let mut backend = from_reset(vec![RESET_PC + 0x100, stray, ENTRY, ENTRY + 4], None);
    assert!(model(&mut backend).store(stray, EBREAK, 4));
    let refused = backend.launch().unwrap_err();
    assert!(refused.contains("0x40800010") && refused.contains("0x42000008"), "{refused}");
    let model = model(&mut backend);
    assert!(model.halted && !model.watchdog_running, "stopped where the boot stopped, and held");
    assert_eq!(model.dpc, stray);
}

#[test]
fn a_boot_that_does_not_reach_the_entry_is_stopped_where_it_is_and_ends_the_launch() {
    let mut backend = from_reset(vec![RESET_PC + 0x100, RESET_PC + 0x200], None);
    let refused = backend.launch().unwrap_err();
    assert!(refused.contains("0x42000008") && refused.contains("had not reached"), "{refused}");
    let model = model(&mut backend);
    assert!(model.halted && !model.watchdog_running, "stopped where it was, and held");
    assert!(!armed_at(model, ENTRY), "the entry's trigger is gone");
}

#[test]
fn a_launch_from_a_reset_clears_the_ring_a_run_before_it_left_and_a_launch_in_place_leaves_it() {
    let returned = lamella_probe_console::END_MAGICS.returned;
    let mut fresh = from_reset(boot_path(), None).with_console(ring());
    ring_header(model(&mut fresh), returned, 5, 7);
    fresh.launch().unwrap();
    assert_eq!(model(&mut fresh).load(RING, 4), Some(0), "cleared before the program's first instruction");
    let mut in_place = backend(straight_line(), 0).with_console(ring());
    ring_header(model(&mut in_place), returned, 5, 7);
    in_place.launch().unwrap();
    assert_eq!(model(&mut in_place).load(RING, 4), Some(returned), "the program on the chip keeps its ring");
}

#[test]
fn a_launch_from_a_reset_that_stops_at_main_runs_on_to_it_from_the_entry() {
    let main = ENTRY + 0x10;
    let mut backend = from_reset(boot_path(), Some(main));
    backend.launch().unwrap();
    assert_eq!(pc(&mut backend), main);
    assert_eq!(
        (backend.hook().halts, backend.hook().runs),
        (3, 2),
        "held at the reset vector, the entry and main; let go for the boot and for the run on"
    );
    let model = model(&mut backend);
    assert!(!armed_at(model, main) && !armed_at(model, ENTRY), "neither trigger is left armed");
    assert!(model.halted && !model.watchdog_running);
}

#[test]
fn a_program_that_stops_before_main_is_held_where_it_stopped_and_the_debug_console_says_so() {
    let main = ENTRY + 0x10;
    let stray = RAM_BASE + 0x20;
    let mut backend = from_reset(vec![RESET_PC + 0x100, ENTRY, stray, main], Some(main));
    assert!(model(&mut backend).store(stray, EBREAK, 4));
    backend.launch().unwrap();
    assert_eq!(pc(&mut backend), stray);
    let notes = backend.take_debug_output().unwrap_or_default();
    assert!(notes.contains("before it reached Main") && notes.contains("0x40800020"), "{notes}");
    assert!(!armed_at(model(&mut backend), main), "the trigger at main is gone");
}

/// A board whose hart has F, its floating-point registers patterned and its unit on unless `off`.
fn board_with_f(off: bool) -> Model {
    let mut chip = board(Vec::new(), 0, LIMIT);
    chip.config.misa |= MISA_F;
    chip.config.loses_registers_on_exception = true;
    chip.mstatus = if off { 0 } else { 1 << 13 };
    for (index, fpr) in chip.fprs.iter_mut().enumerate() {
        *fpr = 0x3F80_0000 + index as u32;
    }
    chip.fcsr = 0x41;
    chip
}

#[test]
fn a_hart_with_f_shows_its_floating_point_registers_by_their_abi_names_and_fcsr_after_the_pc() {
    let mut backend = RiscvBackend::by_address(RiscvTarget::new(board_with_f(false)), StopsTheWatchdog::default());
    backend.launch().unwrap();
    let before = model(&mut backend).exceptions;
    let registers = backend.read_registers();
    let named = |index: usize| (registers[index].name.as_str(), registers[index].value);
    assert_eq!(registers.len(), 33 + 32 + 1);
    assert_eq!(named(32).0, "pc");
    assert_eq!(named(33), ("ft0", 0x3F80_0000));
    assert_eq!(named(43), ("fa0", 0x3F80_000A));
    assert_eq!(named(51), ("fs2", 0x3F80_0012));
    assert_eq!(named(64), ("ft11", 0x3F80_001F));
    assert_eq!(named(65), ("fcsr", 0x41));
    assert_eq!(model(&mut backend).exceptions, before);
}

#[test]
fn with_its_floating_point_unit_off_none_of_its_registers_is_read_and_no_command_raises() {
    let mut chip = board_with_f(true);
    chip.gprs[10] = 0x1234_5678;
    let mut backend = RiscvBackend::by_address(RiscvTarget::new(chip), StopsTheWatchdog::default());
    backend.launch().unwrap();
    let before = model(&mut backend).exceptions;
    let registers = backend.read_registers();
    assert_eq!(registers.len(), 33, "x0 to x31 and the pc alone");
    assert_eq!(model(&mut backend).exceptions, before, "no command was sent that could raise");
    assert_eq!(registers[10].value, 0x1234_5678);
}

/// The first lines of a listing of `flw fa0, 0(a0)` and then `cm.push {ra}, -16`, on a hart whose
/// `misa` is `misa`, for a chip said to have `extensions`.
fn listing(misa: u32, extensions: Extensions) -> Vec<String> {
    let mut chip = board(Vec::new(), 0, LIMIT);
    chip.config.misa = misa;
    assert!(chip.store(RAM_BASE, 0x0005_2507, 4));
    assert!(chip.store(RAM_BASE + 4, 0xB842, 2));
    let mut backend =
        RiscvBackend::by_address(RiscvTarget::new(chip), StopsTheWatchdog::default()).with_extensions(extensions);
    backend.launch().unwrap();
    backend.disassemble(u64::from(RAM_BASE), 0, 2).into_iter().map(|line| line.text).collect()
}

#[test]
fn the_disassembly_reads_what_the_harts_misa_and_the_chips_extensions_say_it_has() {
    let none = Extensions::default();
    let zcmp = Extensions { zcmp: true, ..none };
    let (imac, imafc) = (Config::new().misa, Config::new().misa | MISA_F);
    assert_eq!(listing(imac, none), [".word 0x00052507", ".half 0xb842"]);
    assert_eq!(listing(imafc, none), ["flw fa0, 0(a0)", ".half 0xb842"], "misa has F");
    assert_eq!(listing(imafc, zcmp), ["flw fa0, 0(a0)", "cm.push {ra}, -16"], "the chip has Zcmp");
    assert_eq!(listing(imac, Extensions { f: true, ..zcmp }), [".word 0x00052507", "cm.push {ra}, -16"], "misa lacks F");
    assert_eq!(listing(0, Extensions { f: true, ..none }), ["flw fa0, 0(a0)", ".half 0xb842"], "misa says nothing");
}

#[test]
fn a_hart_without_f_shows_no_floating_point_register_even_where_its_mstatus_fs_reads_on() {
    let mut chip = board(Vec::new(), 0, LIMIT);
    chip.mstatus = 1 << 13;
    let mut backend = RiscvBackend::by_address(RiscvTarget::new(chip), StopsTheWatchdog::default());
    backend.launch().unwrap();
    let before = model(&mut backend).exceptions;
    assert_eq!(backend.read_registers().len(), 33);
    assert_eq!(model(&mut backend).exceptions, before);
}

#[test]
fn a_return_address_after_a_cm_jalt_follows_a_call_on_a_hart_with_zcmt() {
    let backend = |extensions: Extensions| {
        let mut chip = board(Vec::new(), 0, LIMIT);
        assert!(chip.store(RAM_BASE, 0xA082, 2));
        assert!(chip.store(RAM_BASE + 2, 0xA07E, 2));
        assert!(chip.store(RAM_BASE + 4, 0xBACE, 2));
        let mut backend =
            RiscvBackend::by_address(RiscvTarget::new(chip), StopsTheWatchdog::default()).with_extensions(extensions);
        backend.launch().unwrap();
        backend
    };
    let with = backend(Extensions { zcmt: true, ..Extensions::default() });
    assert!(with.follows_a_call(RAM_BASE + 2), "after cm.jalt");
    assert!(!with.follows_a_call(RAM_BASE + 4), "after cm.jt");
    assert!(!with.follows_a_call(RAM_BASE + 6), "after cm.pop");
    assert!(!backend(Extensions::default()).follows_a_call(RAM_BASE + 2), "without Zcmt, the halfword is data");
}
