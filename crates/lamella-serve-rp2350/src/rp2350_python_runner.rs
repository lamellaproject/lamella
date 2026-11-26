//! The Python firmware's runner (the `python-serve` feature): what the
//! bundle serve tier, `rp2350_bundle_serve.rs`, runs a stored program with.
//!
//! - A HELLO states the Python tier, and the one format this firmware loads: a Python bundle's.
//! - A run ends with the exit code CPython 3.14's `python` gives the same program: 0, the code
//!   `sys.exit` was given (Python 3.14 Library Reference, `sys.exit` and "Built-in Exceptions",
//!   `SystemExit`), or 1 for an exception nothing caught, whose type and message go to standard error
//!   first.
//! - While a program runs, the board reads its USB in the program's own calls: each print, each
//!   sleep and, on the Pico 2 W, each wait on the network. A program that prints nothing, never
//!   sleeps and waits on no socket is not answered until it does one of them.

extern crate alloc;

use alloc::vec::Vec;

use lamella_py_runtime::{Bundle, ObjectModel, Source, Trap, run_bundle};
use lamella_wire::msg::{self, output, stop_reason};

use crate::bundle_serve::{send_output, serve_during_run};
use crate::python as py;
pub(crate) use crate::python::uart;

/// The runtime a HELLO says this firmware holds.
pub(crate) const TIER: u8 = msg::tier::PYTHON;

/// The one image format this firmware's runtime loads, which its HELLO states: a bundle's.
pub(crate) const FORMATS: [u16; 1] = [lamella_py_runtime::BUNDLE_FORMAT_VERSION];

/// What this firmware's lines on the board's console start with.
pub(crate) const PREFIX: &str = "[py] ";

/// Whether `bytes` open a bundle of this firmware's format that is `total` bytes long. A bundle's
/// header declares no length of its own, so `total`, the length the transfer declares or the length
/// stored, is checked against the fewest bytes any bundle holds ([`SMALLEST_BUNDLE`]): a header alone
/// is refused, and nothing is erased for it. The check reads the header and the length alone, so a
/// deploy's first chunk is enough, however many chunks follow it, and it asks the heap for nothing. A
/// bundle cut short past that length fails its decode when it runs.
pub(crate) fn is_bundle_header(bytes: &[u8], total: usize) -> bool {
    total >= SMALLEST_BUNDLE && lamella_py_runtime::is_bundle_header(bytes)
}

/// The fewest bytes a bundle of this firmware's format holds: its magic, version and feature words,
/// eight bytes, then four words that every bundle has whatever its program, as the bundle's decoder
/// reads them: the length of its entry module's name, the entry's count of functions, the length of
/// the entry's debug section, and the count of the bundle's other modules.
const SMALLEST_BUNDLE: usize = 8 + 4 * 4;

/// Whether `bytes` open a bundle of this firmware's format, whatever length is stored: the header that
/// [`is_bundle_header`] reads, without its length, so a store of this format shorter than any bundle
/// is this firmware's bundle cut short, not another format's.
pub(crate) fn opens_this_format(bytes: &[u8]) -> bool {
    lamella_py_runtime::is_bundle_header(bytes)
}

/// What a run needs from the boot: the core clock in kilohertz when the clock tree said what it is,
/// which the network's radio needs too.
pub(crate) struct Setup {
    pub(crate) ticks_per_ms: Option<u32>,
}

/// The program's standard output.
fn console(text: &str) {
    send_output(output::STDOUT, text);
    serve_during_run();
}

/// The program's standard error.
fn error_console(text: &str) {
    send_output(output::STDERR, text);
    serve_during_run();
}

/// The sleep a run's `time.sleep` takes, reading the link at least once in each of the clock's
/// sleeps, each 16 ms or shorter. Rounds a sub-millisecond request up to one millisecond, as the
/// image without the serve does.
fn sleep_ns(nanos: i64) {
    use crate::systick_clock::{now_ms, sleep_ms};
    if nanos <= 0 {
        return;
    }
    let until = now_ms().saturating_add(((nanos + 999_999) / 1_000_000) as u64);
    loop {
        serve_during_run();
        let now = now_ms();
        if now >= until {
            return;
        }
        sleep_ms(until - now);
        if now_ms() == now {
            return;
        }
    }
}

