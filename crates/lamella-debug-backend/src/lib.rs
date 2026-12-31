#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

//! The debug backend seam: the interface a debug target implements so a Debug Adapter
//! Protocol adapter can drive it.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

/// A debug target the adapter drives. Object-safe so the adapter can hold a
/// `Box<dyn DebugBackend>` chosen at launch (interpreter, or device over CMSIS-DAP).
pub trait DebugBackend {
    /// Begins (or restarts) execution, leaving the target stopped at its first
    /// location, ready for breakpoints and `configurationDone`. Interpreter: create the
    /// `Session` at the entry point. Device: reset-and-halt at the entry (a fresh `launch`), or
    /// attach to a running target and halt it (`attach`).
    ///
    /// `Err(reason)` says the target could not be started, in words the adapter shows the user. A
    /// target that refused, one that never answered and one that could not be reached need
    /// different remedies, and only the backend knows which it was.
    fn launch(&mut self) -> Result<(), String>;

    /// Takes control of a target that is already running its program, instead of starting it: the
    /// program is not restarted, and the target is left halted where it was, ready for breakpoints and
    /// `configurationDone`, as [`DebugBackend::launch`] leaves a target it started.
    ///
    /// `Err(reason)` says the target could not be attached to, in words the adapter shows the user.
    /// The default refuses, because a target this backend cannot attach to is started with `launch`.
    fn attach(&mut self) -> Result<(), String> {
        Err(String::from("this target cannot be attached to; start it with launch"))
    }

    /// Resumes until a breakpoint, completion, or fault. Interpreter: run the
    /// `Session`. Device: clear the halt and run until a BPU match / the program ends.
    fn resume(&mut self) -> Stop;

    /// Executes one instruction, descending into a call. Interpreter: one CIL
    /// instruction. Device: one native instruction step (the adapter composes
    /// `step-over` / `step-out` from this plus [`DebugBackend::depth`]).
    fn step(&mut self) -> Stop;

    /// Polls a target a previous `resume`/`step` left [`Stop::Running`]: returns
    /// `Running` while it is still going, or the eventual stop (so the adapter can then
    /// emit the stopped event). The default suits a synchronous backend -- the
    /// interpreter finishes inside `resume`/`step` and never returns `Running` -- so it
    /// is never polled; a free-running device overrides this to read its halt state.
    fn poll(&mut self) -> Stop {
        Stop::Done
    }

    /// Halts a free-running target for a `pause` request, so the next reported stop
    /// reflects where it actually is. The default suits a synchronous backend (already
    /// stopped between requests); a free-running device overrides this to halt the core.
    /// Returns `false` if the halt failed.
    fn pause(&mut self) -> bool {
        true
    }

