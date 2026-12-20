//! `eval`, behind the `eval` cargo feature.
//!
//! A call of `eval` through any other reference than the plain name -- `(0, eval)(s)`, `eval?.(s)`,
//! a copy under another name -- is an INDIRECT eval: its code runs as global code. A call through
//! the plain name is a DIRECT eval when its value is this function, and its code runs in its
//! caller's environments, strict when the caller is: the call site recognises it, since a function
//! cannot reach its caller's environments (ECMA-262 17th ed, 13.3.6.1 step 6; 19.2.1.1).

use crate::builtins::arg;
use crate::interpreter::{Completion, Interpreter, Scope};
use crate::parser::{EvalCaller, Parsed};
use crate::value::JsValue;
use alloc::rc::Rc;

/// `eval` reached as a value: the program runs in the GLOBAL scope.
pub(crate) fn indirect_eval(
    interpreter: &mut Interpreter,
    _this: JsValue,
    arguments: &[JsValue],
) -> Completion {
    let source = arg(arguments, 0);
    let JsValue::String(text) = &source else {
        return Completion::Normal(source);
    };
    if let Err(abrupt) = room_to_compile(interpreter, text.len()) {
        return abrupt;
    }
    let guard = interpreter.stack_guard();
    let bytes = match compile(interpreter, crate::parser::parse_script_string(text, guard)) {
        Ok(bytes) => bytes,
        Err(abrupt) => return abrupt,
    };
    interpreter.run_indirect_eval(Rc::from(bytes))
}

/// A direct `eval` of `source`, called in `scope` by code `caller` describes: the code runs in the
/// caller's environments (ECMA-262 17th ed, 19.2.1.1 with `direct` true).
///
/// The source text is the String's code points, a lone surrogate among them (11.1.6 step 1), as an
/// indirect eval's is.
pub(crate) fn direct_eval(
    interpreter: &mut Interpreter,
    source: JsValue,
    scope: &Scope,
    caller: EvalCaller,
) -> Completion {
    let JsValue::String(text) = &source else {
        return Completion::Normal(source);
    };
    if let Err(abrupt) = room_to_compile(interpreter, text.len()) {
        return abrupt;
    }
    let guard = interpreter.stack_guard();
    let bytes = match compile(interpreter, crate::parser::parse_eval_string(text, caller, guard)) {
        Ok(bytes) => bytes,
        Err(abrupt) => return abrupt,
    };
    interpreter.run_direct_eval(Rc::from(bytes), scope)
}

/// Asks the heap for the room compiling `units` UTF-16 units of source needs, before anything of
/// the compilation is made.
///
/// The parser and the encoder allocate without asking a host's heap probe, so on a board a parse
/// that met the heap's end would be an allocation the heap refuses, which ends the firmware. Asked
/// first, as any request a program makes is asked for, a heap without the room is the program's
/// `RangeError: out of memory`, which it can catch. Without a probe every parse may be tried.
pub(crate) fn room_to_compile(interpreter: &mut Interpreter, units: usize) -> Result<(), Completion> {
    interpreter.make_room(units.saturating_mul(COMPILE_ROOM_PER_UNIT).saturating_add(COMPILE_ROOM_BASE))
}

/// The heap a compilation may carve for each unit of its source, and over any source: what the
/// parser, the early errors, the generator rewrite (which lowers a copy of a generator's body) and
/// the encoder take, counted as a board's heap gives it -- every block new, of a size class the
/// program has not used, and a vector's earlier blocks left behind as it grows -- so the room asked
/// is more than the compilation holds at any one time.
const COMPILE_ROOM_PER_UNIT: usize = 384;
const COMPILE_ROOM_BASE: usize = 4096;

/// A parsed program's artifact, or the SyntaxError its first error is, or the RangeError of a
/// parse the stack stopped.
fn compile(interpreter: &mut Interpreter, parsed: Parsed) -> Result<crate::Vec<u8>, Completion> {
    if let Some(error) = parsed.diagnostics.iter().find(|diagnostic| diagnostic.is_error()) {
        let message = error.message.clone();
        return Err(interpreter.throw("SyntaxError", &message));
    }
    if parsed.out_of_stack {
        return Err(interpreter.stack_exhausted());
    }
    let bytes = crate::bytecode::encode(&parsed.program, &crate::bytecode::Options::minimal());
    drop(parsed);
    Ok(bytes)
}