/// The clock the Pico 2 W's network stack reads, reading the link at most once a millisecond: the
/// stack spends a program's sleeps and its waits on a socket polling the radio, and reads its clock
/// in each pass.
#[cfg(feature = "python-net")]
fn net_clock_ms() -> u64 {
    let now = crate::systick_clock::now_ms();
    crate::bundle_serve::serve_once_a_millisecond(now);
    now
}

/// Runs `bundle`, a bundle of this firmware's format, and answers how its run ended: its stop reason
/// and exit code. Its output goes out through the serve tier as the program prints it.
///
/// The runtime allocates from the runs' heap, which is made whole again once the run is over, so the
/// next run starts from the heap this one had. When something of the run's is still live then, the
/// board says so on its console and resets once the run's end is sent.
///
/// On the Pico 2 W, the program's end leaves the network and powers the radio off, once the
/// program's stack has gone: the next program finds the radio as the first one did.
pub(crate) fn run(bundle: &'static [u8], setup: &Setup) -> (u8, i32) {
    crate::run_heap::begin();
    let ended = run_in_the_runs_heap(bundle, setup);
    #[cfg(feature = "python-net")]
    py::end_net();
    let made_whole = crate::run_heap::end();
    let (carved, of) = crate::run_heap::serve_high_water();
    uart::str(PREFIX);
    uart::str("serve region ");
    uart::decimal(carved);
    uart::str(" B carved of ");
    uart::decimal(of);
    uart::str("\r\n");
    if !made_whole {
        uart::str(PREFIX);
        uart::str("the run left blocks live in the runs' heap; the board resets once its end is sent\r\n");
        crate::bundle_serve::reset_once_the_run_has_ended();
    }
    ended
}

/// What the board does before the serve tier resets it -- after a fault, when a host takes the board
/// back from a program, at a start from a reset: on the Pico 2 W, the radio's power line is lowered,
/// so the reset drops the network as a program's end does.
pub(crate) fn before_reset() {
    #[cfg(feature = "python-net")]
    py::lower_radio_power_line();
}

/// [`run`]'s runtime, made, run and gone.
fn run_in_the_runs_heap(bundle: &'static [u8], setup: &Setup) -> (u8, i32) {
    match Bundle::decode_deferred(&Source::Static(bundle)) {
        Ok((bundle, _features)) => {
            let mut model = ObjectModel::new(Vec::new(), py::PY_HEAP_BYTES);
            py::configure_native_stack(&mut model);
            model.set_console(console);
            model.set_error_console(error_console);
            if setup.ticks_per_ms.is_some() {
                model.set_monotonic(py::board_clock::now_ns, sleep_ns);
            }
            #[cfg(feature = "python-gc-engine")]
            model.set_arena_probe(py::arena_probe);
            #[cfg(feature = "python-gc-engine")]
            model.set_collect_when_full(true);
            #[cfg(feature = "python-net")]
            if let Some(ticks) = setup.ticks_per_ms {
                py::install_net(&mut model, ticks, net_clock_ms);
            }
            let ended = match run_bundle(bundle, &mut model) {
                Ok(_) => (stop_reason::DONE, 0),
                Err(trap) => ending(&mut model, trap),
            };
            py::report_arena(&model);
            ended
        }
        Err(error) => {
            let said = alloc::format!("{error}");
            uart::str(PREFIX);
            uart::str(&said);
            uart::str("\r\n");
            send_output(output::STDERR, &alloc::format!("{said}\n"));
            (stop_reason::TRAP, 1)
        }
    }
}

/// How a run a trap stopped ended: its stop reason and exit code, as CPython 3.14's `python` ends the
/// same program. `SystemExit` ends it with its own code, as an exit ([`lamella_py_runtime::system_exit`]);
/// any other exception nothing caught ends it with 1, as a trap, its type and message said on standard
/// error first.
fn ending(model: &mut ObjectModel, trap: Trap) -> (u8, i32) {
    let end = lamella_py_runtime::trapped_end(model, py::trap_name(trap));
    if !end.said.is_empty() {
        send_output(output::STDERR, &end.said);
    }
    (if end.exited { stop_reason::DONE } else { stop_reason::TRAP }, end.code)
}
