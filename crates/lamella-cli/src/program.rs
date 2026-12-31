//! `lamella run` and `lamella build`: a program, in whichever language it is written.

use crate::args::{self, Positional, Spec};
use crate::ending::Ended;
use crate::folders::{Folders, REF_DIR, RUNTIME_SUPPORT_DIR};
use lamella_catalog::{self as catalog, BOARD_PYTHON};
use lamella_bsp_gen::fit::{fit, fit_program_store};
use lamella_wire_host::OutputChunk;
use lamella_wire_host::debug::{output, reason};
use lamella_wire_host::engine::{
    LcscCompiler, LoopbackLink, ReplError, install_host_machine,
};
use lamella_js_frontend::interpreter::{Completion, Interpreter};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

// The JavaScript engine's stress build never gives a place its object table frees to another object:
// a test instrument, which this tool never ships.
const _: () = assert!(
    !lamella_js_frontend::IS_STRESS_BUILD,
    "the CLI is never built with the JavaScript engine's test-only `gc-stress` feature"
);

/// A language this tool can be handed a file in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    CSharp,
    Python,
    JavaScript,
}

impl Language {
    /// The language `path`'s extension names.
    ///
    /// # Errors
    /// An extension no language claims. The message lists the ones that work AND where an image
    /// another toolchain has already produced goes, because a reader holding a `.swift`, a `.ts`
    /// or a `.rs` is asking two questions at once -- which files this verb takes, and where theirs
    /// is handled. Naming only the first answers half of it and reads as the second.
    fn of(path: &Path) -> Result<Language, String> {
        // Match the language after folding the extension's ASCII letters to lowercase.
        match path.extension().and_then(|extension| extension.to_str()).map(str::to_ascii_lowercase).as_deref() {
            Some("cs") => Ok(Language::CSharp),
            Some("py") => Ok(Language::Python),
            Some("js") => Ok(Language::JavaScript),
            _ => Err(format!(
                "{}: lamella run and lamella build read .cs (C#), .csproj (a C# project), .py (Python) and\n\
.js (ECMAScript, also known as JavaScript).\n\n\
An image another toolchain has already produced -- .elf, .bin, .hex or .s19 -- is written by\n\
`lamella flash <image> --board <board>`, which compiles nothing. A linked .elf is taken directly\n\
and flattened by physical address, so it needs no conversion step first.",
                path.display()
            )),
        }
    }
}

pub(crate) const RUN_USAGE: &str = "\
Usage:
  lamella run <file> [--device <device>] [-- <args>...]

Build a program and run it on this computer or on a connected board, staying connected to its
output.

Arguments:
  <file>     The program: a .cs file, a .csproj project, a .py file or a .js file.
  <args>...  The program's own arguments. Everything after -- goes to the program unread.

Options:
  --device <device>               Run a C#, Python or JavaScript program on the board at
                                  <device>, a run target ID that `lamella devices` prints.
                                  Default: this computer.
  --ref-dir <folder>              The class library's folder, which holds corlib.dll and the
                                  libraries a C# program is compiled against. Default:
                                  LAMELLA_REF_DIR.
  --runtime-support-dir <folder>  The folder of runtime support archives. A run links none of
                                  them. Default: LAMELLA_RUNTIME_SUPPORT_DIR.

What happens:
  The program is compiled and run, and this tool stays connected until it ends: its output appears
  here as it is printed. A program that loops forever runs until you stop this tool. With --device,
  the board also stores the program and runs it again at every reset.

  The exit code is the program's own. When the program cannot be run, or an exception nothing
  caught stops it, the exit code is 1 and the reason is on standard error.

Examples:
  lamella run Program.cs
  lamella run Program.cs -- first second
  lamella run Program.cs --device COM8

Details:
  On this computer, a program runs with no hardware attached, which is the fastest way to find out
  whether it compiles and does what you meant.

  A C# program's Main(string[] args) receives each argument whole and in the order given, as
  `dotnet run` passes them. A program on a board cannot take arguments, and neither can a
  Python or JavaScript program, so such a run is refused and nothing is sent or run.

  A .csproj compiles every .cs beside it as one program, as `lamella build` compiles it. On this
  computer a program runs against the class library alone, so a project that references libraries
  of its own is refused here. With --device, the board is sent them, and
  `lamella build <file> --board <board> --format <format>` links them.

  With --device, the board is sent a .lmli image for its resident interpreter firmware: the program
  with the corlib and the libraries it was compiled against, System.Device.Gpio among them, keeping
  only what Main reaches. A board that already stores exactly this program is sent nothing. On the
  board, threads, locks and blocking calls such as a socket's work as they do on this computer.

  A Python program runs with --device on a board whose Lamella firmware runs Python: it is sent as
  a .lpyc bundle, with every module it imports, and its exit code is the one `python` gives it. A
  board reads its USB while the program prints, sleeps or waits on the network, so a program that
  does none of those is not taken back until it does.

  A JavaScript program runs with --device on a board whose Lamella firmware runs JavaScript: it is
  precompiled here and sent, since the board carries no parser, and its exit code is the one `node`
  gives it.

  A project built with the Lamella SDK names both folders for you.

  Whether a program fits a board is `lamella build <file> --board <board>`. To put a program on a
  board and return to your shell, use `lamella deploy`.";

/// A `run` command line's own options, and the program's arguments: everything after the first
/// `--`, which this tool hands to the program rather than reading.
fn options_and_program_args(args: &[String]) -> (&[String], &[String]) {
    let separator = args.iter().position(|argument| argument == "--").unwrap_or(args.len());
    (&args[..separator], args.get(separator + 1..).unwrap_or_default())
}

/// Whether a run on a board was given arguments, which a program there cannot take. When it
/// was, the refusal is said, and the caller ends the run before the board is opened.
pub(crate) fn refuses_arguments_on_a_board(program_args: &[String]) -> bool {
    if program_args.is_empty() {
        return false;
    }
    let given: Vec<&String> = program_args.iter().collect();
    crate::own_lines::fail(&mut std::io::stderr(), &crate::image_run::arguments_refusal(&given));
    true
}

/// The refusal for a Python or a JavaScript program given arguments, which neither takes.
fn arguments_refused_here(language: Language, given: &[String]) -> String {
    let name = if language == Language::Python { "Python" } else { "JavaScript" };
    let listed: Vec<String> = given.iter().map(|argument| format!("{argument:?}")).collect();
    format!(
        "lamella run: a {name} program cannot take arguments, so nothing was run (given: {}).",
        listed.join(", ")
    )
}

/// `lamella run <file> [--device <d>] [-- <arguments>]`: compile and run on this machine, or on a
/// board, with what follows the `--` as the program's own arguments.
///
/// It ends as the program ended: [`Ended::finish`] turns the answer into this process's exit.
pub fn run_command(args: &[String]) -> Ended {
    let (options, program_args) = options_and_program_args(args);
    if options.iter().any(|argument| argument == crate::image_run::MANIFEST) {
        return crate::image_run::run_manifest(options, program_args);
    }
    if options.iter().any(|argument| argument == crate::msbuild::BUILT) {
        return crate::msbuild::run_built(options, program_args);
    }
    if options.iter().any(|argument| argument == crate::emulator_run::EMULATOR) {
        return crate::emulator_run::run_emulator(options, program_args);
    }
    let spec = Spec {
        verb: "run",
        usage: Some(RUN_USAGE),
        values: &["--device", REF_DIR, RUNTIME_SUPPORT_DIR],
        repeats: &[],
        flags: &[],
        positional: Positional::One("source file"),
    };
    let parsed = match args::parse_or_halt_with(options, &spec, |error| {
        crate::own_lines::full_failure(&mut std::io::stderr(), error);
    }) {
        Ok(parsed) => parsed,
        Err(args::Halt::Help) => return Ended::Program(0),
        Err(args::Halt::Bad) => return Ended::Failed,
    };
    let folders = match Folders::from_options(&parsed, "run") {
        Ok(folders) => folders,
        Err(refusal) => {
            crate::own_lines::full_failure(&mut std::io::stderr(), &refusal);
            return Ended::Failed;
        }
    };
    let path = match parsed.only_positional("run", "source file") {
        Ok(path) => Path::new(path).to_path_buf(),
        Err(refusal) => {
            crate::own_lines::full_failure(&mut std::io::stderr(), &refusal);
            return Ended::Failed;
        }
    };
    if let Some(target) = parsed.value("--device") {
        if refuses_arguments_on_a_board(program_args) {
            return Ended::Failed;
        }
        return run_on_target(&path, target, &folders);
    }
    let _interrupt = crate::ending::watch_local_run();
    if crate::flash::is_project(&path) {
        return run_project(&path, program_args, &folders);
    }

    let (language, source) = match read(&path) {
        Ok(read) => read,
        Err(error) => {
            crate::own_lines::full_failure(&mut std::io::stderr(), &error.to_string());
            return Ended::Failed;
        }
    };
    if language != Language::CSharp && !program_args.is_empty() {
        crate::own_lines::full_failure(&mut std::io::stderr(), &arguments_refused_here(language, program_args));
        return Ended::Failed;
    }
    match language {
        Language::CSharp => run_csharp(&path, &source, program_args, &folders),
        Language::Python => run_python(&path, &source, None),
        Language::JavaScript => run_javascript(&path, &source),
    }
}

/// `lamella run <file.js>` on this machine.
///
/// # THE ENGINE IS A LANGUAGE, NOT A PLATFORM, AND THE HOST SEAMS FAIL SILENTLY
///
/// ECMA-262 defines no output at all -- no `console`, no `print` -- so a host that installs nothing
/// ships a verb whose programs cannot say anything. That is not an error and not a crash: the
/// program runs and produces nothing, which reads as a broken tool. The clock is the same shape,
/// where `Date.now()` would sit at the epoch and never advance.
///
/// **`print` and not `console.log`**: ECMA-262 17th ed defines no `console` either, and inventing
/// that namespace on the realm would put a browser's shape where the standard has none. What
/// `print` writes is the engine's -- every argument as `String(value)` converts it (ECMA-262 17th
/// ed, 22.1.1.1), separated by spaces -- so a program prints the same line here and on a board.
///
/// A program that ran to its end is 0, and one a throw nothing caught stopped is 1, as `node` ends
/// them: the language gives a program no exit code of its own here.
fn run_javascript(path: &Path, source: &str) -> Ended {
    let parsed = lamella_js_frontend::parse_script(source);
    if parsed.has_errors() {
        for diagnostic in parsed.diagnostics.iter().filter(|d| d.is_error()) {
            eprintln!("{}: {}", path.display(), diagnostic.message);
        }
        return Ended::Failed;
    }

    let mut interpreter = javascript_realm();
    interpreter.install_print(|line| println!("{line}"));

    match interpreter.run_source(source) {
        Ok(Completion::Throw(value)) => {
            eprintln!("{}: uncaught {}", path.display(), interpreter.describe(&value));
            Ended::Uncaught
        }
        Ok(_) => Ended::Program(0),
        Err(error) => {
            eprintln!("{}: {error}", path.display());
            Ended::Failed
        }
    }
}

/// The realm `lamella run <file.js>` executes in, minus output.
///
/// **A SEPARATE FUNCTION SO THE SEAMS CAN BE OBSERVED.** A seam that is never installed fails
/// silently by construction -- the program runs and simply behaves as though the host had nothing
/// to offer -- so what a test needs is the realm the verb actually builds, not a second one
/// assembled beside it that can agree with the code while the verb disagrees. `print` is the one
/// seam left out: it writes to THIS process's stdout, which a test cannot read back.
fn javascript_realm() -> Interpreter {
    let mut interpreter = Interpreter::new();
    interpreter.set_host_clock(Some(epoch_millis()), monotonic_millis);
    interpreter.set_host_entropy(seed());
    interpreter
}

/// Milliseconds since the Unix epoch: the ANCHOR `Date.now()` counts from.
fn epoch_millis() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |since| since.as_millis() as f64)
}

/// The elapsed-time source, which is a DIFFERENT clock from the anchor above and must be.
///
/// A wall clock can step backwards -- an NTP correction, a manual change -- so using it for elapsed
/// time lets `Date.now()` go down between two calls, and code that subtracts two readings gets a
/// negative duration. The engine anchors once and adds elapsed monotonic time, which is exactly why
/// it asks for the two separately.
fn monotonic_millis() -> f64 {
    host_monotonic_ns() as f64 / 1_000_000.0
}

/// The per-run seed for `Math.random`, which the engine takes ONCE rather than as a source.
///
/// **THE MONOTONIC SOURCE ABOVE CANNOT BE USED HERE**, and that is the trap this exists to avoid:
/// it counts from the first call in this process, so it reads near zero at start-up on every run
/// and would seed every run alike -- the exact failure a seed is for. The wall clock is read
/// instead, at nanosecond resolution, because what a seed needs is to DIFFER between runs and not
/// to move forwards within one.
///
/// **NOT FOR CRYPTOGRAPHY**, and the standard says so about `Math.random` itself. A clock is
/// guessable; anything that needs unguessable bits needs a different seam.
fn seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |since| since.as_nanos() as u64)
}

/// Run on a board: a Python program in every build, since a bundle is not baked, and a C# program in
/// a build that can bake it, the missing feature named in one that cannot.
fn run_on_target(path: &Path, target: &str, folders: &Folders) -> Ended {
    if let Some(language) = crate::bundle_on_device::language_of(path) {
        return crate::attach::run_bundle_on_target(language, path, target);
    }
    run_csharp_on_target(path, target, folders)
}

#[cfg(feature = "bake")]
fn run_csharp_on_target(path: &Path, target: &str, folders: &Folders) -> Ended {
    crate::attach::run_on_target(path, target, folders)
}

/// As [`run_on_target`], for an assembly a build already made: baked for the board that answers,
/// with the libraries it references from the class library and from beside it, and refused when
/// that board is not the one `board` checks for. The run opens with the line `first_line` makes from
/// the product model the board answered as.
#[cfg(feature = "bake")]
pub(crate) fn run_built_on_target(
    path: &Path,
    target: &str,
    board: Option<&crate::project::BoardCheck>,
    first_line: impl FnOnce(u16) -> String,
    folders: &Folders,
) -> Ended {
    crate::attach::run_image_on_target(
        path,
        target,
        board,
        |answered| Some(first_line(answered)),
        |answered| crate::bake::image_of_built(path, "run", answered, folders),
        lamella_wire_host::on_device::Wording::Brief,
    )
}

/// In a build that cannot bake, the sentence that names the missing feature.
#[cfg(not(feature = "bake"))]
pub(crate) fn run_built_on_target(
    path: &Path,
    target: &str,
    _board: Option<&crate::project::BoardCheck>,
    _first_line: impl FnOnce(u16) -> String,
    folders: &Folders,
) -> Ended {
    run_csharp_on_target(path, target, folders)
}

#[cfg(not(feature = "bake"))]
fn run_csharp_on_target(_path: &Path, _target: &str, _folders: &Folders) -> Ended {
    eprintln!(
        "lamella run: this build cannot run a C# program on a board.\n\n\
         Doing so bakes it into an image first, which needs the `bake` feature:\n\
         \x20   cargo build -p lamella-cli --features bake\n\n\
         Without a --device this build runs the program on THIS machine, which needs nothing. A Python\n\
         program runs on a board in this build."
    );
    Ended::Failed
}

/// Compile a C# program and run it on the host interpreter, with `program_args` as its own
/// arguments.
///
/// **THERE IS NO `--unsafe` HERE AND THAT IS NOT AN OVERSIGHT.** This verb runs the program on THIS
/// machine, where a raw pointer at a device register addresses host memory and means nothing --
/// so the switch would buy a program that compiles and then faults. A program written to drive
/// hardware belongs on `deploy`, which takes a source file and `--unsafe`, and the diagnostic below
/// says so where it comes up. **Not `flash`**, which takes an image rather than a source file and
/// declares no `--unsafe` at all.
fn run_csharp(path: &Path, source: &str, program_args: &[String], folders: &Folders) -> Ended {
    match compile_csharp_assembly_with_corlib(path, source, false, &[], None, "run", folders) {
        Ok((assembly, corlib)) => report(corlib, &assembly, path, program_args),
        Err(text) => refuse_diagnostics(&text),
    }
}