    /// Hands the target back as the session ends -- on a `disconnect` request, or when the client
    /// goes away without sending one -- so the program goes on as it would with no debugger attached.
    ///
    /// The default suits a synchronous backend, whose program lives inside the adapter's process and
    /// ends with it. A backend whose target outlives the adapter overrides this, because whatever the
    /// session leaves behind stays behind: a core left halted stays halted, and a breakpoint left
    /// armed stops the program again later with nothing attached to resume it.
    ///
    /// `Err(reason)` says the target could not be handed back and may still be stopped, so the
    /// adapter can tell the user instead of ending the session as though it had been.
    fn release(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// Whether the program this backend debugs runs inside this process, on this computer, as a
    /// program on the in-process interpreter does.
    ///
    /// An adapter answers a Debug Console line that names no frame with an evaluation session of its
    /// own, and that session runs here. So it answers there only for a target where this is `true`:
    /// for any other, an answer computed on this computer would be shown as the target's. The default
    /// is `false`, which is right for every target reached over a wire or a probe.
    fn runs_in_this_process(&self) -> bool {
        false
    }

    /// Whether [`DebugBackend::terminate`] can succeed on this backend, so a client offers to end the
    /// program only where it can be ended. The default is `false`, matching `terminate`'s own default
    /// of refusing.
    fn can_terminate(&self) -> bool {
        false
    }

    /// Ends the program being debugged, for a user who stops the session rather than leaving the
    /// program to run on. The session's hold on the target ends with the program, so the adapter
    /// does not [`DebugBackend::release`] a target it terminated.
    ///
    /// `Err(reason)` says the program could not be ended and may still be running or stopped, in
    /// words the adapter shows the user. The default refuses; a backend that overrides this says
    /// `true` from [`DebugBackend::can_terminate`].
    fn terminate(&mut self) -> Result<(), String> {
        Err(String::from("this target cannot end the program it is debugging"))
    }

    /// Whether [`DebugBackend::restart`] can succeed on this backend. The default is `false`, and a
    /// client that is told so restarts a session by ending it and starting a new one.
    fn can_restart(&self) -> bool {
        false
    }

    /// Starts the program again from the beginning, within the same session. The target is left as
    /// [`DebugBackend::launch`] leaves it, stopped at its first location, with the breakpoints and
    /// exception filters last set still armed and nothing carried over from the run it replaces.
    ///
    /// `Err(reason)` says the program could not be restarted, in words the adapter shows the user.
    /// The default refuses; a backend that overrides this says `true` from
    /// [`DebugBackend::can_restart`].
    fn restart(&mut self) -> Result<(), String> {
        Err(String::from("this target cannot restart the program it is debugging"))
    }

    /// The program's exit code once it has run to completion ([`Stop::Done`]): the entry method's
    /// `int` return, or 0 for a `void`/non-`int` entry. The adapter reports it in the `exited` event.
    /// The default (0) suits a backend that does not track an exit code (e.g. a device that only halts).
    fn exit_code(&self) -> i32 {
        0
    }

    /// The code the target gave for a program that ended in a [`Stop::Fault`] -- an abort or a trap
    /// the target itself reported, such as a board's 134 for an exception nothing caught -- or `None`
    /// when it gave none. The adapter reports it in the `exited` event, and -1 when there is none.
    fn fault_exit_code(&self) -> Option<i32> {
        None
    }

    /// Runs a callee the current step descended into to its return, instead of the adapter
    /// single-stepping through it -- so `next`/`stepOut` skip a call at full speed rather than
    /// instruction by instruction (which is slow on a device, and hangs on a long loop). The
    /// adapter calls this only when execution is in a frame deeper than the step started in.
    /// Returns `Step` at the return (keep stepping), or `Breakpoint`/`Done`/`Fault` if one
    /// intervened inside the call. The default single-steps -- right for the in-memory
    /// interpreter, where stepping through a call is already cheap.
    fn run_to_return(&mut self) -> Stop {
        Stop::Step
    }

    /// Steps out of the current frame in one shot, when the backend can do better than the
    /// adapter's single-step-until-shallower loop -- which never terminates at the top frame on
    /// a target without a full unwinder. Returns `Some(stop)` if handled, or `None` to let the
    /// adapter single-step. The default (`None`) suits the interpreter, which tracks call depth
    /// exactly.
    fn step_out(&mut self) -> Option<Stop> {
        None
    }

    /// The current call depth, so the adapter can express depth-relative stepping
    /// (`next` stays at or above the start depth, `stepOut` runs until below it).
    ///
    /// A backend that cannot unwind reports a constant here and says so through
    /// [`DebugBackend::tracks_depth`], which is what makes `next` / `stepOut` degrade to a single
    /// step instead of running the whole [`DebugBackend::step_budget`] against a condition that can
    /// never be met.
    fn depth(&self) -> usize;

    /// Whether [`DebugBackend::depth`] actually VARIES with the call stack.
    ///
    /// `false` for a backend with no unwinder, which can only ever report a constant. The adapter
    /// then degrades `next` and `stepOut` to a single step -- the right behaviour for an
    /// instruction-level session, and the one both this trait and those backends already
    /// documented.
    ///
    ///
    /// The default is `true`: a backend that tracks depth exactly, like the interpreter.
    fn tracks_depth(&self) -> bool {
        true
    }

    /// Replaces the breakpoints, each an opaque code address (see the module docs).
    /// Interpreter: `(method, instruction)` pairs. Device: native code addresses, set
    /// as hardware BPU comparators.
    ///
    /// `Ok` is a promise: every address the adapter believes is armed is armed. `Err(reason)`
    /// withdraws that promise, and the adapter reports the breakpoints unverified with `reason`
    /// shown on them -- because the alternative is an editor showing armed breakpoints at which
    /// the target will never stop, which reads to the user as their code not being reached.
    ///
    /// Truncation at [`DebugBackend::max_breakpoints`] is `Ok`, deliberately: that limit is the
    /// seam that already tells the adapter which breakpoints do not fit, so they were reported
    /// unverified before this call and are not a broken promise. `Err` is for what the adapter
    /// could not predict -- a bus or transport failure, a unit that refused the write, an address
    /// outside the target's address space.
    ///
    /// The reason is a whole-set fact. A backend that armed part of the set still returns `Err`,
    /// and the adapter cannot say which ones failed, so it greys them all. That is coarse in the
    /// safe direction: a greyed breakpoint that would have worked costs a question, and a green
    /// one that never fires costs a debugging session.
    ///
    /// A backend with no target under control yet returns `Ok` and arms the set when it gets one
    /// -- the adapter sends breakpoints before `configurationDone`, so a not-yet-launched target
    /// is the ordinary sequence rather than a failure. Calling it one would grey every breakpoint
    /// in the editor before a session had a chance to start, and [`DebugBackend::launch`] reports
    /// the arm that follows.
    fn set_breakpoints(&mut self, addresses: &[u64]) -> Result<(), String>;

    /// The most breakpoints the target can arm at once, or `None` for no limit. The
    /// device has a fixed number of hardware comparators (the Cortex-M0 BPU has four);
    /// the interpreter is unbounded. The adapter uses this to report breakpoints past the
    /// limit as unverified -- so the editor greys them -- instead of silently dropping
    /// them, and to warn when a run leaves some inactive.
    fn max_breakpoints(&self) -> Option<usize> {
        None
    }

    /// The exception filters this target can stop on, which a client offers its user. Empty, the
    /// default, means the target cannot stop on an exception: no filter is offered, and an exception
    /// nothing catches ends the run as a [`Stop::Fault`].
    fn exception_filters(&self) -> &[ExceptionFilter] {
        &[]
    }

    /// Replaces the exception filters armed on the target: from now on it stops with
    /// [`Stop::Exception`] wherever one of `filters` matches. `filters` holds only filters that
    /// [`DebugBackend::exception_filters`] offered, each at most once, and an empty list disarms
    /// every filter.
    ///
    /// `Err(reason)` says the filters could not be armed, in words the adapter shows the user. The
    /// default arms nothing and accepts only the empty list, which is all a target that offers no
    /// filter is ever sent.
    fn set_exception_filters(&mut self, filters: &[ExceptionFilter]) -> Result<(), String> {
        if filters.is_empty() {
            Ok(())
        } else {
            Err(String::from("this target cannot stop on an exception"))
        }
    }

    /// The call stack, innermost frame first (DAP's order). Each frame carries its
    /// opaque address, a display name, and a 1-based line (the CIL index until the
    /// compiler's sequence points map it to source).
    fn stack(&self) -> Vec<Frame>;

    /// Resolves a source breakpoint -- `line` in `document` -- to an opaque code address
    /// (the same space as `stack` / `set_breakpoints`), or `None` if the backend has no
    /// source mapping or the line carries no code. Interpreter: via the Portable PDB;
    /// device: via the AOT debug-info. The adapter calls this for source `setBreakpoints`.
    fn resolve_source_breakpoint(&self, document: &str, line: u32) -> Option<u64> {
        let _ = (document, line);
        None
    }

    /// Whether [`DebugBackend::resolve_function_breakpoint`] can find methods by name on this
    /// backend, so a client offers function breakpoints only where they can bind. The default is
    /// `false`.
    fn can_break_on_functions(&self) -> bool {
        false
    }

    /// Resolves a function breakpoint to the opaque address of the first instruction of each method
    /// `name` names (the same space as `stack` / `set_breakpoints`), or to nothing when no method has
    /// that name. `name` is as the user typed it: a method's name, optionally qualified by its type
    /// and namespace (`Main`, `Program.Main`, `Demo.Program.Main`).
    ///
    /// Several addresses are one breakpoint bound in several places -- the overloads of a method,
    /// for one -- and the adapter arms them all. The default resolves nothing.
    fn resolve_function_breakpoint(&self, name: &str) -> Vec<u64> {
        let _ = name;
        Vec::new()
    }

    /// The source location a code `address` (from `stack`) maps to, or `None` without a
    /// source mapping -- the inverse of [`DebugBackend::resolve_source_breakpoint`]. The
    /// adapter puts it on a `stackTrace` frame so the editor shows source, not the CIL
    /// index.
    fn source_location(&self, address: u64) -> Option<SourceLocation> {
        let _ = address;
        None
    }

    /// The source location of frame `index` of [`DebugBackend::stack`], counted as it lists them,
    /// where `address` is that frame's address. The adapter puts it on the frame of a `stackTrace`.
    ///
    /// The default is [`DebugBackend::source_location`] of the address, which is right for a backend
    /// whose frames' addresses are the statements they are at. **A FRAME THAT STANDS AT A CALL IS NOT
    /// AT ITS ADDRESS** on a backend whose frame address is the return address: that address is the
    /// instruction after the call, which for a call that ends a statement is the next statement's
    /// first instruction, so its location is a line the frame has not reached. Such a backend
    /// overrides this to locate the call itself.
    fn frame_source_location(&self, index: usize, address: u64) -> Option<SourceLocation> {
        let _ = index;
        self.source_location(address)
    }

    /// Whether the backend has source-level debug info loaded (the interpreter's Portable
    /// PDB, or a device's AOT debug-info). When true, the adapter steps at *source*
    /// granularity -- `next` / `stepIn` / `stepOut` advance to the next sequence point (a
    /// source statement) rather than one instruction at a time. The default keeps the
    /// instruction-level stepping a backend without source info offers.
    fn has_source(&self) -> bool {
        false
    }

    /// Whether execution is parked at a source-statement boundary right now -- a
    /// (non-hidden) sequence point in the innermost frame. The adapter single-steps until
    /// this holds (at the call depth the step implies) so a source-level step lands on a
    /// statement, never mid-statement. Consulted only when [`DebugBackend::has_source`].
    fn at_source_boundary(&self) -> bool {
        false
    }

    /// How many single-steps the adapter may spend on one step command before giving up and
    /// stopping where the target is.
    ///
    /// A source-level step single-steps until [`DebugBackend::at_source_boundary`] holds, and a
    /// depth step until the frame it is waiting on returns. Neither condition is guaranteed to
    /// arrive: [`DebugBackend::has_source`] is a property of the whole image, while
    /// `at_source_boundary` is a property of one pc, so stepping into a region the line table
    /// does not cover -- a runtime helper, a startup trampoline, code past the end of the
    /// program -- satisfies the first and never the second.
    ///
    /// The default suits a backend where a step is a round trip to a device, which is the case
    /// for every remote backend and the case where an unbounded loop is most expensive: it is a
    /// ceiling on an unproductive wait, not a limit on any real source line. A backend whose
    /// steps are local calls should raise it, since for those the same ceiling would cut a legal
    /// step through a long uncovered method short.
    fn step_budget(&self) -> usize {
        4_096
    }

    /// The variables in one scope of frame `frame`, counted as [`DebugBackend::stack`] lists the
    /// frames, so 0 is the innermost. Interpreter: the frame's arguments / locals /
    /// evaluation-stack slots. Device: locals/arguments recovered from the AOT debug-info
    /// (register or stack-slot homes), read via memory/regs.
    fn variables(&self, frame: usize, scope: Scope) -> Vec<Variable>;

    /// [`DebugBackend::variables`], each row paired with the reference that lists its members --
    /// an object's fields, an array's elements -- for a client that expands it.
    ///
    /// The default pairs every row with [`ChildReference::NONE`], so a backend with nothing to
    /// expand needs no code for this, and a client shows its rows as leaves.
    fn variables_with_children(&self, frame: usize, scope: Scope) -> Vec<(Variable, ChildReference)> {
        self.variables(frame, scope)
            .into_iter()
            .map(|variable| (variable, ChildReference::NONE))
            .collect()
    }

    /// The members of the value `reference` names, each with the reference that lists ITS members.
    ///
    /// `reference` is one this backend returned -- from [`DebugBackend::variables_with_children`] or
    /// from this -- since the target last stopped; a reference from before that names nothing, as a
    /// DAP `variablesReference` does. The default has no members to list.
    fn children(&self, reference: ChildReference) -> Vec<(Variable, ChildReference)> {
        let _ = reference;
        Vec::new()
    }

    /// Writes a new value into the variable named `name` in one scope of frame `frame`, counted
    /// as [`DebugBackend::stack`] lists the frames, for DAP's `setVariable`. `value` is the new
    /// value as the user typed it; the backend
    /// parses it as the slot's existing kind (the inverse of how [`DebugBackend::variables`]
    /// rendered it). Returns the re-rendered value string on success (so the adapter can echo
    /// it back, matching the `variables` rendering), or `None` if the variable is unknown, the
    /// scope is not editable, the kind is unsupported, or the string does not parse.
    ///
    /// The default supports no edits -- right for a read-only target (a device without a write
    /// path, or the mock backends) -- so only a backend that can edit a live frame (the
    /// interpreter, over its `Session`) overrides it.
    fn set_variable(&mut self, frame: usize, scope: Scope, name: &str, value: &str) -> Option<String> {
        let _ = (frame, scope, name, value);
        None
    }

    /// Whether [`DebugBackend::set_variable`] can succeed on this backend at all, so a client offers
    /// an edit only where one can be made.
    ///
    /// The default is `false`, matching `set_variable`'s own default of refusing every edit. A
    /// backend that overrides `set_variable` says `true` here, or its edit is never offered.
    fn can_set_variables(&self) -> bool {
        false
    }

    /// Reads `len` bytes of target memory at `address`. Device: an ADIv5 MEM-AP read.
    ///
    /// **RETURNS EXACTLY `len` BYTES, OR FEWER BECAUSE THE READ FAILED. A SHORT ANSWER IS THE
    /// FAILURE SIGNAL AND THERE IS NO OTHER ONE.** An implementor that cannot serve the whole
    /// request returns what it has -- commonly nothing -- and never pads, invents or partially
    /// fills to the asked width: a caller sizing a value by the width it asked for cannot detect a
    /// short read any other way. **Check the length before reading the bytes.**
    ///
    /// **A backend that does not serve flat memory at all answers empty to every request**, which
    /// is the interpreter's case below and is a property of the backend rather than of any one
    /// read. [`DebugBackend::variables`] is where its inspection goes instead.
    ///
    fn read_memory(&self, address: u64, len: usize) -> Vec<u8>;

    /// The target's registers. Device: the Cortex-M core registers. Interpreter: a
    /// synthetic view (the instruction pointer; an empty set is also valid).
    fn read_registers(&self) -> Vec<Register>;

    /// Disassembles `count` locations starting `offset` locations from `address` (the
    /// offset may be negative, for context before it), each with its own opaque address
    /// so a client can place instruction breakpoints. The backend owns what "one
    /// location away" means (interpreter: the next CIL index; device: the next native
    /// instruction). Interpreter: CIL; device: native instructions (or empty).
    fn disassemble(&self, address: u64, offset: i64, count: usize) -> Vec<Disassembled>;

    /// Program output produced since the previous call (so the adapter can forward it
    /// incrementally as `output` events). Interpreter: new console output. Device: new
    /// bytes from the target's UART / semihosting channel.
    fn take_output(&mut self) -> Option<String>;

    /// Debug-channel output (the target's debug / trace channel) produced since the previous
    /// call, kept separate from `take_output`'s program-console stream so a client can show them
    /// apart. The default is `None`, for a target with no distinct debug channel.
    fn take_debug_output(&mut self) -> Option<String> {
        None
    }

    /// What a run of the program without a debugger writes to its error stream while the program runs on, produced
    /// since the previous call: the report of an exception that ended one thread and not the program. The default is
    /// `None`, for a target on which such an exception ends the program, which its [`Stop`] reports.
    fn take_error_output(&mut self) -> Option<String> {
        None
    }

    /// The program's threads that have not finished, the main thread first while it runs, each with
    /// the id a client names it by and the name it shows.
    ///
    /// The default is the one thread a backend that does not schedule threads debugs: id 1, named as
    /// .NET's debugger names a main thread.
    fn threads(&self) -> Vec<ThreadInfo> {
        alloc::vec![ThreadInfo { id: MAIN_THREAD, name: String::from("Main Thread") }]
    }

    /// The thread the calls that read or move one thread act on: [`DebugBackend::stack`],
    /// [`DebugBackend::variables`] and the other variable reads, [`DebugBackend::set_variable`],
    /// [`DebugBackend::depth`], [`DebugBackend::at_source_boundary`] and [`DebugBackend::step`].
    ///
    /// At every stop it is the thread the stop happened on -- the one that reached a breakpoint, the
    /// one a step moved -- which is the thread the adapter's `stopped` event names. The default is
    /// the one thread, 1.
    fn selected_thread(&self) -> u32 {
        MAIN_THREAD
    }

    /// Selects thread `id` for the calls [`DebugBackend::selected_thread`] lists, or answers `false`
    /// when the program has no such thread, leaving the selection as it was. The default knows only
    /// thread 1.
    fn select_thread(&mut self, id: u32) -> bool {
        id == MAIN_THREAD
    }
}

/// The id of the main thread, the thread every program starts on and the only one a backend that does
/// not schedule threads has.
pub const MAIN_THREAD: u32 = 1;

/// One thread of the program, as a client's list of threads shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadInfo {
    /// The id a client names the thread by, in a `stackTrace` or a `continue`.
    pub id: u32,
    /// The name the client shows for it.
    pub name: String,
}

