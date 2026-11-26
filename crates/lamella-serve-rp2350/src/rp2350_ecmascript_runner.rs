//! The JavaScript firmware's runner (the `ecmascript-serve` feature): what the
//! bundle serve tier, `rp2350_bundle_serve.rs`, runs a stored program with.
//!
//! - A HELLO states the ECMAScript tier, and the one format this firmware loads: the engine's
//!   precompiled program ([`lamella_js_frontend::IMAGE_FORMAT`]), which the host compiled from a
//!   script.
//! - The board has no parser. It runs the precompiled program in place, out of its deploy window in
//!   flash, and copies none of it.
//! - `print` sends its line to the host as the program prints it.
//! - A run that ends is exit 0. A throw nothing caught is exit 1, its description said on standard
//!   error first, as `node` ends the same program.
//! - While a program runs, the board answers its USB at the engine's safe points, every call and
//!   every loop iteration. A HELLO takes the board back and an `ABORT` stops the program, and either
//!   ends the run there: no `catch` and no `finally` runs, and the board serves again with no reset.
//! - A program's calls may use 136 KiB of native stack, past which it gets a `RangeError` it can
//!   catch; and with less than 16 KiB of the heap free at a safe point it gets a
//!   `RangeError: out of memory` it can catch.
//! - The board has a monotonic clock and no date, so `Date.now()` counts from the moment the run's
//!   clock was installed, and `new Date()` is the first of January 1970 plus the run's age.

use core::sync::atomic::{AtomicU32, Ordering};

use lamella_js_frontend::{Completion, Interpreter};
use lamella_wire::msg::{self, output, stop_reason};

use crate::bundle_serve::send_output_pieces;
pub(crate) use crate::rp2350_uart as uart;

/// The runtime a HELLO says this firmware holds.
pub(crate) const TIER: u8 = msg::tier::ECMASCRIPT;

/// The one image format this firmware's engine loads, which its HELLO states.
pub(crate) const FORMATS: [u16; 1] = [lamella_js_frontend::IMAGE_FORMAT];

/// What this firmware's lines on the board's console start with.
pub(crate) const PREFIX: &str = "[js] ";

/// The native stack a program's calls may use, below the stack's share of RAM: past it a program
/// gets a `RangeError` it can catch. The rest of the share is the reserve the firmware's own calls,
/// a fault's entry and the error's report need.
const STACK_BUDGET: usize = 136 * 1024;

/// The heap a program must leave free at a safe point, below which it gets a `RangeError: out of
/// memory`, and in which its `catch` then works.
const HEAP_RESERVE: usize = 16 * 1024;

/// Whether `bytes` open a program of this firmware's format that is `total` bytes long: written in
/// the engine's format for this engine exactly, its header declaring that length, and the program's
/// root, which its header places, after the header and inside that length. The header alone says so,
/// so a deploy's first chunk is enough, however many chunks follow it, and the check asks the heap for
/// nothing; `total` is the length the transfer declares, or the length stored, so a transfer or a
/// store cut short of the program its header opens, or a header with no program after it, is
/// refused, and nothing is erased for it.
pub(crate) fn is_bundle_header(bytes: &[u8], total: usize) -> bool {
    let word = |at: usize| bytes.get(at..at + 4).map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]) as usize);
    let header = bytes.get(HEADER_LENGTH_AT..HEADER_LENGTH_AT + 2).map(|word| usize::from(u16::from_le_bytes([word[0], word[1]])));
    let root_inside = matches!((header, word(ROOT_AT)), (Some(header), Some(root)) if header <= root && root < total);
    word(DECLARED_LENGTH_AT) == Some(total) && root_inside && opens_this_format(bytes)
}

/// Where a program's header declares the header's own length, a `u16` little-endian.
const HEADER_LENGTH_AT: usize = 8;

/// Where a program's header declares the program's length, a `u32` little-endian.
const DECLARED_LENGTH_AT: usize = 16;

/// Where a program's header declares where the program's root node begins, a `u32` little-endian.
const ROOT_AT: usize = 20;

/// Whether `bytes` open a program written in the engine's format for this engine exactly, whatever
/// length its header declares: a store whose header declares another length than the one stored is
/// this firmware's program cut short, not another format's.
pub(crate) fn opens_this_format(bytes: &[u8]) -> bool {
    use lamella_js_bytecode::format::HEADER_LEN;
    let Some(prefix) = bytes.get(..HEADER_LEN) else {
        return false;
    };
    let mut header = [0u8; HEADER_LEN];
    header.copy_from_slice(prefix);
    header[DECLARED_LENGTH_AT..DECLARED_LENGTH_AT + 4].copy_from_slice(&(HEADER_LEN as u32).to_le_bytes());
    lamella_js_frontend::image_format(&header) == Some(lamella_js_frontend::IMAGE_FORMAT)
}