/// Runs a compiled program on this machine against `corlib`, the one it was bound against, with
/// `program_args` as the program's own arguments, which a `Main(string[] args)` receives. What the
/// program writes goes to `out` as it writes it, and the report of an exception nothing caught to
/// `err`.
///
/// **THE STOP SAYS HOW IT ENDED, AND THE CODE ALONE CANNOT.** An exception nothing caught ends a
/// run with a code a program could return itself, 134, so the stop's reason says which it was; the
/// run ends with the stop's code either way, as `dotnet run` ends with the code .NET gives.
///
/// # Errors
/// A link that failed, which is this tool's failure rather than the program's.
pub(crate) fn run_here(
    corlib: Vec<u8>,
    assembly: &[u8],
    path: &Path,
    program_args: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<Ended, ReplError> {
    let mut link = LoopbackLink::new(corlib, install_host_machine)
        .with_program_path(path)
        .with_program_args(program_args.to_vec());
    let mut open_error_line = false;
    let run = link
        .run_shown(1, assembly, &mut |chunk| {
            if chunk.stream == output::STDERR {
                open_error_line = !chunk.ends_a_line();
            }
            show(chunk, out, err);
        })
        .map_err(ReplError::Transport)?;
    if open_error_line && run.stop_reason() == Some(reason::TRAP) {
        write_now(err, "\n");
    }
    Ok(match (run.stop_reason(), run.exit_value()) {
        (Some(reason::DONE), Some(code)) => Ended::Program(code),
        (Some(reason::TRAP), Some(code)) => Ended::Stopped(code),
        _ => Ended::Failed,
    })
}

/// Writes one piece of a program's output to the stream it belongs to, and out of its buffer at once, so that a
/// program that waits, or that is stopped, has shown what it wrote. Nothing is added to it, not even an end for a
/// line that is still open when the other stream writes, as `dotnet run` adds none.
fn show(chunk: OutputChunk<'_>, out: &mut dyn Write, err: &mut dyn Write) {
    match chunk.stream {
        output::DEBUG => {}
        output::STDERR => write_now(err, chunk.text),
        _ => write_now(out, chunk.text),
    }
}

/// Writes `text` and flushes. A writer that refuses it, such as a pipe whose reader has gone, has nowhere else to put it,
/// and the program goes on, as .NET's console and CPython's let one go on.
fn write_now(writer: &mut dyn Write, text: &str) {
    let _ = writer.write_all(text.as_bytes());
    let _ = writer.flush();
}

/// The compiler's diagnostics, and a word on the one a reader of this verb meets most.
fn refuse_diagnostics(text: &str) -> Ended {
    crate::own_lines::full_failure(&mut std::io::stderr(), text);
    if text.contains("CS0227") {
        eprintln!(
            "\nunsafe code is off by default, as it is in csc without /unsafe -- and this \
             verb has no switch\nfor it, because a raw pointer at a device register means \
             nothing on this machine. A program that\ndrives hardware goes on a board:\n\
             \x20   lamella deploy <file> --board <board> --unsafe\n\n\
             Not `flash`: that verb writes an image somebody already built, so it\n\
             takes no --unsafe -- by the time it runs, the compiling is over."
        );
    }
    Ended::Failed
}

/// Compile a C# project and run it on the host interpreter, as a single source file is run, with
/// `program_args` as its own arguments.
///
/// **THE COMPILATION `build` MAKES OF IT** -- every `.cs` beside the project as one program, under
/// the project's own settings -- so a project checked here is the project a board gets. Only where
/// it runs differs.
///
/// **A PROJECT THAT NAMES LIBRARIES IS REFUSED, NOT RUN.** This machine runs a program against the
/// class library alone, so a name that resolves into a library of the project's own would load with
/// nothing to resolve to -- a failure that would point at the program rather than at this verb.
fn run_project(path: &Path, program_args: &[String], folders: &Folders) -> Ended {
    match project_assembly(path, folders) {
        Ok((assembly, corlib)) => report(corlib, &assembly, path, program_args),
        Err(refusal) => {
            crate::own_lines::full_failure(&mut std::io::stderr(), &refusal);
            Ended::Failed
        }
    }
}

/// Compiles the project at `path` for this machine, to its assembly and the corlib it was bound against, or says why it
/// will not.
///
/// # Errors
/// A project that cannot be read or compiled, a class library, or a project naming libraries of its
/// own, each with the sentence that says so.
fn project_assembly(path: &Path, folders: &Folders) -> Result<(Vec<u8>, Vec<u8>), String> {
    let project = program_project(
        path,
        "run",
        "This verb runs a program on this machine",
        &format!("lamella build {} --board <board> --format <format>", path.display()),
    )?;
    compile_project_assembly(&project, &[], None, "run", folders)
}

/// The C# project at `path`, read as a program, or why it is not one: a class library has no entry
/// point. Firmware on a board takes it as it is, the libraries it references included.
///
/// # Errors
/// A project that cannot be read, or a class library.
pub(crate) fn runnable_project(path: &Path, verb: &str) -> Result<crate::project::Project, String> {
    let project = crate::project::Project::read_file(path, verb)?;
    if project.output_type == crate::project::OutputType::Library {
        return Err(format!(
            "lamella {verb}: {} builds a class library, which has no entry point, so there is \
             nothing to run.\n\n\
             A library runs as part of a program: name it in that program's project with a \
             <Reference>.",
            path.display()
        ));
    }
    Ok(project)
}

/// The C# project at `path`, read as a program that runs against the class library alone, or why
/// it is not one -- the rule for THIS machine, whose run loads the corlib and nothing else.
///
/// A class library has no entry point, and a project that names libraries of its own would run with
/// none of their code, so both are refused. `runs` says where the program would run, and
/// `linked_build` is a command that builds it with its libraries.
///
/// # Errors
/// A project that cannot be read, a class library, or a project naming libraries of its own.
pub(crate) fn program_project(
    path: &Path,
    verb: &str,
    runs: &str,
    linked_build: &str,
) -> Result<crate::project::Project, String> {
    let project = runnable_project(path, verb)?;
    if !project.references.is_empty() {
        let named: Vec<String> = project
            .references
            .iter()
            .map(|library| format!("    {}", library.display()))
            .collect();
        return Err(format!(
            "lamella {verb}: {} references libraries of its own:\n\n{}\n\n\
             {runs} against the class library alone, so a name that resolves into\none of those \
             would have nothing to resolve to. A build that links them is:\n\n\
             \x20   {linked_build}",
            path.display(),
            named.join("\n"),
        ));
    }
    Ok(project)
}

/// Runs a compiled program on this machine ([`run_here`]) with this process's own streams, and ends as it ended.
///
/// Nothing of this tool's is added to a program's own ending, whatever its code, as `dotnet run`,
/// `python` and `node` add nothing: the code itself is the answer, and an exception's report is
/// already on standard error.
pub(crate) fn report(corlib: Vec<u8>, assembly: &[u8], path: &Path, program_args: &[String]) -> Ended {
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    match run_here(corlib, assembly, path, program_args, &mut out, &mut err) {
        Ok(ended) => say_a_lost_ending(ended, &mut err),
        Err(error) => {
            crate::own_lines::full_failure(&mut err, &error.to_string());
            Ended::Failed
        }
    }
}

/// `ended`, after a sentence to `err` where the program did not end by itself.
fn say_a_lost_ending(ended: Ended, err: &mut dyn Write) -> Ended {
    if ended == Ended::Failed {
        crate::own_lines::fail(
            err,
            "The run ended without the program's exit code, so how the program ended is not known."
        );
    }
    ended
}

/// Compile a Python program and run it on the host interpreter, optionally against a board's
/// generated `board` module.
fn run_python(path: &Path, source: &str, board: Option<&str>) -> Ended {
    let consoles: (Console, Console) =
        (|text| write_now(&mut std::io::stdout(), text), |text| write_now(&mut std::io::stderr(), text));
    match python_run(path, source, board, Some(consoles)) {
        Ok(run) => {
            write_now(&mut std::io::stderr(), &run.stderr);
            run.ended
        }
        Err(error) => {
            crate::own_lines::full_failure(&mut std::io::stderr(), &error);
            Ended::Failed
        }
    }
}

/// Where a Python program's text goes the moment that the program writes it.
type Console = fn(&str);

/// A Python program's run on this machine: what it left on each stream, and how it ended.
#[derive(Debug)]
struct PythonRun {
    /// What the program wrote to its standard output, unless a console took it.
    #[cfg_attr(not(test), expect(dead_code, reason = "a run of this tool has consoles, which leave it empty"))]
    stdout: String,
    /// What it wrote to its standard error, unless a console took it, and then what is said of how it ended, if
    /// anything is.
    stderr: String,
    /// How it ended.
    ended: Ended,
}

/// Runs a Python program on this machine. With `consoles`, what the program writes to its standard output and to its
/// standard error goes to them as it writes it; without them it comes back in the answer.
///
/// # Errors
/// A program that does not compile.
fn python_run(
    path: &Path,
    source: &str,
    board: Option<&str>,
    consoles: Option<(Console, Console)>,
) -> Result<PythonRun, String> {
    let bundle = compile_python(path, source, None, board)?;
    let mut model = lamella_py_runtime::ObjectModel::new(Vec::new(), 16 * 1024 * 1024);
    model.set_clock(host_wall_ns, host_monotonic_ns, host_sleep_ns);
    if let Some((out, err)) = consoles {
        model.set_console(out);
        model.set_error_console(err);
    }
    let outcome = lamella_py_runtime::run_bundle(bundle, &mut model);
    let (ended, said) = match outcome {
        Ok(_) => (Ended::Program(0), String::new()),
        Err(trap) => python_ending(&mut model, &trap),
    };
    let stdout = model.take_stdout();
    let stderr = model.take_stderr() + &said;
    Ok(PythonRun { stdout, stderr, ended })
}

/// How a Python program a trap stopped ended, and what is said about it on standard error.
///
/// **`SystemExit` IS AN EXIT, NOT A FAILURE**: it is what `sys.exit` raises, and its code is the
/// program's own. Any other exception nothing caught is 1, reported as CPython's last line reports
/// it, its type and its message. The runtime decides it ([`lamella_py_runtime::trapped_end`]), for
/// this machine and every board alike.
fn python_ending(
    model: &mut lamella_py_runtime::ObjectModel,
    trap: &lamella_py_runtime::Trap,
) -> (Ended, String) {
    let end = lamella_py_runtime::trapped_end(model, &format!("{trap:?}"));
    (if end.exited { Ended::Program(end.code) } else { Ended::Uncaught }, end.said)
}

/// Compile a Python program to a bundle: the entry module plus every module its imports reach.
///
/// An import resolves the way it does on the interpreter's own harnesses -- a sibling `.py` beside
/// the entry first, then the runtime's bundled module sources -- with one addition: a named board
/// serves that board's generated `board` module, from the copy compiled into this binary. A name
/// with none of those stays native and is served by the interpreter's built-in modules.
///
/// `resolved` is what the entry's name resolved to when `source` was read, which is the file an import
/// of the entry's own takes `source` for; with none, the name is resolved here, for a source read just
/// before.
fn compile_python(
    path: &Path,
    source: &str,
    resolved: Option<&Path>,
    board: Option<&str>,
) -> Result<lamella_py_bytecode::Bundle, String> {
    let directory = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let entry = resolved.map(Path::to_path_buf).or_else(|| std::fs::canonicalize(path).ok());
    let board = board.map(str::to_owned);
    let resolve = move |name: &str| -> Option<String> {
        if name == "board"
            && let Some(id) = &board
        {
            return BOARD_PYTHON
                .iter()
                .find(|(board_id, _)| board_id == id)
                .map(|(_, text)| (*text).to_owned());
        }
        let file = directory.join(format!("{name}.py"));
        let same_file = || entry.as_ref().is_some_and(|entry| std::fs::canonicalize(&file).is_ok_and(|it| &it == entry));
        if file == path || same_file() {
            return Some(source.to_owned());
        }
        std::fs::read_to_string(file)
            .ok()
            .or_else(|| lamella_py_runtime::pystdlib::bundled_module(name).map(String::from))
    };
    lamella_py_frontend::compile_bundle("__main__", source, &resolve)
        .map_err(|error| format!("compile {}: {error}", path.display()))
}

/// Parses a Python program's entry `source` alone, as its build does first, and says why not in the
/// build's own words: a syntax error needs nothing of the board's to be found.
///
/// # Errors
/// The source does not tokenize or parse.
pub(crate) fn python_parse(path: &Path, source: &str) -> Result<(), String> {
    use lamella_py_frontend::FrontendError;
    let parsed = lamella_py_frontend::lexer::tokenize(source)
        .map_err(FrontendError::from)
        .and_then(|tokens| lamella_py_frontend::parser::parse(tokens).map_err(FrontendError::from));
    parsed.map(drop).map_err(|error| format!("compile {}: {error}", path.display()))
}

/// Refuses every `#:` file-based-app directive this tool does not act on, by name.
///
/// **NOTHING IS ACCEPTED AND IGNORED, AND THAT IS THE WHOLE POINT OF THE FUNCTION.** The compiler
/// validates no directive name at all -- it lexes `#:` as a name plus the rest of the line and
/// hands both through untouched, so `#:pacakge Newtonsoft.Json` compiles clean and does nothing.
/// A program that builds while the dependency it asked for was silently dropped is a worse answer
/// than one that does not build, so a recognized-but-unhonored directive is refused with what it
/// asks for, exactly as an unrecognized one is.
///
/// **`#:package` IS HONORED FOR THE PACKAGES LAMELLA BUILDS**, with NuGet's version rule and codes
/// ([`crate::packages`]); its warnings are printed here, once, and the builds it chose are returned.
///
/// # Errors
/// Every other `#:` directive, and a `#:package` that gets no build. The two shapes of an unhonored
/// directive are told apart because they call for opposite next steps -- a misspelling is fixed by
/// the author, an unhonored directive is not.
fn refuse_unhonored_directives(
    file: &str,
    source: &str,
    options: lamella_syntax::lexer::LexOptions,
) -> Result<Vec<crate::packages::Selected>, String> {
    let tokenized = lamella_syntax::lexer::tokenize_with(source, options);
    if !tokenized.diagnostics.is_empty() {
        return Ok(Vec::new());
    }
    let (mut selected, mut errors) = (Vec::new(), Vec::new());
    for directive in &tokenized.file_directives {
        if &*directive.name == "package" {
            let line = source
                .get(..directive.position as usize)
                .map_or(1, |before| before.matches('\n').count() + 1);
            let reference = crate::packages::PackageReference::from_directive(
                &directive.argument,
                u32::try_from(line).unwrap_or(u32::MAX),
            );
            match crate::packages::select(&reference) {
                Ok(one) => {
                    if let Some(warning) = &one.warning {
                        eprintln!("{}", warning.render(file));
                    }
                    selected.push(one);
                }
                Err(error) => errors.push(error.render(file)),
            }
            continue;
        }
        refuse_directive(directive)?;
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    Ok(selected)
}

/// The refusal for `directive`, a `#:` line this tool does not honor.
///
/// # Errors
/// Always: the directive, named, with what it asks for.
fn refuse_directive(directive: &lamella_syntax::lexer::FileDirective) -> Result<(), String> {
    let asks_for = match &*directive.name {
        "project" => "another project to reference, which needs a project system to resolve into",
        "include" => "another source file to compile with this one",
        "property" => "a build property",
        "sdk" => "an SDK to build against",
        other => return Err(format!("Unrecognized directive '{other}'.")),
    };
    Err(format!(
        "`#:{}` asks for {asks_for}, and this tool does not honor it.\n\n\
         It is refused rather than ignored: a program that built while the thing it asked for was \
         dropped\nwould run against something it did not ask for.",
        directive.name
    ))
}

/// `lamella board-module-run <file.py> --board <id>`.
///
/// **UNDOCUMENTED AND FOR THIS PROJECT'S OWN USE.** It is deliberately absent from `USAGE` and
/// from `lamella --help`, and the test beside the verb list asserts that absence so it cannot drift
/// back into the documented set by accident.
///
/// It runs the program on THIS machine with a board's generated `board` module on the import path.
/// That module is a fact table -- roles, pins, register addresses -- and nothing stands behind the
/// addresses, so what it answers is whether a program names a board's facts correctly, and never
/// what the hardware would do. **That is a check wearing a run-shaped verb, which is why it is not
/// one of `run`'s modes.**
pub fn board_module_run_command(args: &[String]) -> ExitCode {
    eprintln!(
        "lamella board-module-run: DEPRECATED and internal. It runs the program on this machine \
         with\n<board>'s generated `board` module on the import path -- a fact table, with nothing \
         behind the\naddresses. It answers whether a program NAMES a board's facts correctly and \
         nothing else.\nDo not build on it."
    );
    let spec = Spec {
        verb: "board-module-run",
        usage: None,
        values: &["--board"],
        repeats: &[],
        flags: &[],
        positional: Positional::One("source file"),
    };
    let parsed = match args::parse_or_halt(args, &spec) {
        Ok(parsed) => parsed,
        Err(halt) => return halt.code(),
    };
    let path = match parsed.only_positional("board-module-run", "source file") {
        Ok(path) => Path::new(path).to_path_buf(),
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let Some(id) = parsed.value("--board") else {
        eprintln!("lamella board-module-run: --board <board> is required; it is the whole point.");
        return ExitCode::FAILURE;
    };
    if let Err(error) = catalog::resolve(id) {
        eprintln!("lamella board-module-run: {error}");
        return ExitCode::FAILURE;
    }
    let (language, source) = match read(&path) {
        Ok(read) => read,
        Err(error) => {
            eprintln!("lamella board-module-run: {error}");
            return ExitCode::FAILURE;
        }
    };
    match language {
        Language::CSharp => {
            eprintln!(
                "lamella board-module-run: {} is C#. This path serves a generated `board` MODULE, \
                 which is Python's\nshape; a C# program reaches a board surface through a \
                 generated assembly it does not link.",
                path.display()
            );
            ExitCode::FAILURE
        }
        Language::Python => run_python(&path, &source, Some(id)).finish(),
        Language::JavaScript => {
            eprintln!(
                "lamella board-module-run: {} is JavaScript. This path serves a generated `board` \
                 MODULE, which is\nPython's shape; this JavaScript profile has no module loader \
                 at all, so nothing could import it.",
                path.display()
            );
            ExitCode::FAILURE
        }
    }
}

/// `lamella build <file> [--board <id>] [--out <path>]`: produce the artifact a device runs.
pub fn build_command(args: &[String]) -> ExitCode {
    if args.first().is_some_and(|first| {
        first == crate::msbuild::REFERENCES
            || first == crate::msbuild::COMPILE
            || first == crate::msbuild::PUBLISH
            || first == crate::msbuild::PACKAGES
            || first == crate::msbuild::DEBUG
    }) {
        return crate::msbuild::build(args);
    }
    let usage = usage();
    let spec = Spec {
        verb: "build",
        usage: Some(&usage),
        values: &["--board", "--out", "--format", REF_DIR, RUNTIME_SUPPORT_DIR],
        repeats: &[],
        flags: &["--unsafe", crate::flash::CLASS_LIBRARY_FLAG, crate::flash::FLAT_FLAG, crate::flash::DEBUG_FLAG],
        positional: Positional::One("source file"),
    };
    let parsed = match args::parse_or_halt(args, &spec) {
        Ok(parsed) => parsed,
        Err(halt) => return halt.code(),
    };
    let path = match parsed.only_positional("build", "source file") {
        Ok(path) => Path::new(path).to_path_buf(),
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(board) = parsed.value("--board")
        && let Err(refusal) = args::known_board("build", board)
    {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    if let Some(name) = parsed.value("--format")
        && lamella_flash_routes::artifact::Output::parse(name).is_err()
    {
        eprintln!("{}", unknown_format(name));
        return ExitCode::FAILURE;
    }
    let folders = match Folders::from_options(&parsed, "build") {
        Ok(folders) => folders,
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };
    let (language, source) = match read(&path) {
        Ok(read) => read,
        Err(error) => {
            eprintln!("lamella build: {error}");
            return ExitCode::FAILURE;
        }
    };

    let tier = match crate::flash::Tier::from_options(&parsed, "build") {
        Ok(tier) => tier,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let libraries: Vec<crate::flash::Library> = Vec::new();

    if let Some(name) = parsed.value("--format") {
        let board = match crate::project::board_for_build("build", &path, parsed.value("--board")) {
            Ok(board) => board,
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        };
        return build_flashable(
            &path,
            &source,
            language,
            name,
            board.as_deref(),
            parsed.value("--out"),
            parsed.flag("--unsafe"),
            tier,
            &libraries,
            &folders,
            crate::flash::build_kind(&parsed),
        );
    }

    if parsed.flag(crate::flash::DEBUG_FLAG) {
        eprintln!(
            "{}",
            crate::flash::debug_flag_where_nothing_is_built(
                "build",
                "Without --format this builds the ordinary artifact -- an assembly, a baked image or \
                 a\nPython bundle -- and none of those is the image a chip runs.",
                &format!(
                    "--format <format> asks for the image a chip takes:\n\n\x20   lamella build \
                     <file> --board <board> --format bin {}",
                    crate::flash::DEBUG_FLAG
                ),
                "Nothing was built.",
            )
        );
        return ExitCode::FAILURE;
    }

    if let Some(flag) = crate::flash::Tier::typed(&parsed) {
        eprintln!(
            "{}",
            crate::flash::tier_flag_where_nothing_links(
                "build",
                flag,
                "Without --format this builds the ordinary artifact -- an assembly, a baked image \
                 or a\nPython bundle -- and none of those has a link step.",
                &format!(
                    "--format <format> asks for the image a chip takes, which is the build that \
                     links:\n\n\x20   lamella build <file> --board <board> --format bin {flag}"
                ),
                "Nothing was built.",
            )
        );
        return ExitCode::FAILURE;
    }

    if crate::flash::is_project(&path) {
        eprintln!(
            "lamella build: {} is a project, and this build is not producing a chip image.\n\n\
             --format <format> asks for the image a chip takes, which is the artifact a project \
             describes:\n\n\
             \x20   lamella build {} --board <board> --format bin\n\n\
             Nothing was built.",
            path.display(),
            path.display()
        );
        return ExitCode::FAILURE;
    }

    let built = match language {
        Language::CSharp => {
            build_csharp(&path, &source, parsed.flag("--unsafe"), parsed.value("--board"), &folders)
        }
        Language::Python => build_python(&path, &source, None, parsed.value("--board")),
        Language::JavaScript => Err(no_file_of_javascript(&path)),
    };
    let built = match built {
        Ok(built) => built,
        Err(error) => {
            if error.starts_with("lamella build: ") {
                eprintln!("{error}");
            } else {
                eprintln!("lamella build: {error}");
            }
            return ExitCode::FAILURE;
        }
    };

    let fit = match parsed.value("--board").map(|board_id| fit_of(board_id, &built)) {
        None => None,
        Some(Ok(fit)) => Some(fit),
        Some(Err(refusal)) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(answer) = &fit
        && let Some(over) = answer.over()
    {
        eprintln!(
            "lamella build: the {} does not fit {}: it is {over} B more than {} holds.\n\
             Nothing was written.",
            built.what,
            parsed.value("--board").unwrap_or_default(),
            answer.place()
        );
        return ExitCode::FAILURE;
    }

    let out = match parsed.value("--out") {
        Some(given) => Path::new(given).to_path_buf(),
        None => path.with_extension(built.extension),
    };
    if let Err(error) = std::fs::write(&out, &built.bytes) {
        eprintln!("lamella build: write {}: {error}", out.display());
        return ExitCode::FAILURE;
    }
    println!("Wrote {} ({} B)", out.display(), built.bytes.len());
    println!("{}", built.detail());
    if let Some(fit) = fit {
        println!("Fit: {}", fit.summary(&built));
    }
    ExitCode::SUCCESS
}

/// The refusal of a `--format` this build does not write, naming the ones it does.
fn unknown_format(name: &str) -> String {
    let formats: Vec<&str> =
        lamella_flash_routes::artifact::Output::all().map(|output| output.extension()).collect();
    let named = match formats.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => formats.join(""),
    };
    args::refusal("build", &format!("--format \"{name}\" is not a format this build writes: {named}"))
}

/// The verb's usage text.
///
/// **THE FORMATS ARE READ FROM THE TABLE `--format` IS PARSED AGAINST**, one row each, so this text
/// cannot offer a format the parser refuses or leave out one it takes.
fn usage() -> String {
    let formats: String = lamella_flash_routes::artifact::Output::all()
        .map(|output| match output.gloss() {
            Some(gloss) => format!("\n{:36}{:<5}  {gloss}", "", output.extension()),
            None => format!("\n{:36}{}", "", output.extension()),
        })
        .collect();
    format!(
        "\
Usage:
  lamella build <file> [--board <board>] [--format <format>] [--out <path>]

Build a program and write the output to a file.

Arguments:
  <file>  The program: a .cs file, a .csproj project or a .py file.

Options:
  --board <board>                 The board ID to build for, as `lamella boards` lists it. Output
                                  too large for the board is refused, and a .lmli or .lpyc build
                                  ends with a Fit line.
  --format <format>               Write an AOT image for --board, in one of these formats:{formats}
                                  Default: a .lmli image for the resident interpreter firmware, or
                                  a .lpyc bundle for a Python program.
  --out <path>                    The file to write. Default: <file> with the output's extension.
  --nostdlib                      Build the flat tier: the program alone, with no class library.
                                  Only with --format, and not with --format elf.
  --debug                         Build a Debug image, for a debugger. Default: a Release image.
                                  Only with --format.
  --unsafe                        Allow C# unsafe code.
  --ref-dir <folder>              The class library's folder. Default: LAMELLA_REF_DIR.
  --runtime-support-dir <folder>  The runtime support archives' folder. Default:
                                  LAMELLA_RUNTIME_SUPPORT_DIR.

What happens:
  The build writes nothing until it has succeeded. It then writes the output, and beside a .bin
  or .elf image a <image>.manifest.json sidecar that `lamella flash` checks the image against, and
  names each file it wrote. A build that is refused exits 1 and leaves the folder as it found it.

Examples:
  lamella build Program.cs --board raspberrypi-pico-2
  lamella build Program.cs --board raspberrypi-pico-2 --format uf2

Details:
  With --format, the build is an AOT image: the program linked with the class library and the
  runtime support archive, so it may allocate, use floating point and call into System.*. That is
  exactly what `lamella flash` takes. The class-library tier covers fewer boards than the flat
  tier, and a board it has no plan for is refused, naming the boards there are. The output says
  which tier built it.

  On the class-library tier, the collector reclaims an object without finalizing it, so a
  finalizer (a class's ~destructor) never runs there.

  The image is a Release build, optimized, unless --debug asks for a Debug build: every parameter
  and local kept where a debugger can read it, and every statement given an address, at a cost in
  size. The output says which. A project built by `dotnet` takes its build from its configuration.

  A class-library image is always compiled with its debug information, Release or Debug. --format
  elf writes it beside the image, and every other format sets it aside, so the image a board is
  written with is the one --format elf describes. The flat tier has no debug information.

  A .lmli image carries the corlib and the libraries the program was compiled against, keeping
  only what Main reaches, so the program may call into System.* and System.Device.Gpio on the
  board.

  A .csproj builds every .cs beside it as one program and links the assemblies its <Reference>
  elements name, each by its <HintPath>. It goes with --format, which is the build that links. A
  project that names its board with <LamellaTargetBoard> needs no --board.
"
    )
}

/// Why `lamella build --format` makes no image of the Python program at `path`, and what runs it.
fn no_image_of_python(path: &Path) -> String {
    let file = command_path(path);
    format!(
        "{}: --format writes an image of a C# program only. A Python program runs on a board whose Lamella \
         firmware runs Python.\n\
         Run it here with lamella run {file}, or on such a board with lamella run {file} --device <device>.\n\
         Without --format, lamella build writes the .lpyc bundle that lamella deploy sends to such a board.",
        path.display()
    )
}

/// Why `lamella build` makes no file of the JavaScript program at `path`, and what runs it.
fn no_file_of_javascript(path: &Path) -> String {
    let file = command_path(path);
    format!(
        "{}: lamella build writes no file for a JavaScript program, which is precompiled as it is sent to a \
         board.\n\
         Run it here with lamella run {file}, or on a board whose Lamella firmware runs JavaScript with \
         lamella run {file} --device <device>.",
        path.display()
    )
}

/// `lamella build <file> --board <id> --format <f>`: the image a chip takes, written to a file and
/// nowhere else.
///
/// **THIS IS THE VERB THAT MAKES AN IMAGE WITHOUT PUTTING IT ANYWHERE**, which is what a release
/// pipeline, a colleague on another machine, and a vendor's own programming tool all need. What it
/// writes is byte-for-byte what `deploy --board` would have written to the chip; the only
/// difference is where it goes.
fn build_flashable(
    path: &Path,
    source: &str,
    language: Language,
    format_name: &str,
    board_id: Option<&str>,
    out: Option<&str>,
    unsafe_code: bool,
    tier: crate::flash::Tier,
    libraries: &[crate::flash::Library],
    folders: &Folders,
    kind: lamella_aot::BuildKind,
) -> ExitCode {
    let refusal = match language {
        Language::CSharp => None,
        Language::Python => Some(no_image_of_python(path)),
        Language::JavaScript => Some(no_file_of_javascript(path)),
    };
    if let Some(refusal) = refusal {
        eprintln!("lamella build: {refusal}");
        return ExitCode::FAILURE;
    }
    let output = match lamella_flash_routes::artifact::Output::parse(format_name) {
        Ok(output) => output,
        Err(error) => {
            eprintln!("lamella build: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Some(board_id) = board_id else {
        eprintln!(
            "lamella build: --format wants --board too, or a project that names its board with \
             <LamellaTargetBoard>.\n\n\
             A record format describes an image for a specific chip -- its addresses are that \
             chip's -- so\nthere is no board-independent answer to write."
        );
        return ExitCode::FAILURE;
    };
    let format = match output {
        lamella_flash_routes::artifact::Output::Image(format) => format,
        lamella_flash_routes::artifact::Output::Elf => {
            return build_debug_elf(path, source, board_id, out, unsafe_code, tier, libraries, folders, kind);
        }
    };

    let (image, base) =
        match crate::flash::image_for_board(path, source, board_id, unsafe_code, tier, libraries, folders, kind) {
            Ok(built) => built,
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        };
    let format = match (format, crate::flash::uf2_family_for_board(board_id)) {
        (lamella_flash_routes::artifact::Format::Uf2 { .. }, None) => {
            eprintln!(
                "lamella build: {board_id} is not written by copying an image to a volume, so a \
                 UF2 for it\nwould name no chip family and every bootloader would refuse it. Try \
                 --format hex or bin."
            );
            return ExitCode::FAILURE;
        }
        (format, Some(family)) => format.for_family(family),
        (format, None) => format,
    };
    let rendered = format.render(&image, base);
    let out = match out {
        Some(given) => Path::new(given).to_path_buf(),
        None => path.with_extension(format.extension()),
    };
    if let Err(error) = std::fs::write(&out, &rendered) {
        eprintln!("lamella build: write {}: {error}", out.display());
        return ExitCode::FAILURE;
    }
    let manifest = match format {
        lamella_flash_routes::artifact::Format::Bin => {
            let manifest = lamella_flash_routes::manifest::for_bin(board_id, base, &rendered, &producer());
            match write_manifest_beside(&out, &manifest) {
                Ok(written) => written,
                Err(refusal) => {
                    eprintln!("{refusal}");
                    return ExitCode::FAILURE;
                }
            }
        }
        _ => None,
    };
    println!("Wrote {} ({} B)", out.display(), rendered.len());
    if let Some(manifest) = manifest {
        println!("Manifest: {}", manifest.display());
    }
    println!("{}: {} B at {base:#010x}", image_name(format), image.len());
    if let Some(heap) = crate::flash::heap_line(board_id, &image) {
        println!("{}", capitalized(&heap));
    }
    println!("Tier: {}", tier.summary());
    println!("Build: {}", crate::flash::build_kind_summary(kind));
    if let Some(license) = crate::wifi_license::line(board_id, &image, folders) {
        println!("{license}");
    }
    println!("Next: lamella flash {} --board {board_id}", command_path(&out));
    ExitCode::SUCCESS
}

/// `lamella build <file> --board <id> --class-library --format elf`: the image with the program's
/// debug information, as the linked ELF a debugger takes as the program.
///
/// **ITS LOADED BYTES ARE THE IMAGE `deploy --class-library` WRITES** for the same build kind,
/// Release or Debug, because every class-library image is compiled with its debug information:
/// the image formats set the debug information aside, and
/// this writes it beside the image. So the file is as flashable as the image formats -- `lamella
/// flash` reads an ELF -- a debugger shown it is shown the program the board runs, and a debugger
/// can attach to any board a class-library image of the same program was deployed to. The flat
/// tier is compiled without debug information and has no ELF.
fn build_debug_elf(
    path: &Path,
    source: &str,
    board_id: &str,
    out: Option<&str>,
    unsafe_code: bool,
    tier: crate::flash::Tier,
    libraries: &[crate::flash::Library],
    folders: &Folders,
    kind: lamella_aot::BuildKind,
) -> ExitCode {
    if let Some(refusal) = elf_refusal(tier) {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    let elf =
        match crate::flash::debug_elf_for_board(path, source, board_id, unsafe_code, libraries, folders, kind) {
            Ok(elf) => elf,
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        };
    let loaded = match lamella_elf::flat_image(&elf) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("lamella build: the ELF this built does not read back as one: {error:?}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(refusal) = crate::flash::refuse_unless_it_fits("build", board_id, &loaded.bytes) {
        eprintln!("{refusal}");
        return ExitCode::FAILURE;
    }
    let out = match out {
        Some(given) => Path::new(given).to_path_buf(),
        None => path.with_extension(lamella_flash_routes::artifact::Output::Elf.extension()),
    };
    let manifest = match write_elf_with_record(&out, &elf, board_id, "build") {
        Ok(written) => written,
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::FAILURE;
        }
    };
    println!("Wrote {} ({} B)", out.display(), elf.len());
    if let Some(manifest) = manifest {
        println!("Manifest: {}", manifest.display());
    }
    println!("ELF image: {} B at {:#010x}, with debug information", loaded.bytes.len(), loaded.base);
    if let Some(heap) = crate::flash::heap_line(board_id, &loaded.bytes) {
        println!("{}", capitalized(&heap));
    }
    println!("Tier: {}", tier.summary());
    println!("Build: {}", crate::flash::build_kind_summary(kind));
    if let Some(license) = crate::wifi_license::line(board_id, &loaded.bytes, folders) {
        println!("{license}");
    }
    println!("Next: lamella flash {} --board {board_id}", command_path(&out));
    ExitCode::SUCCESS
}

/// The console channel the record beside `elf`, an image built for `board_id`, states; `None` where
/// the build cannot show that the image carries exactly that channel.
///
/// **A RECORD NEVER STATES A CHANNEL ITS IMAGE DOES NOT HAVE.** It states `memory` only where the
/// image names Lamella's console ring, the board's default channel is `memory`, and the board links
/// a runtime support archive of its own, which this tree builds with the ring as its only console.
/// An archive several boards share carries whatever console it was built with, so an image linked
/// against one states no channel.
fn record_channel(board_id: &str, elf: &[u8]) -> Option<&'static str> {
    let own_archive = lamella_flash_routes::programmer_for(board_id)
        .ok()
        .and_then(|row| row.aot_target)
        .is_some_and(crate::tiers::per_board);
    let default = lamella_catalog::load_board(board_id).map(|board| lamella_catalog::console_default(&board));
    let names_ring = matches!(lamella_probe_console::ring_in(elf), Ok((lamella_probe_console::LAMELLA_RING, _)));
    (own_archive && names_ring && default == Some(lamella_catalog::ConsoleChannel::Memory)).then_some("memory")
}

/// What wrote an image, as the manifest beside it names it.
fn producer() -> String {
    format!("lamella {}", crate::TOOL_VERSION)
}

/// Writes `elf`, the linked ELF of an image for `board_id`, to `out`, and its record beside it: the
/// one pair `build --format elf` and `dotnet publish` both write.
///
/// # Errors
/// A file that could not be written, worded for `verb`.
pub(crate) fn write_elf_with_record(
    out: &Path,
    elf: &[u8],
    board_id: &str,
    verb: &str,
) -> Result<Option<std::path::PathBuf>, String> {
    std::fs::write(out, elf).map_err(|error| format!("lamella {verb}: write {}: {error}", out.display()))?;
    let mut manifest = lamella_flash_routes::manifest::for_elf(board_id, elf, &producer());
    manifest.console_channel = record_channel(board_id, elf).map(str::to_owned);
    write_manifest_beside(out, &manifest)
}

/// Writes `lmli`, an image Lamella's firmware runs for `board_id`, to `out`, and its record beside it,
/// as `dotnet publish` writes them: the record states the interpreter's model, so every publish
/// records how its image runs.
///
/// # Errors
/// A file that could not be written, worded for `verb`.
#[cfg_attr(not(feature = "bake"), allow(dead_code))]
pub(crate) fn write_lmli_with_record(out: &Path, lmli: &[u8], board_id: &str, verb: &str) -> Result<(), String> {
    std::fs::write(out, lmli).map_err(|error| format!("lamella {verb}: write {}: {error}", out.display()))?;
    let manifest = lamella_flash_routes::manifest::for_lmli(board_id, lmli, &producer());
    lamella_flash_routes::manifest::write(out, &manifest).map(|_| ()).map_err(|why| {
        let _ = std::fs::remove_file(lamella_flash_routes::manifest::path_for(out));
        format!("lamella {verb}: wrote {}, but not the manifest beside it: {why}", out.display())
    })
}

/// Writes `manifest` beside `out`, the file `build` just wrote, when the file's extension is the
/// format the record states.
///
/// **THE RECORD IS WHAT `lamella flash` CHECKS THE FILE AGAINST.** With it beside the file, `flash`
/// takes the board from the record and refuses a board the image was not built for, and it refuses
/// bytes the record does not describe. The record describes `.elf` and `.bin` files alone, so a
/// file named otherwise gets none: a record beside a file it cannot describe would stop every write
/// of that file.
///
/// # Errors
/// A record that could not be written. Any record an earlier build left beside the file is removed
/// then, because it describes other bytes and would refuse these.
fn write_manifest_beside(
    out: &Path,
    manifest: &lamella_flash_routes::manifest::Manifest,
) -> Result<Option<std::path::PathBuf>, String> {
    if lamella_flash_routes::artifact::classify_format(out).as_deref() != Some(manifest.format.as_str()) {
        return Ok(None);
    }
    lamella_flash_routes::manifest::write(out, manifest).map(Some).map_err(|why| {
        let _ = std::fs::remove_file(lamella_flash_routes::manifest::path_for(out));
        format!("lamella build: wrote {}, but not the manifest beside it: {why}", out.display())
    })
}

/// Why `--format elf` cannot be written on `tier`, or `None` where it can.
///
/// **ONLY THE CLASS-LIBRARY TIER CARRIES DEBUG INFORMATION INTO AN IMAGE**, so on the flat tier the
/// refusal names the option to drop, and the formats the flat tier's image can be written in
/// instead.
fn elf_refusal(tier: crate::flash::Tier) -> Option<String> {
    if tier == crate::flash::Tier::ClassLibrary {
        return None;
    }
    Some(format!(
        "lamella build: --format elf writes the image with the program's debug information, and \
         only the\nclass-library tier carries debug information into an image. Drop {}, or \
         write the flat\ntier's image in a format that carries none:\n\n\x20   {}\n\n\
         Nothing was built.",
        crate::flash::FLAT_FLAG,
        lamella_flash_routes::artifact::Format::listing()
    ))
}

/// The name of each artifact this verb can produce, named once so the rule about those names is
/// asked of the names the code uses rather than of a copy of them.
const BAKED_FLASH_IMAGE: &str = "baked flash image";
#[cfg(any(test, not(feature = "bake")))]
const ASSEMBLY: &str = "assembly";
const PYTHON_BUNDLE: &str = "Python bundle";

/// What a build produced.
struct Built {
    /// The artifact.
    bytes: Vec<u8>,
    /// The extension it is conventionally written with.
    extension: &'static str,
    /// What the artifact IS, in the terms the rest of the toolchain uses for it.
    ///
    /// **A NOUN PHRASE, BECAUSE TWO OF ITS THREE READERS PUT IT IN THE MIDDLE OF A SENTENCE.**
    /// It follows "cannot run this" and "the number compared is the", so anything that is not a
    /// plain name for the thing arrives inside prose that then reads as nonsense. A warning about
    /// the artifact belongs in [`Built::note`]; this is only its name.
    what: &'static str,
    /// A warning about the artifact, shown beside its name where it is REPORTED and nowhere else.
    ///
    /// Separate from [`Built::what`] because a name and a warning are read in different places:
    /// this is printed in parentheses after the artifact line, where a reader is looking at what
    /// they just got, and it is never spliced into a sentence about the board.
    note: Option<&'static str>,
    /// **WHETHER THIS ARTIFACT IS LOADED INTO FIRMWARE ALREADY ON THE BOARD**, rather than being the
    /// whole flash occupant.
    ///
    /// A fit verdict over an artifact of this kind presumes a board that can HOLD that firmware, and
    /// a board declaring no carrier never can. And its headroom is an upper bound, since the board's
    /// flash holds that firmware too, which the artifact's size does not count. Declared by the
    /// artifact rather than reconstructed at the comparison, which is how an answer gets attached to
    /// the wrong tier, and an artifact kind added later has to state its own.
    loaded_into_firmware: bool,
}

impl Built {
    /// The line `build` prints under the file it wrote, naming what was written.
    fn detail(&self) -> String {
        match (self.what, self.note) {
            (BAKED_FLASH_IMAGE, _) => "Baked image for the resident interpreter".to_owned(),
            (PYTHON_BUNDLE, _) => "Python bundle for the resident interpreter".to_owned(),
            (what, Some(note)) => format!("{} ({note})", capitalized(what)),
            (what, None) => capitalized(what),
        }
    }
}

/// `text` with its first letter a capital.
fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// What `build` calls an image written in `format`.
fn image_name(format: lamella_flash_routes::artifact::Format) -> &'static str {
    match format {
        lamella_flash_routes::artifact::Format::Bin => "Raw binary image",
        lamella_flash_routes::artifact::Format::IntelHex => "Intel HEX image",
        lamella_flash_routes::artifact::Format::SRecord => "Motorola S-record image",
        lamella_flash_routes::artifact::Format::Uf2 { .. } => "UF2 image",
    }
}

/// `path` as a command line takes it: in quotes when it holds a space.
fn command_path(path: &Path) -> String {
    let shown = path.display().to_string();
    if shown.contains(char::is_whitespace) { format!("\"{shown}\"") } else { shown }
}

/// Compile a C# program to a .NET assembly.
///
/// **THE ASSEMBLY IS NAMED AFTER THE FILE, WHICH IS WHY THIS DOES NOT GO THROUGH THE REPL COMPILE
/// SEAM.** `LcscCompiler::compile` names every assembly `__Repl` and gives its debug info the
/// source path `Repl.cs`, which is exactly right for a submission typed at a prompt and wrong for
/// an artifact written to disk: the name is what another assembly REFERENCES, and the source path
/// is where a debugger looks. `run` can use the seam because neither is observable there.
///
/// A `--features bake` build turns the assembly into the flash image a device runs; without it the
/// assembly is as far as this verb goes. See the crate documentation for why that feature is not
/// on by default.
///
/// An image for `board` carries the board's bus table and binds against its family's builds; the
/// assembly alone carries neither, so the board does not change it.
fn build_csharp(
    path: &Path,
    source: &str,
    unsafe_code: bool,
    board: Option<&str>,
    folders: &Folders,
) -> Result<Built, String> {
    #[cfg(not(feature = "bake"))]
    let _ = board;
    #[cfg(feature = "bake")]
    {
        let (assembly, references) =
            compile_csharp_assembly_with_references(path, source, unsafe_code, &[], board, "build", folders)?;
        let image = crate::bake::bake(assembly, &references, lamella_wire_host::boards::bus_table(board))?;
        return Ok(Built {
            bytes: image,
            extension: "lmli",
            what: BAKED_FLASH_IMAGE,
            note: None,
            loaded_into_firmware: true,
        });
    }
    #[cfg(not(feature = "bake"))]
    let (assembly, _) =
        compile_csharp_assembly_with_corlib(path, source, unsafe_code, &[], None, "build", folders)?;
    #[cfg(not(feature = "bake"))]
    Ok(Built {
        bytes: assembly,
        extension: "dll",
        what: ASSEMBLY,
        note: Some("not a flash image: this build has no bake feature"),
        loaded_into_firmware: true,
    })
}

/// Compile a C# file to a .NET assembly named after it, and the corlib the program was BOUND
/// against.
///
/// The one place a source FILE becomes an assembly, so `build` and `flash` cannot disagree about
/// what compiling one means -- which reference assemblies it binds against, what the assembly is
/// called, and what its debug info says the source path is.
///
/// **A BAKED IMAGE CARRIES, AND THE LINKED TIER LINKS, THE SAME CORLIB THE PROGRAM WAS BOUND
/// AGAINST, AND THAT IS WHY IT COMES BACK FROM HERE RATHER THAN FROM A SECOND LOOKUP.** Discovery walks an environment variable, then
/// beside the executable, then the development tree, and a second walk can answer differently from
/// the first -- a variable set between them, a file appearing beside the binary. A program bound
/// against one corlib and linked against another would produce an image whose method tokens resolve
/// to the wrong members, which is a wrong answer at run time rather than a link error.
///
/// `libraries` are the class libraries named on the command line, **in the order given**: the
/// program BINDS against them here and LINKS against them later, and it has to be the same set in
/// the same order or the build would resolve a name at compile time that the link cannot find.
///
/// The class library is the one `folders` names, or else the one the tool finds without it.
///
/// # Errors
/// The compiler's diagnostics, rendered as `CSnnnn` lines, or the emit error when binding was
/// clean and a construct is not lowered; a reference set carrying no corlib to hand back; or a
/// named library that is not a readable assembly.
pub fn compile_csharp_assembly_with_corlib(
    path: &Path,
    source: &str,
    unsafe_code: bool,
    libraries: &[crate::flash::Library],
    board: Option<&str>,
    verb: &str,
    folders: &Folders,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    compile_csharp_file(path, source, unsafe_code, libraries, board, verb, false, folders)
        .map(|compiled| (compiled.assembly, compiled.corlib))
}

/// As [`compile_csharp_assembly_with_corlib`], handing back the WHOLE set the program was bound
/// against rather than its corlib alone -- the corlib first, then in the order the compiler searched
/// them. A baked image takes the program's libraries from this set, for the reason it takes the
/// corlib from it: a second lookup can answer differently from the one the compile made.
///
/// # Errors
/// As [`compile_csharp_assembly_with_corlib`].
#[cfg_attr(not(feature = "bake"), allow(dead_code))]
pub fn compile_csharp_assembly_with_references(
    path: &Path,
    source: &str,
    unsafe_code: bool,
    libraries: &[crate::flash::Library],
    board: Option<&str>,
    verb: &str,
    folders: &Folders,
) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
    compile_csharp_file(path, source, unsafe_code, libraries, board, verb, false, folders)
        .map(|compiled| (compiled.assembly, compiled.references))
}

/// The set a compile with `compiler`'s discovered references and `libraries` was bound against, in
/// the order it searched them: the discovered set, corlib first, then the declared libraries.
fn bound_against(compiler: &LcscCompiler, libraries: &[crate::flash::Library]) -> Vec<Vec<u8>> {
    let mut bound: Vec<Vec<u8>> = compiler.references().to_vec();
    bound.extend(libraries.iter().map(|library| library.bytes().to_vec()));
    bound
}

/// As [`compile_csharp_assembly_with_corlib`], compiled for a debugger: the program, the corlib it
/// was bound against, and the Portable PDB that maps its IL back to its source.
///
/// **THE PDB NAMES THE SOURCE BY ITS ABSOLUTE PATH** ([`document_path`]), because that is the path
/// an editor sends with a breakpoint. The compiler's diagnostics still name the file as it was
/// typed.
///
/// # Errors
/// As [`compile_csharp_assembly_with_corlib`], plus a path that cannot be made absolute.
pub fn compile_csharp_for_debugging(
    path: &Path,
    source: &str,
    unsafe_code: bool,
    libraries: &[crate::flash::Library],
    board: Option<&str>,
    verb: &str,
    folders: &Folders,
) -> Result<Debuggable, String> {
    let compiled = compile_csharp_file(path, source, unsafe_code, libraries, board, verb, true, folders)?;
    compiled.debuggable(|| format!("lamella {verb}: {}", path.display()))
}

/// A C# program compiled for a debugger, as [`compile_csharp_for_debugging`] and
/// [`compile_project_for_debugging`] produce it.
pub struct Debuggable {
    /// The assembly.
    pub assembly: Vec<u8>,
    /// The corlib the program was bound against, which is the one its link has to take.
    pub corlib: Vec<u8>,
    /// The standalone Portable PDB: each method's sequence points and local names, and each
    /// source by its absolute path.
    pub pdb: Vec<u8>,
    /// The libraries the class-library tier links beside the corlib ([`link_libraries`]): the rest
    /// of the set the program was bound against. The tier carries the ones the program references.
    pub libraries: Vec<Vec<u8>>,
}

pub(crate) use lamella_wire_host::refusal::names_the_corlib;

/// The libraries a class-library image may link beside `corlib`: every assembly of `references`, the
/// set the program was bound against, that parses and is not named as the corlib -- in the order the
/// compiler searched them, which is first-declarer-wins.
///
/// **THE WHOLE SET, AND THE TIER TAKES WHAT THE PROGRAM REFERENCES**, as the bake does. A project
/// names `Lamella.Hardware`; `Lamella.Hardware` names `Lamella.Hardware.Facts`, the facts the board
/// supplies; handed only the project's own references, the link would meet the facts' types as
/// nothing and refuse `TargetBoard`'s constructor, which calls into them.
pub(crate) fn link_libraries(references: &[Vec<u8>], corlib: &[u8]) -> Vec<Vec<u8>> {
    let Ok(corlib) = lamella_metadata::Assembly::read(corlib) else {
        return Vec::new();
    };
    references
        .iter()
        .filter(|bytes| {
            lamella_metadata::Assembly::read(bytes).is_ok_and(|library| {
                !library
                    .assembly_name()
                    .is_some_and(|name| names_the_corlib(name, &corlib))
            })
        })
        .cloned()
        .collect()
}

/// What one compilation produced: the assembly, its corlib, the whole reference set it was bound
/// against, and the PDB when one was asked for.
struct Compiled {
    assembly: Vec<u8>,
    corlib: Vec<u8>,
    /// Every assembly the program was bound against, in the order the compiler searched them: the
    /// discovered set, corlib first, then the libraries a project names.
    references: Vec<Vec<u8>>,
    pdb: Option<Vec<u8>>,
}

impl Compiled {
    /// This compilation as a [`Debuggable`], or a refusal led by `subject` when it carries no PDB.
    fn debuggable(self, subject: impl FnOnce() -> String) -> Result<Debuggable, String> {
        let Compiled {
            assembly,
            corlib,
            references,
            pdb,
        } = self;
        match pdb {
            Some(pdb) => Ok(Debuggable {
                libraries: link_libraries(&references, &corlib),
                assembly,
                corlib,
                pdb,
            }),
            None => Err(format!(
                "{}: the compiler was asked for debug information and wrote none.",
                subject()
            )),
        }
    }
}

/// The path a debugger is given for a source file: absolute, and with no `.` or `..` in it.
///
/// **AN EDITOR SENDS A BREAKPOINT WITH THE FILE'S ABSOLUTE PATH, AND THE DEBUG INFORMATION HAS TO
/// NAME THE SAME ONE.** A relative path names the directory the build happened to run in, which
/// no editor sends. The `.` and `..` components are resolved from the path alone, not from the
/// disk, so a symbolic link stays where the developer wrote it.
pub(crate) fn document_path(path: &Path) -> std::io::Result<String> {
    let absolute = std::path::absolute(path)?;
    Ok(without_dot_segments(&absolute).display().to_string())
}

/// `path` with its `.` and `..` components resolved from the path alone: a `..` removes the
/// component before it, and at the root it stays at the root.
fn without_dot_segments(path: &Path) -> std::path::PathBuf {
    let mut resolved = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

/// The one single-file compilation behind [`compile_csharp_assembly_with_corlib`] and
/// [`compile_csharp_for_debugging`]; `debug` also asks the compiler for the PDB.
///
/// **ONE PATH, SO A PROGRAM IS BOUND THE SAME WAY WHETHER IT IS DEPLOYED OR DEBUGGED**: against
/// the same references in the same order, under the same assembly name and the same options.
///
/// A build for `board` binds against its family's builds where the shared ones would be
/// ([`lamella_wire_host::boards::ReferenceSet`]), so the image carries and links the drivers the board's buses
/// take.
fn compile_csharp_file(
    path: &Path,
    source: &str,
    unsafe_code: bool,
    libraries: &[crate::flash::Library],
    board: Option<&str>,
    verb: &str,
    debug: bool,
    folders: &Folders,
) -> Result<Compiled, String> {
    let set = folders.reference_set(board).map_err(|error| format!("lamella {verb}: {error}"))?;
    let compiler = set.compiler();
    let mut references: Vec<lamella_metadata::Assembly> = compiler
        .references()
        .iter()
        .filter_map(|bytes| lamella_metadata::Assembly::read(bytes).ok())
        .collect();
    for library in libraries {
        let parsed = lamella_metadata::Assembly::read(library.bytes()).map_err(|error| {
            format!(
                "lamella {verb}: {} is not a readable .NET assembly: {error:?}\n\n\
                 A <Reference> wants a path to a built `.dll`. `lcsc /target:library` \
                 produces one.",
                library.path().display()
            )
        })?;
        references.push(parsed);
    }
    let name = assembly_name(path);
    let options = lamella_syntax::lexer::LexOptions {
        unsafe_code,
        file_based: true,
        ..Default::default()
    };
    let typed = path.display().to_string();
    let _packages = refuse_unhonored_directives(&typed, source, options.clone())?;
    let document = if debug {
        document_path(path).map_err(|error| {
            format!(
                "lamella: {typed}: cannot make it an absolute path for its debug information: \
                 {error}"
            )
        })?
    } else {
        typed.clone()
    };
    let compiled = lamella_assemble::compile_source_with(
        source,
        &document,
        &name,
        &name,
        &references,
        debug,
        options,
    );
    let Some(image) = compiled.image else {
        return Err(render_diagnostics(&compiled, &typed, source));
    };
    let Some(corlib) = compiler.references().first().cloned() else {
        return Err("the compiler found no reference assemblies".to_owned());
    };
    let references = bound_against(compiler, libraries);
    set.refuse_unmet(&image, &references).map_err(|why| format!("lamella {verb}: {why}"))?;
    Ok(Compiled {
        assembly: image,
        corlib,
        references,
        pdb: compiled.pdb,
    })
}

/// A metadata assembly name derived from `path`.
///
/// A path may hold spaces, dots and separators; an assembly name is an identifier that other
/// assemblies write down. Anything outside the identifier set folds to `_`, and an empty or
/// digit-leading stem gains a prefix, so every file produces a name something can reference.
fn assembly_name(path: &Path) -> String {
    let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or("program");
    let mut name: String = stem
        .chars()
        .map(|ch| if ch.is_alphanumeric() || ch == '_' { ch } else { '_' })
        .collect();
    if name.is_empty() || name.starts_with(|ch: char| ch.is_ascii_digit()) {
        name.insert(0, '_');
    }
    name
}

/// Compile every source a project names into ONE assembly, and the corlib it was bound against.
///
/// **THE PROJECT'S FILES ARE ONE COMPILATION, NOT SEVERAL.** Each file's types enter one model
/// before any body binds, so a type declared in one names a type declared in another -- which is
/// what a multi-file compilation means and what somebody splitting a program across files expects.
/// Compiling them separately and linking after would make declaration order across files matter.
///
///
/// # Errors
/// A source that cannot be read, the compiler's diagnostics, or a declared reference that is not a
/// readable assembly.
pub fn compile_project_assembly(
    project: &crate::project::Project,
    libraries: &[crate::flash::Library],
    board: Option<&str>,
    verb: &str,
    folders: &Folders,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    compile_project(project, libraries, board, verb, false, folders)
        .map(|compiled| (compiled.assembly, compiled.corlib))
}

/// As [`compile_project_assembly`], handing back the whole set the program was bound against, as
/// [`compile_csharp_assembly_with_references`] does for a file.
///
/// # Errors
/// As [`compile_project_assembly`].
#[cfg_attr(not(feature = "bake"), allow(dead_code))]
pub fn compile_project_assembly_with_references(
    project: &crate::project::Project,
    libraries: &[crate::flash::Library],
    board: Option<&str>,
    verb: &str,
    folders: &Folders,
) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
    compile_project(project, libraries, board, verb, false, folders)
        .map(|compiled| (compiled.assembly, compiled.references))
}

/// As [`compile_project_assembly`], compiled for a debugger: the program, its corlib, and the
/// Portable PDB, which names each of the project's sources by its absolute path
/// ([`document_path`]).
///
/// # Errors
/// As [`compile_project_assembly`], plus a source path that cannot be made absolute.
pub fn compile_project_for_debugging(
    project: &crate::project::Project,
    libraries: &[crate::flash::Library],
    board: Option<&str>,
    verb: &str,
    folders: &Folders,
) -> Result<Debuggable, String> {
    let compiled = compile_project(project, libraries, board, verb, true, folders)?;
    compiled.debuggable(|| format!("lamella {verb}: {}", project.assembly_name))
}

/// The one project compilation behind [`compile_project_assembly`] and
/// [`compile_project_for_debugging`]; `debug` also asks the compiler for the PDB. A build for
/// `board` binds as [`compile_csharp_file`] describes.
fn compile_project(
    project: &crate::project::Project,
    libraries: &[crate::flash::Library],
    board: Option<&str>,
    verb: &str,
    debug: bool,
    folders: &Folders,
) -> Result<Compiled, String> {
    for warning in &project.package_warnings {
        eprintln!("{warning}");
    }
    let set = folders.reference_set(board).map_err(|error| format!("lamella {verb}: {error}"))?;
    compile_project_against(project, libraries, &set, verb, debug)
}

/// A project's program compiled against `set`, a set the caller chose: what `dotnet build` hands
/// over binds against the corlib and the libraries the project references, and nothing else.
///
/// # Errors
/// As [`compile_project_assembly`].
pub(crate) fn compile_project_assembly_against(
    project: &crate::project::Project,
    libraries: &[crate::flash::Library],
    set: &lamella_wire_host::boards::ReferenceSet,
    verb: &str,
) -> Result<Vec<u8>, String> {
    compile_project_against(project, libraries, set, verb, false).map(|compiled| compiled.assembly)
}

/// As [`compile_project_assembly_against`], compiled for a debugger, as
/// [`compile_project_for_debugging`] compiles a project file: what `dotnet publish` hands over
/// becomes the image a debugger takes as the program.
///
/// # Errors
/// As [`compile_project_for_debugging`].
pub(crate) fn compile_project_for_debugging_against(
    project: &crate::project::Project,
    libraries: &[crate::flash::Library],
    set: &lamella_wire_host::boards::ReferenceSet,
    verb: &str,
) -> Result<Debuggable, String> {
    let compiled = compile_project_against(project, libraries, set, verb, true)?;
    compiled.debuggable(|| format!("lamella {verb}: {}", project.assembly_name))
}

/// The compile behind [`compile_project`], against the set it is handed.
fn compile_project_against(
    project: &crate::project::Project,
    libraries: &[crate::flash::Library],
    set: &lamella_wire_host::boards::ReferenceSet,
    verb: &str,
    debug: bool,
) -> Result<Compiled, String> {
    let compiler = set.compiler();
    let mut references: Vec<lamella_metadata::Assembly> = compiler
        .references()
        .iter()
        .filter_map(|bytes| lamella_metadata::Assembly::read(bytes).ok())
        .collect();
    for library in libraries {
        let parsed = lamella_metadata::Assembly::read(library.bytes()).map_err(|error| {
            format!(
                "lamella {verb}: {} is not a readable .NET assembly: {error:?}\n\n\
                 A <Reference> wants a path to a built `.dll`. `lcsc /target:library` \
                 produces one.",
                library.path().display()
            )
        })?;
        references.push(parsed);
    }
    let mut texts = Vec::with_capacity(project.sources.len());
    let mut documents = Vec::with_capacity(project.sources.len());
    for source in &project.sources {
        let text = crate::text::read_text(source).map_err(|error| {
            format!(
                "lamella {verb}: read {}: {error}\n\n\
                 The project names it, so the build stops rather than compiling a program \
                 that is missing\na file.",
                source.display()
            )
        })?;
        let typed = source.display().to_string();
        documents.push(if debug {
            document_path(source).map_err(|error| {
                format!(
                    "lamella {verb}: {typed}: cannot make it an absolute path for its debug \
                     information: {error}"
                )
            })?
        } else {
            typed.clone()
        });
        texts.push((text, typed));
    }
    let sources: Vec<(&str, &str)> = texts
        .iter()
        .zip(&documents)
        .map(|((text, _), document)| (text.as_str(), document.as_str()))
        .collect();
    let options = lamella_syntax::lexer::LexOptions {
        unsafe_code: project.allow_unsafe,
        file_based: project.file_based,
        defines: project.defines.iter().map(|symbol| symbol.as_str().into()).collect(),
        version: project.lang_version.unwrap_or_default(),
        ..Default::default()
    };
    let compiled = lamella_assemble::compile_sources_with(
        &sources,
        &project.assembly_name,
        &project.assembly_name,
        &references,
        debug,
        options,
    );
    let Some(image) = compiled.image else {
        return Err(render_multi_diagnostics(&compiled, &texts));
    };
    let Some(corlib) = compiler.references().first().cloned() else {
        return Err("the compiler found no reference assemblies".to_owned());
    };
    let references = bound_against(compiler, libraries);
    set.refuse_unmet(&image, &references).map_err(|why| format!("lamella {verb}: {why}"))?;
    Ok(Compiled {
        assembly: image,
        corlib,
        references,
        pdb: compiled.pdb,
    })
}

/// A multi-file compilation's diagnostics, each attributed to the file it came from.
///
/// **THE FILE NAME IS THE POINT.** A project compiles several sources into one assembly, so a bare
/// `CS0246` with no path leaves the reader searching every file they listed -- and the diagnostic
/// lists arrive parallel to the input order precisely so that does not have to happen. The line
/// and column come with it, out of the text of the file the diagnostic is attributed to.
fn render_multi_diagnostics(
    compiled: &lamella_assemble::MultiCompilation,
    sources: &[(String, String)],
) -> String {
    if let Some(emit_error) = &compiled.emit_error {
        return format!("error: {}: {emit_error}", emit_error.headline());
    }
    let mut text = String::new();
    for (per_file, (file_text, path)) in compiled.diagnostics.iter().zip(sources) {
        for diagnostic in per_file {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&diagnostic.render(path, file_text));
        }
    }
    if text.is_empty() {
        text.push_str("compilation produced no image");
    }
    if text.contains("CS0227") {
        text.push_str(
            "\n\nunsafe code is off by default, as it is in csc without /unsafe. Turn it on in the \
             project:\n    <AllowUnsafeBlocks>true</AllowUnsafeBlocks>",
        );
    }
    text
}

/// A single file's diagnostics, each naming the file and the line it came from -- or, when binding
/// was clean and a construct is not lowered, the emit error.
///
/// `path` and `source` are the ones that were compiled: the location is read out of the text the
/// diagnostic's span indexes, so a caller that passed a different file would report a real code
/// at an imaginary line.
fn render_diagnostics(
    compiled: &lamella_assemble::Compilation,
    path: &str,
    source: &str,
) -> String {
    if let Some(emit_error) = &compiled.emit_error {
        return format!("{path}: error: {}: {emit_error}", emit_error.headline());
    }
    let mut text = String::new();
    for diagnostic in &compiled.diagnostics {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&diagnostic.render(path, source));
    }
    if text.is_empty() {
        text.push_str("compilation produced no image");
    }
    if text.contains("CS0227") {
        text.push_str(
            "\n\nunsafe code is off by default, as it is in csc without /unsafe. Pass --unsafe to \
             allow it:\n    lamella build <file> --unsafe",
        );
    }
    text
}

/// A JavaScript program precompiled for a board that runs JavaScript: the script parsed here, every
/// early error refused here, and the engine's precompiled form sent, since the board carries no parser.
///
/// # Errors
/// A script with an early error, each error said with the file it is in.
pub(crate) fn javascript_artifact(path: &Path, source: &str, _resolved: Option<&Path>, _board: Option<&str>) -> Result<Vec<u8>, String> {
    let parsed = lamella_js_frontend::parse_script(source);
    if parsed.has_errors() {
        let errors: Vec<String> = parsed
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.is_error())
            .map(|diagnostic| format!("{}: {}", path.display(), diagnostic.message))
            .collect();
        return Err(errors.join("\n"));
    }
    Ok(lamella_js_frontend::bytecode::encode(&parsed.program, &lamella_js_frontend::bytecode::Options::minimal()))
}

/// Compile a Python program to the bundle a device runs.
/// The bundle `lamella build <path> --board <board>` writes, for a board that runs Python: the bytes a
/// `--device` route sends it. `resolved` is what the entry's name resolved to when `source` was read,
/// as [`compile_python`] takes it.
///
/// # Errors
/// A program that does not compile, or a bundle that does not read back.
pub(crate) fn python_bundle(path: &Path, source: &str, resolved: Option<&Path>, board: Option<&str>) -> Result<Vec<u8>, String> {
    build_python(path, source, resolved, board).map(|built| built.bytes)
}

fn build_python(path: &Path, source: &str, resolved: Option<&Path>, board: Option<&str>) -> Result<Built, String> {
    let bundle = compile_python(path, source, resolved, board)?;
    let modules = bundle.modules.len();
    let bytes = bundle.encode(lamella_py_bytecode::FeatureFlags::FIRST_LIGHT);
    match lamella_py_bytecode::Bundle::decode(&bytes) {
        Ok((round_tripped, _)) if round_tripped.modules.len() == modules => {}
        Ok((round_tripped, _)) => {
            return Err(format!(
                "the bundle encoded {modules} module(s) and decoded {}",
                round_tripped.modules.len()
            ));
        }
        Err(error) => return Err(format!("the bundle does not decode: {error:?}")),
    }
    Ok(Built {
        bytes,
        extension: "lpyc",
        what: PYTHON_BUNDLE,
        note: None,
        loaded_into_firmware: true,
    })
}

/// Why no fit verdict can be given for `built` on `board`, when that is the case.
///
/// **A BOARD THAT DECLARES NO CARRIER CANNOT RUN AN ARTIFACT THAT IS LOADED INTO FIRMWARE**, so the
/// arithmetic is sound and the question is the wrong one. A carrier records how a Lamella Link wire
/// reaches a board; a part with no room for an interpreter and a wire protocol declares none, and
/// then there is no resident firmware for an image to be loaded into, and never will be.
///
/// **THE HEADROOM IS NOT MERELY UNHELPFUL THERE -- THE CAVEAT ABOVE IT IS FALSE.** That caveat says
/// the figure excludes "the serve firmware already resident on the board", which asserts a firmware
/// this board cannot hold: a reader is told the number is an upper bound because of something that
/// does not exist.
///
/// Answered here rather than inside the fit rule because the rule is given a byte count and this
/// needs the artifact's TIER. `lamella fit --board <id> --image-bytes <n>` and the editor's fit tool
/// are handed a bare number and structurally cannot know it; this path holds the artifact.
fn no_carrier_refusal(
    board_id: &str,
    board: &lamella_bsp_gen::strata::BoardTable,
    built: &Built,
) -> Option<String> {
    if !built.loaded_into_firmware || !board.carrier.kind.is_empty() {
        return None;
    }
    Some(format!(
        "lamella build: {board_id} cannot run this {}.\n\n\
         It declares no carrier -- no Lamella Link wire reaches it -- so there is no resident \
         firmware for\nthis artifact to be loaded into, and a flash headroom figure would measure \
         it against a tier the\nboard does not have.\n\n\
         That is a property of the part rather than a gap in this build. `lamella boards` lists \
         what each\nboard can be given.\n\n\
         Nothing was written.",
        built.what
    ))
}

/// "Does this fit on that board", answered about what was just built.
///
/// **THIS IS THE HALF `fit` CANNOT REACH ON ITS OWN.** `lamella fit` wants an image size, and this
/// is the verb that produces one; without it the question can be asked only by somebody who
/// already knows the answer.
struct FitAnswer {
    /// The verdict about the artifact's size on the board the build was for.
    verdict: lamella_bsp_gen::fit::FitVerdict,
    /// The same against the flash in which the board's C# firmware keeps a program, for a baked image and
    /// a board that states how much that is. It is then the answer: the whole flash holds the firmware too.
    store: Option<lamella_bsp_gen::fit::Fit>,
}

impl FitAnswer {
    /// By how many bytes the artifact is too large for [`Self::place`], when it is.
    fn over(&self) -> Option<i64> {
        match self.store.as_ref().unwrap_or(&self.verdict.flash_fit) {
            lamella_bsp_gen::fit::Fit::Exceeds { over } => Some(*over),
            _ => None,
        }
    }

    /// What the artifact is measured against, as a sentence names it.
    fn place(&self) -> &'static str {
        if self.store.is_some() { "the firmware's program store" } else { "the board's flash" }
    }

    /// The answer as `build` prints it about `built`, in one line: the full assumptions and limits
    /// are `lamella fit`'s, where they are asked for.
    fn summary(&self, built: &Built) -> String {
        if let Some(lamella_bsp_gen::fit::Fit::Fits { headroom }) = &self.store {
            return format!("{headroom} B to spare in {}.", self.place());
        }
        match self.store.as_ref().unwrap_or(&self.verdict.flash_fit) {
            lamella_bsp_gen::fit::Fit::Fits { headroom } if built.loaded_into_firmware => {
                format!("at most {headroom} B to spare; resident interpreter firmware is not counted.")
            }
            lamella_bsp_gen::fit::Fit::Fits { headroom } => format!("{headroom} B to spare."),
            lamella_bsp_gen::fit::Fit::Exceeds { over } => format!("{over} B over."),
            lamella_bsp_gen::fit::Fit::Unknown { missing } => format!("not known: {missing}."),
        }
    }
}

/// The fit of `built` on `board_id`, or the refusal of a build for a board that cannot run it.
///
/// # Errors
/// A board that resolves to no part row, an artifact too large to measure, and a board with no
/// firmware for the artifact to be loaded into.
fn fit_of(board_id: &str, built: &Built) -> Result<FitAnswer, String> {
    let (board, part) = catalog::resolve(board_id).map_err(|error| format!("lamella build: {error}"))?;
    let image_bytes = i64::try_from(built.bytes.len())
        .map_err(|_| "lamella build: the artifact is too large to compare against a budget".to_owned())?;
    if let Some(refusal) = no_carrier_refusal(board_id, &board, built) {
        return Err(refusal);
    }
    let store = if built.what == BAKED_FLASH_IMAGE { fit_program_store(&board, image_bytes) } else { None };
    Ok(FitAnswer { verdict: fit(&board, &part, image_bytes), store })
}

/// Read a source file and decide its language.
fn read(path: &Path) -> Result<(Language, String), String> {
    if crate::flash::is_project(path) {
        return Ok((Language::CSharp, String::new()));
    }
    let language = Language::of(path)?;
    let source = match language {
        Language::CSharp => crate::text::read_text(path),
        Language::Python | Language::JavaScript => {
            std::fs::read_to_string(path).map_err(|error| error.to_string())
        }
    }
    .map_err(|error| format!("read {}: {error}", path.display()))?;
    Ok((language, source))
}

/// Nanoseconds since the Unix epoch. Saturates rather than panicking on a system clock set before
/// 1970, which is a broken machine rather than a program error.
fn host_wall_ns() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_nanos()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// Nanoseconds from a fixed origin in this process, which is all a monotonic clock promises.
fn host_monotonic_ns() -> i64 {
    use std::sync::OnceLock;
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(std::time::Instant::now);
    i64::try_from(origin.elapsed().as_nanos()).unwrap_or(i64::MAX)
}

fn host_sleep_ns(nanos: i64) {
    std::thread::sleep(std::time::Duration::from_nanos(nanos.max(0).unsigned_abs()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_flash_routes::manifest;

    /// A scratch directory of the test's own.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lamella-program-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// **`build` WRITES THE RECORD BESIDE AN `.elf` AND A `.bin`**, and `lamella flash` reads it
    /// back as describing exactly the bytes written, for the board they were built for.
    #[test]
    fn build_writes_the_record_beside_an_elf_and_a_bin() {
        let dir = scratch("manifest-written");
        let elf = dir.join("app.elf");
        std::fs::write(&elf, b"elf bytes").expect("the ELF");
        write_manifest_beside(&elf, &manifest::for_elf("raspberrypi-pico-2", b"elf bytes", &producer())).expect("written");
        let read = manifest::read(&elf).expect("readable").expect("present");
        manifest::check_identity(&read, b"elf bytes", Some("elf")).expect("it describes the bytes");
        assert_eq!(read.board, "raspberrypi-pico-2");
        assert_eq!(read.producer, Some(format!("lamella {}", crate::TOOL_VERSION)));

        let bin = dir.join("app.bin");
        std::fs::write(&bin, [0u8; 64]).expect("the bin");
        write_manifest_beside(&bin, &manifest::for_bin("raspberrypi-pico-2", 0x1000_0000, &[0u8; 64], &producer()))
            .expect("written");
        let read = manifest::read(&bin).expect("readable").expect("present");
        manifest::check_identity(&read, &[0u8; 64], Some("bin")).expect("it describes the bytes");
        assert_eq!(read.base, Some(0x1000_0000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A debug ELF naming `objects` as `(name, address, size)`, as the class-library build writes one.
    fn elf_naming(objects: &[(&'static str, u32, u32)]) -> Vec<u8> {
        let named: Vec<lamella_elf::NamedObject<'_>> = objects
            .iter()
            .map(|&(name, address, size)| lamella_elf::NamedObject { name, section: name, address, size })
            .collect();
        lamella_elf::write_debuggable_executable_with_objects(lamella_elf::Machine::Arm, &[0x00, 0xBF], 0, 0x1000_0000, true, &[], &named)
    }

    /// **A RECORD NEVER STATES A CHANNEL ITS IMAGE DOES NOT HAVE.** The image of a board that links an
    /// archive of its own -- an RP2350 board or a micro:bit -- states `memory` when it names Lamella's
    /// ring, and none when it names no ring, or RHU's.
    #[test]
    fn a_record_states_only_the_channel_its_image_has() {
        let ring = elf_naming(&[(lamella_probe_console::LAMELLA_RING, 0x2000_8000, 16 + 16384)]);
        let rhu = elf_naming(&[(lamella_probe_console::RHU_RING, 0x2000_8000, 16 + 16384)]);
        let neither = elf_naming(&[]);
        for board in [
            "raspberrypi-pico-2",
            "raspberrypi-pico-2-w",
            "pimoroni-pico-plus-2",
            "pimoroni-pico-plus-2-w",
            "bbc-micro-bit-v1",
            "bbc-micro-bit-v2",
            "adafruit-feather-rp2350-hstx",
            "adafruit-feather-rp2350-hstx-psram",
            "adafruit-metro-rp2350",
            "adafruit-metro-rp2350-psram",
            "pimoroni-pico-lipo-2",
            "pimoroni-pico-lipo-2-xl-w",
            "sparkfun-iot-redboard-rp2350",
        ] {
            assert_eq!(record_channel(board, &ring), Some("memory"), "{board}");
            assert_eq!(record_channel(board, &neither), None, "{board}: no ring");
            assert_eq!(record_channel(board, &rhu), None, "{board}: RHU's ring");
        }
    }

    /// **A FILE THE RECORD CANNOT DESCRIBE GETS NONE**: a `.uf2`, a `.hex`, an `.s19`, a name no
    /// format has, and a file whose name says another format than the record's. A record beside a
    /// file it cannot describe would stop every `lamella flash` of that file.
    #[test]
    fn a_file_the_record_cannot_describe_gets_none() {
        let dir = scratch("manifest-none");
        for name in ["app.uf2", "app.hex", "app.s19", "app.img", "app.elf"] {
            let out = dir.join(name);
            std::fs::write(&out, b"bytes").expect("the file");
            let record = manifest::for_bin("raspberrypi-pico-2", 0x1000_0000, b"bytes", &producer());
            write_manifest_beside(&out, &record).expect("nothing to write");
            assert!(!manifest::path_for(&out).exists(), "{name} got a record");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **A trapped run's output is on screen before its trap report**, in the one screen both
    /// streams write to. Standard output is buffered by line and standard error is not, so output
    /// that ends mid-line waits in its buffer while the report goes straight out.
    #[test]
    fn a_trapped_runs_output_is_on_screen_before_its_trap_report() {
        use std::cell::RefCell;
        use std::io::{LineWriter, Write};
        use std::rc::Rc;

        #[derive(Clone)]
        struct Screen(Rc<RefCell<Vec<u8>>>);
        impl Write for Screen {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let screen = Screen(Rc::new(RefCell::new(Vec::new())));
        let mut out = LineWriter::new(screen.clone());
        let mut err = screen.clone();
        for (stream, text) in
            [(output::STDOUT, "hello, with no newline"), (output::DEBUG, "for a debugger"), (output::STDERR, "TRAP: unhandled exception: System.Exception: boom\n")]
        {
            show(OutputChunk { stream, flags: 0, text }, &mut out, &mut err);
        }
        drop(out);

        let shown = String::from_utf8(screen.0.borrow().clone()).expect("text");
        assert_eq!(shown, "hello, with no newlineTRAP: unhandled exception: System.Exception: boom\n");
    }

    /// **A PROGRAM'S OWN ENDING IS NOT ANNOTATED**, whatever its code; a run that ended without
    /// one says so, as this tool's failure.
    #[test]
    fn a_programs_own_ending_is_not_annotated_and_a_lost_one_is_said() {
        let said = |ended: Ended| {
            let mut err = Vec::new();
            (say_a_lost_ending(ended, &mut err), String::from_utf8(err).expect("text"))
        };
        for code in [0, 3, 70, -1] {
            assert_eq!(said(Ended::Program(code)), (Ended::Program(code), String::new()));
        }
        let (ended, err) = said(Ended::Failed);
        assert_eq!(ended, Ended::Failed);
        assert!(err.starts_with("The run ended without the program's exit code"), "{err}");
    }

    /// A `run` command line's options end at its first `--`, and everything after it, a second `--`
    /// included, is the program's.
    #[test]
    fn a_run_command_line_ends_its_options_at_the_first_double_dash() {
        let line = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect::<Vec<String>>();
        let args = line(&["--built", "App.dll", "--device", "local", "--", "one", "--", "two words"]);
        let (options, program) = options_and_program_args(&args);
        assert_eq!(options, &line(&["--built", "App.dll", "--device", "local"])[..]);
        assert_eq!(program, &line(&["one", "--", "two words"])[..]);
        let bare = line(&["--built", "App.dll"]);
        let none: &[String] = &[];
        assert_eq!(options_and_program_args(&bare), (&bare[..], none));
    }

    /// The `Main` of [`a_source_file_and_a_project_hand_main_the_arguments_after_the_double_dash`]:
    /// 42 when it was handed exactly what that test gives it, and 10 plus the count otherwise.
    pub(super) const TAKES_ARGUMENTS: &str = "class Program { static int Main(string[] args) { \
        return args.Length == 3 && args[0] == \"one\" && args[1] == \"two words\" \
        && args[2] == \"--help\" ? 42 : 10 + args.Length; } }";

    /// **A RUN THAT CANNOT GIVE A PROGRAM ITS ARGUMENTS IS REFUSED, NOT RUN WITHOUT THEM:** a run on
    /// a board, from a source file as from `dotnet run`'s built assembly, before the board is
    /// opened, and a Python or a JavaScript program, which neither takes them.
    #[test]
    fn a_run_that_cannot_give_the_program_its_arguments_is_refused() {
        let line = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect::<Vec<String>>();
        let dir = std::env::temp_dir().join(format!("lamella-cli-{}-arguments-refused", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let source = dir.join("Program.cs");
        std::fs::write(&source, TAKES_ARGUMENTS).expect("write the program");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port on this machine");
        listener.set_nonblocking(true).expect("a listener that does not wait");
        let board = format!("tcp:{}", listener.local_addr().expect("its address"));
        let source = source.to_string_lossy().into_owned();
        let board = board.as_str();
        for options in [vec![source.as_str(), "--device", board], vec!["--built", "App.dll", "--device", board]] {
            let given = [options.clone(), vec!["--", "one"]].concat();
            assert_eq!(run_command(&line(&given)), Ended::Failed, "{given:?}");
            let opened = listener.accept().map(|_| ()).map_err(|error| error.kind());
            assert_eq!(opened, Err(std::io::ErrorKind::WouldBlock), "{given:?}: the board was opened");
        }
        for (name, program) in [("p.py", "print(\"ran\")\n"), ("p.js", "print(\"ran\");\n")] {
            let path = dir.join(name);
            std::fs::write(&path, program).expect("write the program");
            let path = path.to_string_lossy().into_owned();
            assert_eq!(run_command(&line(&[&path, "--", "one"])), Ended::Failed, "{name}");
            assert_eq!(run_command(&line(&[&path, "--"])), Ended::Program(0), "{name}: none given");
        }
        let refusal = arguments_refused_here(Language::JavaScript, &line(&["one", "two words"]));
        assert!(refusal.contains("a JavaScript program cannot take arguments, so nothing was run"), "{refusal}");
        assert!(refusal.contains("(given: \"one\", \"two words\")"), "{refusal}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Python program run on this machine from `source`.
    fn python(source: &str) -> PythonRun {
        python_run(Path::new("program.py"), source, None, None).expect("compiles")
    }

    /// **`sys.exit` GIVES ITS CODE BACK AS PYTHON DOES**: none or `None` is 0, an integer is
    /// itself, and anything else is printed on standard error and is 1.
    #[test]
    fn a_python_programs_exit_comes_back_as_python_gives_it() {
        assert_eq!(python("import sys\nsys.exit(3)\n").ended, Ended::Program(3));
        assert_eq!(python("import sys\nsys.exit(70)\n").ended, Ended::Program(70));
        assert_eq!(python("import sys\nsys.exit()\n").ended, Ended::Program(0));
        assert_eq!(python("import sys\nsys.exit(None)\n").ended, Ended::Program(0));
        let said = python("print('first')\nimport sys\nsys.exit('bye')\n");
        assert_eq!((said.ended, said.stdout.as_str(), said.stderr.as_str()), (Ended::Program(1), "first\n", "bye\n"));
        assert_eq!(python("print('done')\n").ended, Ended::Program(0));
    }

    /// **`SystemExit` IS THE BUILT-IN CLASS AND ITS SUBCLASSES, NOT A NAME**: a program's own class
    /// called `SystemExit` is an exception nothing caught, a subclass of the built-in one exits with its
    /// code, and an integer code past the interpreter's small integers is still that integer.
    #[test]
    fn system_exit_is_the_built_in_class_and_its_code_any_integer() {
        let own = python("class SystemExit(Exception):\n    pass\nraise SystemExit()\n");
        assert_eq!((own.ended, own.stderr.as_str()), (Ended::Uncaught, "SystemExit\n"));
        let sub = python("class ExitOK(SystemExit):\n    pass\nraise ExitOK(7)\n");
        assert_eq!((sub.ended, sub.stderr.as_str()), (Ended::Program(7), ""));
        let big = python("raise SystemExit(1073741824)\n");
        assert_eq!((big.ended, big.stderr.as_str()), (Ended::Program(1_073_741_824), ""));
    }

    /// **A `SystemExit`'s CODE IS ITS `code` ATTRIBUTE**, as CPython's `python` reads it: a code
    /// the program assigned wins over the arguments the exception was made with, the program reads the
    /// code it would end with, and a subclass whose `__init__` passes nothing up ends with 0. Each
    /// expectation is CPython's for the same program.
    #[test]
    fn a_system_exits_code_is_its_code_attribute() {
        let cases = [
            ("e = SystemExit('failure')\ne.code = 0\nraise e\n", Ended::Program(0), "", ""),
            ("e = SystemExit(0)\ne.code = 7\nraise e\n", Ended::Program(7), "", ""),
            ("e = SystemExit()\ne.code = 5\nraise e\n", Ended::Program(5), "", ""),
            (
                "class AppExit(SystemExit):\n    def __init__(self, msg, rc):\n        super().__init__(msg)\n        \
                 self.code = rc\nraise AppExit('shutting down', 3)\n",
                Ended::Program(3),
                "",
                "",
            ),
            ("e = SystemExit(2)\ne.code = 'gone'\nraise e\n", Ended::Program(1), "", "gone\n"),
            (
                "e = SystemExit(4)\nprint(e.code)\nprint(SystemExit().code)\nprint(SystemExit(1, 2).code)\n",
                Ended::Program(0),
                "4\nNone\n(1, 2)\n",
                "",
            ),
            ("class Quiet(SystemExit):\n    def __init__(self, rc):\n        pass\nraise Quiet(5)\n", Ended::Program(0), "", ""),
        ];
        for (source, ended, stdout, stderr) in cases {
            let run = python(source);
            assert_eq!((run.ended, run.stdout.as_str(), run.stderr.as_str()), (ended, stdout, stderr), "{source}");
        }
    }

    /// **A `SystemExit`'s CODE IS WHAT ITS `__init__` LAST SET, NOT ITS `args`**: `__init__` sets the
    /// code from the arguments it is given, and sets nothing when given none; a later change to `args`
    /// leaves the code alone; and a class attribute named `code` on a subclass is what the program and
    /// its exit read. Each expectation is CPython's for the same program.
    #[test]
    fn a_system_exits_code_is_set_by_its_init_and_not_read_from_its_args() {
        let cases = [
            ("e = SystemExit(5)\ne.args = ()\nraise e\n", Ended::Program(5), "", ""),
            ("e = SystemExit(0)\ne.args = ('failure',)\nraise e\n", Ended::Program(0), "", ""),
            ("e = SystemExit(7)\ne.args = (0,)\nprint(e.code)\nraise e\n", Ended::Program(7), "7\n", ""),
            ("e = SystemExit(0)\ne.code = 7\ne.__init__(0)\nraise e\n", Ended::Program(0), "", ""),
            ("e = SystemExit(7)\ne.code = 0\ne.__init__(5)\nprint(e.code)\nraise e\n", Ended::Program(5), "5\n", ""),
            ("e = SystemExit(7)\ne.code = 0\ne.__init__()\nprint(e.code)\nraise e\n", Ended::Program(0), "0\n", ""),
            ("e = SystemExit(1, 2)\ne.__init__(3)\nprint(e.code)\nraise e\n", Ended::Program(3), "3\n", ""),
            ("class E(SystemExit):\n    pass\ne = E(3)\ne.args = ()\nraise e\n", Ended::Program(3), "", ""),
            ("e = SystemExit(4)\ne.__init__(1, 2)\nprint(e.code)\n", Ended::Program(0), "(1, 2)\n", ""),
            ("class Exit(SystemExit):\n    code = 9\ne = Exit(0)\nprint(e.code)\nraise e\n", Ended::Program(9), "9\n", ""),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|&(source, ended, stdout, stderr)| {
                let run = python(source);
                let got = (run.ended, run.stdout.as_str(), run.stderr.as_str());
                (got != (ended, stdout, stderr)).then(|| format!("{source:?}: {got:?}, CPython {:?}", (ended, stdout, stderr)))
            })
            .collect();
        assert!(wrong.is_empty(), "{} of {} end otherwise than CPython:\n{}", wrong.len(), cases.len(), wrong.join("\n"));
    }

    /// **A `SystemExit`'s CODE IS READ AS THE PROGRAM READS IT**: a `code` property on a subclass runs
    /// its getter for the exit as it does for the program, and a getter that raises ends the run with
    /// 1, the exception's text on standard error. Each expectation is CPython's.
    #[test]
    fn a_system_exits_code_is_read_as_the_program_reads_it() {
        let property = "class Exit(SystemExit):\n    @property\n    def code(self):\n        return 7\n";
        let cases = [
            (format!("{property}e = Exit(0)\nprint(e.code)\nraise e\n"), Ended::Program(7), "7\n", ""),
            (
                "class Exit(SystemExit):\n    @property\n    def code(self):\n        raise ValueError('no code')\n\
                 raise Exit(0)\n"
                    .to_string(),
                Ended::Program(1),
                "",
                "0\n",
            ),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|(source, ended, stdout, stderr)| {
                let run = python(source);
                let got = (run.ended, run.stdout.as_str(), run.stderr.as_str());
                (got != (*ended, *stdout, *stderr)).then(|| format!("{source:?}: {got:?}, CPython {:?}", (ended, stdout, stderr)))
            })
            .collect();
        assert!(wrong.is_empty(), "{} of {} end otherwise than CPython:\n{}", wrong.len(), cases.len(), wrong.join("\n"));
    }

    /// **AN EXCEPTION NOTHING CAUGHT IS 1, REPORTED AS PYTHON'S LAST LINE REPORTS IT**, and what
    /// the program wrote to `sys.stderr` reaches standard error before it.
    #[test]
    fn a_python_exception_nothing_caught_is_one_and_its_stderr_is_shown() {
        let failed = python(
            "import sys\nsys.stderr.write('warned\\n')\nraise ValueError('not a number')\n",
        );
        assert_eq!(failed.ended, Ended::Uncaught);
        assert_eq!(failed.stderr, "warned\nValueError: not a number\n");
    }

    /// A JavaScript program written to a file of the test's own, run as `lamella run` runs it.
    fn javascript(name: &str, source: &str) -> Ended {
        let dir = std::env::temp_dir().join(format!("lamella-cli-{}-js-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let path = dir.join("program.js");
        std::fs::write(&path, source).expect("write the program");
        let ended = run_command(&[path.display().to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
        ended
    }

    /// **A JAVASCRIPT PROGRAM ENDS AS `node` ENDS IT**: 0 when it ran to its end, 1 when a throw
    /// nothing caught stopped it, and 1 when it did not parse.
    #[test]
    fn a_javascript_program_ends_as_node_ends_it() {
        assert_eq!(javascript("ok", "print(6 * 7);\n"), Ended::Program(0));
        assert_eq!(javascript("throws", "throw new Error('boom');\n"), Ended::Uncaught);
        assert_eq!(javascript("broken", "let = ;\n"), Ended::Failed);
    }

    /// **A JAVASCRIPT PROGRAM MAY COMPILE SOURCE WHILE IT RUNS** on this machine: `eval`, direct
    /// and indirect, and the `Function` constructor, which a board's image leaves out unless it is
    /// built with them.
    #[test]
    fn a_javascript_program_may_compile_source_while_it_runs() {
        let source = "function f() { var x = 6; return eval('x * 7'); }\n\
                      if (f() !== 42) throw new Error('direct eval');\n\
                      if ((0, eval)('typeof x') !== 'undefined') throw new Error('indirect eval');\n\
                      if (new Function('a', 'return a * 2')(21) !== 42) throw new Error('Function');\n";
        assert_eq!(javascript("compiles", source), Ended::Program(0));
    }

    /// **THE RUN AN SDK ASKS FOR IS CHOSEN BY `--manifest` ALONE, AND THE VERB A PERSON TYPES IS
    /// THE ONE IT WAS**: an image named as the file to run is refused as it always was, the image
    /// run's other options are unknown to the verb, and a `--manifest` after `--` is the program's.
    #[test]
    fn only_a_manifest_chooses_the_image_run_and_the_public_verb_is_unchanged() {
        let dir = std::env::temp_dir().join(format!("lamella-cli-{}-image-mode", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let image = dir.join("app.bin");
        std::fs::write(&image, b"bytes").expect("write the image");
        let source = dir.join("program.js");
        std::fs::write(&source, "print(1);\n").expect("write the program");
        let line = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();
        let (image, source) = (image.display().to_string(), source.display().to_string());
        assert_eq!(run_command(&line(&[&image])), Ended::Failed, "an image is no source file");
        for option in ["--probe", "--timeout"] {
            assert_eq!(run_command(&line(&[&source, option, "5"])), Ended::Failed, "{option}");
        }
        assert_eq!(run_command(&line(&[&source, "--", "--manifest", "m"])), Ended::Failed);
        let manifest = format!("{image}.manifest.json");
        assert_eq!(run_command(&line(&["--manifest", &manifest])), Ended::Failed, "no manifest there");
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) const PRINTS: &str = "class Program\n{\n    static void Main()\n    {\n        \
                          System.Console.WriteLine(\"from the project\");\n    }\n}\n";

    /// **A SOURCE IS READ AS lcsc READS IT:** a byte-order mark names UTF-8 or UTF-16, and it is not
    /// part of the program. A UTF-16 source was refused here before any compiler saw it, while
    /// `lcsc` compiled the same file.
    #[test]
    fn a_source_saved_with_a_byte_order_mark_reads_as_its_text() {
        let dir = std::env::temp_dir().join(format!("lamella-cli-{}-marked-source", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        for (what, bytes) in crate::text::as_windows_tools_save(PRINTS) {
            let path = dir.join("Program.cs");
            std::fs::write(&path, bytes).expect("write the program");
            let (language, text) = read(&path).unwrap_or_else(|error| panic!("{what}: {error}"));
            assert_eq!(language, Language::CSharp, "{what}");
            assert_eq!(text, PRINTS, "{what}: the text, without the mark");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Builds a `Compilation` carrying diagnostics and no image, which is the only state the two
    /// renderers below are reached in.
    fn failed(diagnostics: Vec<lamella_assemble::Diagnostic>) -> lamella_assemble::Compilation {
        lamella_assemble::Compilation {
            diagnostics,
            image: None,
            pdb: None,
            emit_error: None,
        }
    }

    /// A diagnostic in Lamella's own namespace at `offset` in some source.
    fn lamella_only(offset: u32) -> lamella_assemble::Diagnostic {
        lamella_assemble::Diagnostic {
            code: 1,
            namespace: lamella_syntax::diagnostic::CodeNamespace::Lam,
            severity: lamella_syntax::diagnostic::Severity::Error,
            message: String::from("this build cannot emit that construct"),
            span: lamella_syntax::span::Span::new(offset, offset + 1),
        }
    }

    /// What a single-file build PRINTS, pinned: the file, the line, the column, and Lamella's own
    /// prefix on a condition csc has no concept of.
    ///
    /// **THE EXACT TEXT IS THE ASSERTION.** Either renderer can be changed in any direction --
    /// prefix, location, severity word, ordering -- without another test in this crate noticing,
    /// so nothing short of the whole line pins what a reader is shown.
    #[test]
    fn a_single_file_build_names_the_file_the_line_and_the_namespace_it_is_reporting_in() {
        let source = "class C\n{\n    void M() { }\n}\n";
        let offset = source.find("void").expect("the fixture contains `void`") as u32;
        let rendered = render_diagnostics(&failed(vec![lamella_only(offset)]), "App.cs", source);
        assert_eq!(
            rendered,
            "App.cs(3,5): error LAM0001: this build cannot emit that construct"
        );
    }

    /// Each file's diagnostics are rendered against THAT file's text.
    ///
    /// **THE PAIRING IS THE DEFECT THIS CATCHES.** The diagnostic lists arrive parallel to the
    /// input order, so a renderer that zipped them against the wrong source would still print a
    /// real code and a real path -- and a line number taken from a different file, which is the
    /// kind of wrong answer a reader believes. The two fixtures put the same offset on different
    /// lines precisely so a crossed pairing cannot produce the expected text.
    #[test]
    fn a_project_build_renders_each_diagnostic_against_the_file_it_is_attributed_to() {
        let first = String::from("class First { void M() { } }");
        let second = String::from("class\nSecond\n{ void M() { } }");
        let texts = vec![
            (first, String::from("First.cs")),
            (second, String::from("Second.cs")),
        ];
        let compiled = lamella_assemble::MultiCompilation {
            diagnostics: vec![vec![lamella_only(10)], vec![lamella_only(10)]],
            image: None,
            pdb: None,
            emit_error: None,
        };
        let rendered = render_multi_diagnostics(&compiled, &texts);
        assert_eq!(
            rendered,
            concat!(
                "First.cs(1,11): error LAM0001: this build cannot emit that construct\n",
                "Second.cs(2,5): error LAM0001: this build cannot emit that construct"
            )
        );
    }

    fn artifact(what: &'static str, loaded_into_firmware: bool) -> Built {
        Built {
            bytes: vec![0; 1902],
            extension: "lmli",
            what,
            note: None,
            loaded_into_firmware,
        }
    }

    /// **THE ROOM A PROGRAM HAS IS THE ROOM THE FIRMWARE GIVES IT.** On a board that states how much flash
    /// its C# firmware keeps a program in, a baked image is measured against that, so the figure is the
    /// image's own and one too large for the firmware is refused, though the whole flash would hold it. A
    /// Python bundle is not that firmware's program, and is measured against the whole flash.
    #[test]
    fn a_baked_image_is_measured_against_the_boards_program_store() {
        const BOARD: &str = "espressif-esp32-c6-devkitc-1";
        let Ok((board, _)) = catalog::resolve(BOARD) else {
            return;
        };
        assert_eq!(board.interpreter.and_then(|record| record.program_store), Some(0x10_0000));
        let answer = |what: &'static str, bytes: usize| {
            let built = Built { bytes: vec![0; bytes], ..artifact(what, true) };
            let fit = fit_of(BOARD, &built).expect("a verdict");
            (fit.over(), fit.place(), fit.summary(&built))
        };
        let store = "the firmware's program store";
        assert_eq!(
            answer(BAKED_FLASH_IMAGE, 0x10_0000 - 16),
            (None, store, String::from("16 B to spare in the firmware's program store."))
        );
        assert_eq!(answer(BAKED_FLASH_IMAGE, 0x10_0000 + 16), (Some(16), store, String::from("16 B over.")));
        let (over, place, summary) = answer(PYTHON_BUNDLE, 0x10_0000 + 16);
        assert_eq!((over, place), (None, "the board's flash"));
        assert_eq!(
            summary,
            format!("at most {} B to spare; resident interpreter firmware is not counted.", 0x80_0000 - 0x10_0000 - 16)
        );
    }

    /// **A BOARD THAT CAN NEVER RUN THE ARTIFACT IS NOT ASKED WHETHER IT FITS.** For this board and
    /// this artifact, flash arithmetic alone would answer `FITS -- 14482 B of flash to spare` and
    /// exit 0, for a part whose own fact file says in published words that it "does not host an
    /// interpreter and a wire protocol": the arithmetic is right and the question is the wrong one.
    /// A loaded artifact needs a carrier, and this board declares none, so it is refused before
    /// the arithmetic.
    #[test]
    fn a_board_with_no_carrier_cannot_be_asked_whether_a_loaded_artifact_fits() {
        let Ok((board, _)) = catalog::resolve("muselab-nanoch32v003") else {
            return;
        };
        assert!(
            board.carrier.kind.is_empty(),
            "this board is the no-carrier case; the fixture moved"
        );
        let refusal = no_carrier_refusal(
            "muselab-nanoch32v003",
            &board,
            &artifact("baked flash image", true),
        )
        .expect("a board with no carrier cannot hold a loaded artifact");
        assert!(
            refusal.contains("muselab-nanoch32v003"),
            "it names the board: {refusal}"
        );
        assert!(
            refusal.contains("baked flash image"),
            "and what was built: {refusal}"
        );
        assert!(
            refusal.contains("no carrier"),
            "and the fact it read: {refusal}"
        );
        assert!(
            refusal.ends_with("\n\nNothing was written."),
            "and that nothing was written: {refusal}"
        );
        assert!(
            refusal.starts_with(
                "lamella build: muselab-nanoch32v003 cannot run this baked flash image."
            ),
            "the first line is a sentence: {refusal}"
        );
    }

    /// An artifact's NAME is a name, and its warning is carried apart from it.
    ///
    /// **THE NAME IS READ IN THREE PLACES AND TWO OF THEM ARE MID-SENTENCE**, following "cannot run
    /// this" and "the number compared is the". A name carrying a parenthetical warning is fine on
    /// the artifact line, where a reader is looking at what they just got, and arrives as nonsense
    /// in either sentence -- so the two are separate fields and this asks that they stay separate.
    ///
    /// Every artifact this verb can produce is asked, the build with no `bake` feature among them:
    /// that is the arm a developer on a workstation gets and the one least likely to be read in a
    /// refusal, and an artifact's name has to read correctly in the middle of one.
    #[test]
    fn an_artifacts_name_is_a_name_and_carries_no_warning_of_its_own() {
        for name in [BAKED_FLASH_IMAGE, ASSEMBLY, PYTHON_BUNDLE] {
            assert!(
                !name.contains('(') && !name.contains("NOT"),
                "{name:?} is a name with a warning in it, and two readers put it mid-sentence"
            );
        }
    }

    /// **A BOARD THAT DECLARES A CARRIER IS STILL ANSWERED.** The control, without which this rule
    /// could refuse everything and every assertion above would still pass.
    #[test]
    fn a_board_with_a_carrier_is_still_given_a_verdict() {
        let Ok((board, _)) = catalog::resolve("bbc-micro-bit-v2") else {
            return;
        };
        assert!(
            !board.carrier.kind.is_empty(),
            "this board is the carrier case; the fixture moved"
        );
        assert!(
            no_carrier_refusal(
                "bbc-micro-bit-v2",
                &board,
                &artifact("baked flash image", true)
            )
            .is_none(),
            "a board with a wire can hold resident firmware, so the question is a real one"
        );
    }

    /// An artifact that is NOT loaded into firmware is the whole flash occupant, so a board with no
    /// wire is exactly where it belongs -- that is how this part is reached.
    #[test]
    fn an_artifact_that_is_not_loaded_into_firmware_is_not_refused_for_a_missing_wire() {
        let Ok((board, _)) = catalog::resolve("muselab-nanoch32v003") else {
            return;
        };
        assert!(
            no_carrier_refusal(
                "muselab-nanoch32v003",
                &board,
                &artifact("bare-metal image", false)
            )
            .is_none(),
            "an image flashed whole needs no resident firmware and so needs no carrier"
        );
    }

    thread_local! {
        static PRINTED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// A JavaScript program runs, and reaches the host's output seam.
    ///
    /// **THE OUTPUT SEAM IS THE POINT.** ECMA-262 defines no `print` and no `console`, so a verb
    /// that wires the language and stops there runs programs that cannot say anything -- and does
    /// it without erroring, which reads as a broken tool rather than a missing seam. This asserts
    /// the seam is installed by calling it and reading back what arrived.
    #[test]
    fn a_javascript_program_runs_and_can_print() {
        let mut interpreter = Interpreter::new();
        interpreter.install_print(|line| PRINTED.with(|printed| printed.borrow_mut().push(line.to_owned())));
        interpreter.set_host_clock(Some(epoch_millis()), monotonic_millis);

        let outcome = interpreter
            .run_source("let t = 0; for (let i = 1; i <= 5; i++) { t += i * i; } print(t, [1, 2]);");
        assert!(matches!(outcome, Ok(Completion::Normal(_))), "{outcome:?}");
        PRINTED.with(|printed| {
            assert_eq!(printed.borrow().as_slice(), ["55 1,2"], "the host function was reached");
        });
    }

    /// The elapsed-time source is monotonic, which the wall clock is not.
    ///
    /// `Date.now()` anchors on the wall clock and ADDS elapsed monotonic time. Feeding the wall
    /// clock to both lets a backwards step make `Date.now()` go down between two calls, and code
    /// that subtracts two readings gets a negative duration.
    #[test]
    fn the_elapsed_time_source_never_goes_backwards() {
        let first = monotonic_millis();
        for _ in 0..1000 {
            assert!(monotonic_millis() >= first, "the monotonic source stepped backwards");
        }
    }

    /// The seed counts from the epoch and not from this process, which is what makes it VARY.
    ///
    /// **THE SEAM BESIDE IT IS THE TRAP.** `host_monotonic_ns` counts from the first call in this
    /// process, so it reads near zero at start-up on every run: wiring entropy to it compiles,
    /// looks wired, and seeds every run alike -- which is indistinguishable from not wiring it at
    /// all. And no reading taken INSIDE one run can tell the two apart, because an elapsed
    /// counter advances within a process exactly as a wall clock does. What separates them is the
    /// ORIGIN, so that is what is asserted.
    #[test]
    fn the_seed_counts_from_the_epoch_and_not_from_this_process() {
        const NANOS_AT_2020: u64 = 1_577_836_800_000_000_000;
        let first = seed();
        assert!(
            first > NANOS_AT_2020,
            "the seed is process-relative, so every run starts from the same place: {first}"
        );

        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(seed() > first, "the seed is fixed, so every run would seed alike");
    }

    /// And the seed reaches `Math.random`, which is what the verb was missing.
    ///
    /// An unseeded realm starts from a fixed constant deliberately -- the engine documents that as
    /// a stated deviation -- so a verb that installs output and a clock and stops there ships a
    /// `Math.random()` that returns the same sequence on every boot. The comparison is against
    /// THE VERB'S OWN REALM rather than one seeded here, so deleting the line from the verb is
    /// what turns this red.
    #[test]
    fn the_verbs_realm_moves_math_random_off_the_unseeded_sequence() {
        fn first_value(mut interpreter: Interpreter) -> String {
            match interpreter.run_source("Math.random()") {
                Ok(Completion::Normal(value)) => interpreter.describe(&value),
                other => panic!("Math.random() did not evaluate: {other:?}"),
            }
        }

        assert_ne!(
            first_value(Interpreter::new()),
            first_value(javascript_realm()),
            "the verb's realm did not install the seed, so Math.random() repeats across runs"
        );
    }

    /// Mixed-case extensions reach the same language branches after ASCII case folding.
    #[test]
    fn an_extension_names_its_language_whatever_its_case() {
        for (name, language) in [
            ("Blink.CS", Language::CSharp),
            ("MAIN.PY", Language::Python),
            ("Main.Py", Language::Python),
            ("APP.JS", Language::JavaScript),
        ] {
            assert_eq!(Language::of(Path::new(name)), Ok(language), "{name}");
        }
    }

    #[test]
    fn the_language_comes_from_the_extension_and_an_unknown_one_names_the_known_ones() {
        assert_eq!(Language::of(Path::new("Program.cs")), Ok(Language::CSharp));
        assert_eq!(Language::of(Path::new("main.py")), Ok(Language::Python));
        assert_eq!(Language::of(Path::new("blink.js")), Ok(Language::JavaScript));
        let error = Language::of(Path::new("app.ts")).expect_err("refuses");
        assert!(error.contains(".cs") && error.contains(".py"), "got {error}");
        let bare = Language::of(Path::new("Makefile")).expect_err("refuses");
        assert!(bare.contains(".cs"), "a file with no extension is refused too: {bare}");

        let swift = Language::of(Path::new("greeting.swift")).expect_err("refuses");
        assert!(
            swift.contains("lamella flash") && swift.contains(".elf"),
            "an already-built image has somewhere to go and the refusal says where: {swift}"
        );
    }

    fn directives(source: &str) -> Result<(), String> {
        refuse_unhonored_directives(
            "Program.cs",
            source,
            lamella_syntax::lexer::LexOptions { file_based: true, ..Default::default() },
        )
        .map(|_| ())
    }

    /// The compiler validates no directive name -- it hands `name` through untouched -- so this
    /// is the only thing between a misspelling and a program that builds without the dependency
    /// it asked for. Both shapes are refused, and they are told apart because the fixes differ.
    #[test]
    fn no_file_directive_is_accepted_and_ignored() {
        directives("class P { static void Main() { } }").expect("a file with none compiles");

        let typo = directives("#:pacakge Newtonsoft.Json\nclass P { static void Main() { } }")
            .expect_err("a misspelling is refused");
        assert!(typo.contains("Unrecognized directive 'pacakge'"), "named back: {typo}");
        assert!(!typo.contains("CS"), "no CS code on an SDK-layer error: {typo}");

        let known = directives("#:property LangVersion=11\nclass P { static void Main() { } }")
            .expect_err("a recognized directive we do not honor is refused too");
        assert!(known.contains("#:property"), "names the directive: {known}");
        assert!(
            !known.contains("Unrecognized"),
            "a directive we know is not a misspelling, and the fixes differ: {known}"
        );

        directives("#:package System.Device.Gpio@4.2.0\nclass P { static void Main() { } }")
            .expect("a provided package is honored");
        let foreign = directives("#:package System.Device.Gpio@4.2.0\n#:package Newtonsoft.Json@13.0.3\nclass P { }")
            .expect_err("a package Lamella does not build is refused");
        assert!(foreign.starts_with("Program.cs(2): error NU1101: "), "{foreign}");
        let later = directives("#:package System.Device.Gpio@4.2.0\n#:sdk Other\nclass P { }")
            .expect_err("every directive is read, not the first");
        assert!(later.contains("#:sdk"), "{later}");

        let shouted = directives("#:PROPERTY Lang=x\nclass P { static void Main() { } }")
            .expect_err("case matters");
        assert!(shouted.contains("Unrecognized directive 'PROPERTY'"), "verbatim: {shouted}");
    }

    /// A misplaced directive is CS9297 and one without the mode is CS9298 -- both the compiler's,
    /// with a precise code. Refusing here first would replace them with a vaguer sentence.
    #[test]
    fn a_file_that_did_not_lex_gets_the_compilers_diagnostics_rather_than_this_one() {
        let after_a_token = "using System;\n#:package Newtonsoft.Json\nclass P { }";
        assert!(
            directives(after_a_token).is_ok(),
            "the placement error belongs to the compiler, which reports CS9297 for it"
        );
    }

    /// An assembly name goes into metadata and another assembly writes it down, so every path a
    /// user can type has to produce one -- including the shapes a path allows and a name does not.
    #[test]
    fn an_assembly_name_is_derived_from_the_file_and_is_always_an_identifier() {
        assert_eq!(assembly_name(Path::new("Program.cs")), "Program");
        assert_eq!(assembly_name(Path::new("/tmp/a b/My App.cs")), "My_App");
        assert_eq!(assembly_name(Path::new("blink.v2.cs")), "blink_v2");
        assert_eq!(assembly_name(Path::new("2048.cs")), "_2048", "a name cannot lead with a digit");
        assert_eq!(assembly_name(Path::new(".cs")), "_cs", "and can never come out empty");
    }

    /// **THE BOARD MODULE HAS TO TRAVEL WITH THE BINARY.** Serving
    /// `bsp/boards/<board>/python/board.py` off disk would work only inside a checkout, which is
    /// exactly not where the person running a program against a board they do not own yet is
    /// standing.
    #[test]
    fn every_board_carries_its_generated_python_module() {
        assert!(
            BOARD_PYTHON.len() >= catalog::BOARDS.len(),
            "{} boards but {} python modules -- a board with none cannot be simulated",
            catalog::BOARDS.len(),
            BOARD_PYTHON.len()
        );
        let (_, text) = BOARD_PYTHON
            .iter()
            .find(|(id, _)| *id == "bbc-micro-bit-v2")
            .expect("the micro:bit v2 board module");
        assert!(!text.is_empty(), "an embedded module with no text serves nothing");
    }

    /// A named board resolves through the EMBEDDED table, not the working directory -- so the
    /// resolution works from anywhere. Checked by resolving with a current directory that has no
    /// `bsp/` in it at all.
    #[test]
    fn a_board_module_resolves_without_a_checkout_underneath() {
        let source = "import board\nprint(1)\n";
        let path = Path::new("nowhere/main.py");
        let bundle = compile_python(path, source, None, Some("bbc-micro-bit-v2"))
            .expect("a board module comes from the binary, not from bsp/ on disk");
        assert!(
            bundle.modules.iter().any(|module| module.name == "board"),
            "the bundle carries the board module: {:?}",
            bundle.modules.iter().map(|module| &module.name).collect::<Vec<_>>()
        );
    }

    /// **A PROGRAM's ENTRY FILE GOES INTO ITS BUNDLE AS IT WAS READ, WHEREVER IT IS IMPORTED**: an
    /// import that resolves to the entry's own file takes the source already read, so a file replaced
    /// after that read -- while a board answers, before the build -- cannot put two revisions of it in
    /// one bundle.
    #[test]
    fn an_import_of_the_entrys_own_file_takes_the_source_already_read() {
        let folder = std::env::temp_dir().join(format!("lamella-entry-once-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("app.py");
        let read = "VERSION = 1\nimport app\n";
        std::fs::write(&path, read).unwrap();
        let as_read = python_bundle(&path, read, None, None).expect("it builds");
        std::fs::write(&path, "VERSION = 2\nimport app\n").unwrap();
        let after_a_replacement = python_bundle(&path, read, None, None).expect("it builds");
        let imported = module_as_imported("app", read, &folder.join("imported"));
        let _ = std::fs::remove_dir_all(&folder);
        assert!(as_read == after_a_replacement, "the bundle took the entry's file as it was replaced after it was read");
        assert!(module_of(&after_a_replacement, "app") == imported, "the entry's import is not the source as read");
    }

    /// **ANOTHER SPELLING OF THE ENTRY's FILE IS THE ENTRY's FILE**: an import that resolves to the
    /// entry's own file under another name -- its name in another case, on a file system that ignores
    /// case, or a symbolic link to it -- takes the source already read, as the same name does. Each
    /// spelling is checked where it can be made: the name in another case where the folder ignores
    /// case, the link where this user may make one; one that cannot be made is said to be unchecked.
    #[test]
    fn an_import_of_the_entrys_file_by_another_spelling_takes_the_source_already_read() {
        let folder = std::env::temp_dir().join(format!("lamella-entry-spelling-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let read = "VERSION = 1\nimport app\n";
        let file = folder.join("app.py");
        std::fs::write(&file, "VERSION = 2\nimport app\n").unwrap();
        let imported = module_as_imported("app", read, &folder.join("imported"));
        let by_case = folder.join("App.py");
        let folds_case = resolves_to_the_same_file(&by_case, &file);
        let linked = folder.join("entry.py");
        let linkable = make_file_link(&file, &linked);
        let spellings = [("its name in another case", folds_case, by_case), ("a symbolic link to it", linkable, linked)];
        let built: Vec<(&str, Option<Vec<u8>>)> = spellings
            .iter()
            .map(|(spelling, made, name)| (*spelling, made.then(|| python_bundle(name, read, None, None).expect("it builds"))))
            .collect();
        let _ = std::fs::remove_dir_all(&folder);
        for (spelling, bundle) in built {
            match bundle {
                Some(bundle) => assert!(module_of(&bundle, "app") == imported, "the entry by {spelling} read the file again"),
                None => eprintln!("the entry by {spelling}: not made on this machine, so not checked"),
            }
        }
    }

    /// **THE ENTRY's FILE IS WHAT ITS NAME RESOLVED TO WHEN ITS SOURCE WAS READ**: by the time the board
    /// answers, the name may resolve to a sibling instead -- a symbolic link moved to it -- and
    /// resolving it again then would give the sibling's import the entry's source. The build takes the
    /// file the read resolved, and the sibling is read as itself. The name's later resolution is made
    /// by a symbolic link where this user may make one, otherwise by the sibling's name in another
    /// case where the folder ignores case; a run that can make neither says it is unchecked.
    #[test]
    fn the_entrys_file_is_what_its_name_resolved_to_when_its_source_was_read() {
        let folder = std::env::temp_dir().join(format!("lamella-entry-resolved-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let main = folder.join("main.py");
        let read = "VERSION = 1\nimport helper\nprint(helper.VERSION)\n";
        std::fs::write(&main, read).unwrap();
        let helper = folder.join("helper.py");
        std::fs::write(&helper, "VERSION = 9\n").unwrap();
        let resolved = std::fs::canonicalize(&main).expect("the entry resolves");
        let linked = folder.join("entry.py");
        let by_case = folder.join("HELPER.py");
        let moved = if make_file_link(&helper, &linked) {
            Some(linked)
        } else {
            resolves_to_the_same_file(&by_case, &helper).then_some(by_case)
        };
        let bundle = moved.as_ref().map(|name| python_bundle(name, read, Some(&resolved), None).expect("it builds"));
        let sibling = module_as_imported("helper", "VERSION = 9\n", &folder.join("imported"));
        let _ = std::fs::remove_dir_all(&folder);
        match bundle {
            Some(bundle) => assert!(module_of(&bundle, "helper") == sibling, "the sibling's import took the entry's source"),
            None => eprintln!("no name could be made to resolve to the sibling on this machine, so not checked"),
        }
    }

    /// Whether `name` resolves to the same file as `file`.
    fn resolves_to_the_same_file(name: &Path, file: &Path) -> bool {
        std::fs::canonicalize(name).is_ok_and(|it| std::fs::canonicalize(file).is_ok_and(|that| it == that))
    }

    /// Makes `link` a symbolic link to the file `target`, answering whether this user could make one.
    fn make_file_link(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(target, link);
        made.is_ok()
    }

    /// The module `name` of the bundle `bytes`, decoded.
    fn module_of(bytes: &[u8], name: &str) -> lamella_py_bytecode::Module {
        let (bundle, _) = lamella_py_bytecode::Bundle::decode(bytes).expect("a bundle");
        bundle.modules.into_iter().find(|module| module.name == name).expect("the module")
    }

    /// The module `name` as an ordinary import of a file holding `source` compiles it: imported by
    /// another program, in a folder of its own.
    fn module_as_imported(name: &str, source: &str, folder: &Path) -> lamella_py_bytecode::Module {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join(format!("{name}.py")), source).unwrap();
        let main = folder.join("main.py");
        let importing = format!("import {name}\n");
        std::fs::write(&main, &importing).unwrap();
        module_of(&python_bundle(&main, &importing, None, None).expect("it builds"), name)
    }

    /// Naming no board must not silently serve one.
    #[test]
    fn no_board_named_means_no_board_module() {
        let source = "import board\n";
        let compiled = compile_python(Path::new("nowhere/main.py"), source, None, None);
        if let Ok(bundle) = compiled {
            assert!(
                !bundle.modules.iter().any(|module| module.name == "board"),
                "a board module appeared without --board"
            );
        }
    }
    /// The entry `name` has in a help page's Arguments or Options: its line, and the lines under it
    /// that continue it, joined.
    fn entry(page: &str, name: &str) -> String {
        let lines: Vec<&str> = page.lines().collect();
        let start = lines
            .iter()
            .position(|line| line.trim_start().strip_prefix(name).is_some_and(|rest| rest.starts_with("  ")))
            .unwrap_or_else(|| panic!("no entry for `{name}`:\n{page}"));
        let indent = |line: &str| line.len() - line.trim_start().len();
        let mut text = lines[start].trim().to_owned();
        for line in &lines[start + 1..] {
            if line.trim().is_empty() || indent(line) <= indent(lines[start]) {
                break;
            }
            text.push(' ');
            text.push_str(line.trim());
        }
        text
    }

    /// **A KIND OF FILE THE VERBS TAKE IS NAMED WHERE A READER LOOKS FOR IT**: the argument the
    /// reader's file is, and the refusal met after naming a file the verbs do not take. Both took a
    /// project and neither said so.
    #[test]
    fn run_names_the_project_it_takes() {
        let file = entry(RUN_USAGE, "<file>");
        assert!(file.contains(".csproj"), "the argument: {file}");
        let refusal = Language::of(Path::new("app.ts")).expect_err("refuses");
        assert!(refusal.contains(".csproj"), "the refusal: {refusal}");
    }

    /// **A VERB WITH NO USAGE TEXT ANSWERS `--help` BY PRINTING NOTHING AND EXITING 0**, which
    /// reads to a person as "this tool has no help" and to a script as success.
    ///
    /// Asserting the FIRST LINES rather than the presence of a string also catches the likelier
    /// drift: a usage block copied from a neighbouring verb and not renamed.
    #[test]
    fn the_usage_opens_with_the_verb_it_belongs_to() {
        assert!(
            RUN_USAGE.starts_with("Usage:\n  lamella run "),
            "`run` must open with the line a reader retypes: {}",
            RUN_USAGE.lines().nth(1).unwrap_or_default()
        );
        assert!(
            usage().starts_with("Usage:\n  lamella build "),
            "`build` must open with the line a reader retypes: {}",
            usage().lines().nth(1).unwrap_or_default()
        );
    }

    /// **THE USAGE OFFERS EVERY FORMAT THE PARSER TAKES, BY THE NAME IT TAKES IT UNDER.** Every
    /// output `--format` parses -- each image format and the ELF -- must appear as a row of the
    /// usage, so one the parser gains cannot go unoffered.
    #[test]
    fn the_build_usage_offers_every_format_the_parser_takes() {
        let usage = usage();
        for output in lamella_flash_routes::artifact::Output::all() {
            assert!(
                usage
                    .lines()
                    .any(|line| line.split_whitespace().next() == Some(output.extension())),
                "no row offers `--format {}`:\n{usage}",
                output.extension()
            );
        }
    }

    /// **A DEBUG BUILD NAMES ITS SOURCE BY THE ABSOLUTE PATH AN EDITOR SENDS**, however the path
    /// was typed: relative, through `.` and `..`, or already absolute.
    #[test]
    fn a_debug_build_names_its_source_by_the_absolute_path_an_editor_sends() {
        let here = std::env::current_dir().expect("a working directory");
        let expected = here.join("samples").join("Program.cs");
        for typed in [
            "samples/Program.cs",
            "./samples/Program.cs",
            "samples/./Program.cs",
            "elsewhere/../samples/Program.cs",
            "samples/deeper/../../samples/Program.cs",
        ] {
            assert_eq!(
                document_path(Path::new(typed)).expect("an absolute path"),
                expected.display().to_string(),
                "typed as {typed}"
            );
        }
        assert_eq!(
            document_path(&expected).expect("an absolute path"),
            expected.display().to_string(),
            "an absolute path is already the one an editor sends"
        );
    }

    /// **`.` AND `..` ARE RESOLVED FROM THE PATH ALONE**, including where the path is already
    /// absolute -- which is where POSIX's `std::path::absolute` leaves a `..` in place -- and a
    /// `..` at the root stays at the root.
    #[test]
    fn dot_segments_are_resolved_from_the_path_alone() {
        let here = std::env::current_dir().expect("a working directory");
        let dotted = here
            .join("elsewhere")
            .join("..")
            .join("samples")
            .join("deeper")
            .join("..")
            .join("Program.cs");
        assert_eq!(
            without_dot_segments(&dotted),
            here.join("samples").join("Program.cs")
        );
        let root = here.ancestors().last().expect("a root").to_path_buf();
        assert_eq!(
            without_dot_segments(&root.join("..").join("..").join("Program.cs")),
            root.join("Program.cs")
        );
    }

    /// **`--format elf` IS BUILT ON THE CLASS-LIBRARY TIER AND REFUSED BY NAME ON THE FLAT ONE**: the
    /// refusal names the flag that makes it work and offers, on a line of its own, exactly the
    /// formats the flat tier's image can be written in -- which the ELF is not one of.
    #[test]
    fn an_elf_on_the_flat_tier_names_the_flag_and_the_formats_that_work() {
        assert_eq!(elf_refusal(crate::flash::Tier::ClassLibrary), None);
        let message =
            elf_refusal(crate::flash::Tier::Flat).expect("the flat tier refuses an ELF");
        assert!(
            message.contains(&format!("Drop {},", crate::flash::FLAT_FLAG)),
            "the refusal must name the option that keeps the ELF from working:\n{message}"
        );
        let listing = format!("    {}", lamella_flash_routes::artifact::Format::listing());
        assert!(
            message.lines().any(|line| line == listing),
            "the refusal must offer the image formats as the table lists them:\n{message}"
        );
        assert!(
            !listing.contains("elf"),
            "the flat tier cannot write the ELF, so it must not be offered:\n{message}"
        );
        crate::rendered::assert_renders_cleanly(&message, crate::rendered::four_space_sample);
        for line in message.lines() {
            assert!(line.len() <= 100, "a line runs to {}:\n{message}", line.len());
        }
    }

    /// `run` runs a program on this computer or, with `--device`, on a board, and the usage has to
    /// state which languages each serves and must not describe a question another verb answers:
    /// whether a program fits a board is `lamella build <file> --board <board>`'s.
    #[test]
    fn the_run_usage_states_each_modes_language_and_does_not_claim_to_answer_fit() {
        assert!(
            !RUN_USAGE.contains("would FIT"),
            "`run` does not answer fit -- `build --board` does:\n{RUN_USAGE}"
        );
        for (flag, languages) in [("--device <device>", ["C#", "Python"])] {
            let entry = entry(RUN_USAGE, flag);
            for language in languages {
                assert!(entry.contains(language), "`{flag}` serves {language} and the usage does not say so:\n{entry}");
            }
        }
    }
}