/// Why execution stopped after a `resume` or `step`.
pub enum Stop {
    /// Paused at a breakpoint.
    Breakpoint,
    /// Paused after completing a step.
    Step,
    /// The program ran to completion.
    Done,
    /// The target is now running and has not stopped yet: a resume-now backend (a
    /// free-running device) returns this rather than blocking. The adapter emits no
    /// stopped event and polls ([`DebugBackend::poll`]) for the eventual stop; a
    /// synchronous backend (the interpreter, which finishes inside `resume`) never
    /// returns it.
    Running,
    /// A fault ended the run, with a human-readable description.
    Fault(String),
    /// Stopped on an exception that an armed filter ([`DebugBackend::set_exception_filters`])
    /// matched, where it was thrown, with the program's frames still there to inspect. The run goes
    /// on from here when it is resumed.
    Exception(ExceptionInfo),
}

/// Where a target stops on an exception, as a client offers the choice to its user.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExceptionFilter {
    /// Wherever an exception is thrown, whether or not something catches it.
    All,
    /// Where an exception is thrown that nothing will catch: the throw that would otherwise end the
    /// run.
    Uncaught,
}

/// The exception a target stopped on ([`Stop::Exception`]).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ExceptionInfo {
    /// The exception's type as the target names it: a managed exception's full type name
    /// (`System.InvalidOperationException`), or the processor's name for a fault it took.
    pub type_name: String,
    /// The exception's message, empty when it has none.
    pub message: String,
    /// The filter this stop answers. [`ExceptionFilter::Uncaught`] says nothing will catch the
    /// exception, so the run ends if it goes on; [`ExceptionFilter::All`] says only that it was
    /// thrown.
    pub filter: ExceptionFilter,
}