/// What a run needs from the boot: whether the board's clock runs, where each run draws the seed
/// `Math.random` starts from, and the heap's probe, which answers the bytes in use and the bytes there
/// are.
///
/// The seed is drawn for each run, not once at boot: runs follow each other with no reset, and a
/// seed of the boot's would give every run of that boot the same `Math.random()` numbers.
pub(crate) struct Setup {
    pub(crate) clock_runs: bool,
    pub(crate) seed: fn() -> u64,
    pub(crate) heap: fn() -> (usize, usize),
}

/// The run's monotonic clock, in milliseconds.
fn monotonic_millis() -> f64 {
    crate::systick_clock::now_ms() as f64
}

/// Runs `body` with the serve tier's own heap: what the serve tier allocates when the engine calls
/// into it -- a frame read, a frame sent -- is the serve tier's to keep, not the run's.
fn in_the_serve_tiers_heap<T>(body: impl FnOnce() -> T) -> T {
    let in_run = crate::run_heap::to_serve();
    let answer = body();
    crate::run_heap::resume(in_run);
    answer
}

/// Where `print`'s line goes: to the host, with its line ending, and no copy of the line made.
fn print_line(line: &str) {
    send_output_pieces(output::STDOUT, &[line, "\n"]);
}

/// The safe-point polls of the run under way, and the processor cycles spent in them: its profile.
static POLLS: AtomicU32 = AtomicU32::new(0);
static POLL_CYCLES: AtomicU32 = AtomicU32::new(0);

/// The engine's poll at its safe points: the serve tier's, counted with the cycles it takes.
fn poll() -> bool {
    let started = crate::cycles::now();
    let stop = in_the_serve_tiers_heap(crate::bundle_serve::poll_during_run);
    POLL_CYCLES.fetch_add(crate::cycles::now().wrapping_sub(started), Ordering::Relaxed);
    POLLS.fetch_add(1, Ordering::Relaxed);
    stop
}

/// Says on the board's console what a run cost: its processor cycles, its safe-point polls and the
/// cycles spent in them, and how much of the serve tier's region has been carved.
fn say_the_runs_profile(cycles: u32) {
    let (carved, of) = crate::run_heap::serve_high_water();
    let say = crate::rp2350_uart::str;
    let number = crate::rp2350_uart::decimal;
    say(PREFIX);
    say("run: ");
    number(cycles as usize);
    say(" cycles, ");
    number(POLLS.load(Ordering::Relaxed) as usize);
    say(" polls taking ");
    number(POLL_CYCLES.load(Ordering::Relaxed) as usize);
    say(" of them; serve region ");
    number(carved);
    say(" B carved of ");
    number(of);
    say("\r\n");
}

/// Runs `program`, a precompiled program of this firmware's format, and answers how its run ended:
/// its stop reason and exit code. Its output goes out through the serve tier as it prints. A run the
/// serve tier's poll stopped answers `ABORTED`, and the serve tier answers what stopped it.
///
/// The engine allocates from the runs' heap, which is made whole again once the run is over, so the
/// next run starts from the heap this one had. When something of the run's is still live then, the
/// board says so on its console and resets once the run's end is sent.
pub(crate) fn run(program: &'static [u8], setup: &Setup) -> (u8, i32) {
    crate::run_heap::begin();
    POLLS.store(0, Ordering::Relaxed);
    POLL_CYCLES.store(0, Ordering::Relaxed);
    crate::cycles::start();
    let ended = run_in_the_runs_heap(program, setup);
    let cycles = crate::cycles::now();
    let made_whole = crate::run_heap::end();
    say_the_runs_profile(cycles);
    if !made_whole {
        crate::rp2350_uart::str(PREFIX);
        crate::rp2350_uart::str("the run left blocks live in the runs' heap; the board resets once its end is sent\r\n");
        crate::bundle_serve::reset_once_the_run_has_ended();
    }
    ended
}

/// What the board does before the serve tier resets it: nothing, since this firmware drives no
/// radio and gives a JavaScript program no network API.
pub(crate) fn before_reset() {}

/// [`run`]'s engine, made, run and gone.
fn run_in_the_runs_heap(program: &'static [u8], setup: &Setup) -> (u8, i32) {
    let mut interpreter = Interpreter::new();
    interpreter.set_stack_budget(STACK_BUDGET);
    if setup.clock_runs {
        interpreter.set_host_clock(None, monotonic_millis);
    }
    interpreter.set_host_entropy((setup.seed)());
    interpreter.install_print(print_line);
    interpreter.set_heap_probe(setup.heap, HEAP_RESERVE);
    interpreter.set_host_poll(poll);
    let completion = interpreter.run_artifact(program);
    if interpreter.terminated() {
        return (stop_reason::ABORTED, 0);
    }
    match completion {
        Completion::Throw(value) => {
            let described = interpreter.describe(&value);
            send_output_pieces(output::STDERR, &["uncaught ", &described, "\n"]);
            (stop_reason::TRAP, 1)
        }
        _ => (stop_reason::DONE, 0),
    }
}
