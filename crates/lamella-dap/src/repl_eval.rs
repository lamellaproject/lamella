//! The Debug Console REPL: a DAP `evaluate` handler backed by the Lamella Link REPL engine.
//! Each submission is compiled and run so declarations persist and an expression prints its value.

use lamella_cil_runtime::{Value, Vm, run};
use lamella_load::{load, resident_bytes};
use lamella_metadata::Assembly;
use lamella_wire::TransportError;
use lamella_wire_host::RunResult;
use lamella_wire_host::engine::{LcscCompiler, Outcome, Repl, ReplLink};
use serde_json::{Value as Json, json};

/// The REPL for a debug session: built lazily on the first `evaluate`, then reused so the
/// transcript persists across submissions.
pub enum ReplCell {
    /// A live session: the engine and its persistent transcript.
    Ready(Repl),
    /// The compiler could not be built (no reference assemblies found); the reason, reported once.
    Unavailable(String),
}

impl ReplCell {
    /// Build the engine over the compiler + the in-process interpreter runner.
    fn init() -> ReplCell {
        match LcscCompiler::discover() {
            Ok(compiler) => ReplCell::Ready(Repl::new(Box::new(compiler), Box::new(InProcLink))),
            Err(reason) => ReplCell::Unavailable(reason),
        }
    }
}

/// Evaluates one Debug Console submission, returning the DAP `evaluate` response body
/// (`{ result, variablesReference }`). The session is created on first use and kept in `slot`.
/// Always succeeds at the DAP level: a compile error, a trap, or an unavailable REPL is reported
/// as the `result` text so it shows in the console rather than as a failed request.
pub fn evaluate(slot: &mut Option<ReplCell>, expression: &str) -> Json {
    let cell = slot.get_or_insert_with(ReplCell::init);
    let result = match cell {
        ReplCell::Unavailable(reason) => format!("The Debug Console cannot evaluate C# here: {reason}"),
        ReplCell::Ready(repl) => match repl.eval(expression) {
            Ok(Outcome::Empty) => String::new(),
            Ok(Outcome::Ran { output, .. }) => output.trim_end_matches('\n').to_owned(),
            Ok(Outcome::CompileError(text)) => text,
            Err(error) => error.to_string(),
        },
    };
    json!({ "result": result, "variablesReference": 0 })
}

/// The engine's RUN seam: run a compiled program on this process's interpreter and capture its
/// output + exit code. `seq` is unused (there is no wire to correlate).
struct InProcLink;

impl ReplLink for InProcLink {
    fn run(&mut self, _seq: u16, program: &[u8]) -> Result<RunResult, TransportError> {
        Ok(run_in_proc(program))
    }
}

/// Load and run a compiled program on a fresh VM, returning its exit code + console output. A
/// read/load failure is reported as exit -1 with the reason as output; an exception the program did
/// not catch is exit 134, and a trap of the interpreter's own is exit 1. A run that ends either way
/// reports why after its output, on a line of its own, as the runner reports a run that traps.
fn run_in_proc(program_bytes: &[u8]) -> RunResult {
    let program_bytes = resident_bytes(program_bytes);
    let Ok(assembly) = Assembly::read(program_bytes) else {
        return RunResult { exit: -1, stdout: "could not read the compiled program".to_owned() };
    };
    let program = match load(&assembly) {
        Ok(program) => program,
        Err(error) => return RunResult { exit: -1, stdout: format!("load failed: {error}") },
    };
    let mut vm = Vm::new();
    let args = lamella_cil_runtime::entry_args(&program.module, &mut vm, program.entry);
    let outcome = run(&program.module, &mut vm, program.entry, args);
    let mut stdout = vm.output_string();
    let exit = match outcome {
        Ok(Some(Value::Int32(code))) => code,
        Ok(_) => 0,
        Err(trap) => {
            push_line(&mut stdout, &format!("TRAP: {trap}"));
            trap.exit_code()
        }
    };
    RunResult { exit, stdout }
}

/// Appends `line` to `output` as a line of its own: after a newline when the output so far stops
/// mid-line, and ending in one.
fn push_line(output: &mut String, line: &str) {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str(line);
    output.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_repl_reports_the_reason_as_the_result() {
        let mut slot = Some(ReplCell::Unavailable("no references".to_owned()));
        let body = evaluate(&mut slot, "1 + 1");
        assert_eq!(body["result"], json!("The Debug Console cannot evaluate C# here: no references"));
        assert_eq!(body["variablesReference"], json!(0));
    }
}