/// One call-stack frame: an opaque code address, a display name, and a 1-based line.
pub struct Frame {
    /// The frame's current code location (opaque; see the module docs).
    pub address: u64,
    /// A display name for the frame (a method name once metadata names are wired).
    pub name: String,
    /// The 1-based line shown in the editor (the CIL index until source mapping).
    pub line: u32,
}

/// A source position a backend maps a code address to: the file and a 1-based
/// line/column range. The adapter places it on a `stackTrace` frame; a backend with no
/// source info returns `None` instead.
pub struct SourceLocation {
    /// The source file path.
    pub file: String,
    /// 1-based start line.
    pub line: u32,
    /// 1-based start column.
    pub column: u32,
    /// 1-based end line.
    pub end_line: u32,
    /// 1-based end column.
    pub end_column: u32,
}

/// A variable scope of a frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    /// The method's arguments.
    Arguments,
    /// The method's local variables.
    Locals,
    /// The method's evaluation stack (interpreter-specific; empty on a native target).
    Stack,
}

/// One inspected variable: a name, a rendered value, and a type name.
pub struct Variable {
    /// The variable's name (e.g. `arg0`, `local2`).
    pub name: String,
    /// The value rendered for display.
    pub value: String,
    /// The type name shown beside the value.
    pub kind: String,
}

/// Where a value's members are listed: [`ChildReference::NONE`] for a leaf, and otherwise a handle
/// the backend that issued it resolves in [`DebugBackend::children`].
///
/// It travels BESIDE a [`Variable`] rather than inside it, so that a backend with nothing to expand
/// builds its rows exactly as before. It means something only to the backend that issued it, and
/// only until the target next stops -- as DAP's own `variablesReference` does -- so an adapter hands
/// it back unchanged and never reads anything into its value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ChildReference(pub u32);

impl ChildReference {
    /// A value with no members: a number, a null, anything a client shows without an expander.
    pub const NONE: ChildReference = ChildReference(0);
}

/// One target register and its value.
pub struct Register {
    /// The register name (e.g. `r0`, `pc`).
    pub name: String,
    /// Its current value.
    pub value: u64,
}

/// One disassembled location: its opaque address and rendered text.
pub struct Disassembled {
    /// The location's opaque address.
    pub address: u64,
    /// The rendered instruction text.
    pub text: String,
}
