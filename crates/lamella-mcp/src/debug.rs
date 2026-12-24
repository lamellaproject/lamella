//! The Lamella Link SOURCE-LEVEL debug session tools. Each MCP `debug_*` tool drives a `lamella_dap::Debugger`
//! (wrapping a `WireHostBackend`) as a DAP CLIENT -- it synthesizes DAP requests and parses the responses/
//! events -- so all the adapter's source-stepping, breakpoint binding, and stop-reason logic is REUSED, not
//! reimplemented (the same code the VS Code wire debugger runs). A launched program is compiled with a PDB
//! against the corlib and the libraries the call names, baked by the bake every device tool uses -- with the
//! corlib and those libraries, for the board that answered -- and paired with a source map (method_id ->
//! source line) built from the module the image is written from, so the ids the wire reports are the image's.

use lamella_dap::protocol::{Message, Request};
use lamella_dap::Debugger;
use lamella_metadata::Assembly;
use lamella_wire_host::boards::ReferenceSet;
use lamella_wire_host::debug_backend::WireHostBackend;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::text_result;

/// The compile source path -> the PDB document name -> the breakpoint source basename.
const DOCUMENT: &str = "input.cs";

/// What a launch sends: the image, its source map, and what to say about what it carries.
struct Built {
    image: Vec<u8>,
    srcmap: Vec<u8>,
    carried: String,
}

/// Compile a submission WITH a Portable PDB against the corlib and the libraries `references` names,
/// bake it for `board` with the bake every device tool uses, and build the matching source map
/// (method_id -> lines).
///
/// **THE MAP IS BUILT FROM THE MODULE THE IMAGE IS WRITTEN FROM**, after the trim: the program is that
/// module's last assembly, behind the corlib and the libraries it uses, and a method's id there is its
/// id in the image, so a frame the board reports names the line it is on.
fn compile_bake_srcmap(
    check: &lamella_wire_host::engine::LcscCompiler,
    board: Option<&str>,
    references: &[String],
    code: &str,
) -> Result<Built, String> {
    let set = ReferenceSet::for_board(check.clone(), board).naming(references)?;
    let refs: Vec<Assembly> = set.compiler().references().iter().filter_map(|bytes| Assembly::read(bytes).ok()).collect();
    let compiled = lamella_assemble::compile_source(code, DOCUMENT, "app", "app", &refs, true);
    let pe = compiled.image.ok_or_else(|| {
        let mut t = String::from("compile failed:");
        for d in compiled.diagnostics.iter().filter(|d| d.is_error()) {
            t.push_str(&format!("\n{}", d.render(DOCUMENT, code)));
        }
        if let Some(e) = &compiled.emit_error {
            t.push_str(&format!("\nemit error: {e:?}"));
        }
        t.push_str(&crate::missing_references(&set, code));
        t
    })?;
    let pdb = compiled.pdb.ok_or_else(|| "compiler emitted no PDB (needed for source-level debug)".to_owned())?;
    let mut srcmap: Result<Vec<u8>, String> = Err("the bake built no module".to_owned());
    let baked = lamella_wire_host::bake::bake_for_inspecting(&set, pe.clone(), crate::NOT_IN_THE_CLASS_LIBRARY, |module, app| {
        srcmap = lamella_wire_host::bake::source_map(module, app, &pe, &pdb);
    })
    .map_err(lamella_wire_host::bake::Refused::into_text)?;
    Ok(Built { srcmap: srcmap?, carried: crate::carried_text(&set, &baked), image: baked.image })
}

/// A live debug session: the DAP debugger over a wire backend, and its request seq.
struct Session {
    debugger: Debugger,
    seq: i64,
}

/// Send one DAP request and collect the resulting messages (response + events).
fn handle(dbg: &mut Debugger, seq: &mut i64, command: &str, arguments: Option<Value>) -> Vec<Message> {
    let req = Request { seq: *seq, command: command.to_owned(), arguments };
    *seq += 1;
    dbg.handle(&req)
}

fn find_event<'a>(msgs: &'a [Message], event: &str) -> Option<&'a Value> {
    msgs.iter().find_map(|m| match m {
        Message::Event(e) if e.event == event => Some(e.body.as_ref().unwrap_or(&Value::Null)),
        _ => None,
    })
}

fn response_ok(msgs: &[Message], command: &str) -> bool {
    msgs.iter().any(|m| matches!(m, Message::Response(r) if r.command == command && r.success))
}

/// What `lamella_debug_launch` answers when the debugger's `launch` did not succeed: the reason the
/// debugger gave, which says what the board or the image refused, or the steps that did not succeed
/// when it gave none.
fn launch_failure(target: &str, launched: &[Message]) -> String {
    let reason = launched.iter().find_map(|m| match m {
        Message::Response(r) if r.command == "launch" && !r.success => r.message.as_deref(),
        _ => None,
    });
    match reason {
        Some(reason) => format!("debug launch failed on {target}: {reason}"),
        None => format!("debug launch failed on {target} (deploy/attach did not succeed)."),
    }
}

/// What `lamella_debug_launch` answers when the board `target` names cannot be opened for debugging:
/// the target, then why, in the words every host gives.
fn cannot_open(target: &str, failure: lamella_wire_host::OpenFailure) -> Value {
    text_result(format!("cannot open {target} for debug: {}.", lamella_wire_host::open_failure(failure)), true)
}

/// The top stack frame as "Type.Method (input.cs:line)", by asking the debugger for its stack.
fn top_frame(session: &mut Session) -> String {
    let st = handle(&mut session.debugger, &mut session.seq, "stackTrace", Some(json!({ "threadId": 1 })));
    let frame = st.iter().find_map(|m| match m {
        Message::Response(r) if r.command == "stackTrace" => r
            .body
            .as_ref()
            .and_then(|b| b.get("stackFrames"))
            .and_then(Value::as_array)
            .and_then(|f| f.first()),
        _ => None,
    });
    match frame {
        Some(f) => {
            let name = f.get("name").and_then(Value::as_str).unwrap_or("?");
            let line = f.get("line").and_then(Value::as_i64).unwrap_or(0);
            let src = f
                .get("source")
                .and_then(|s| s.get("name").or_else(|| s.get("path")))
                .and_then(Value::as_str)
                .unwrap_or(DOCUMENT);
            format!("{name} ({src}:{line})")
        }
        None => "(no frame)".to_owned(),
    }
}

/// Summarize what a resume/step produced: an exit, a fault, or a stop (with reason + location).
fn stop_summary(session: &mut Session, msgs: &[Message]) -> String {
    if let Some(body) = find_event(msgs, "exited") {
        let code = body.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
        return format!("program exited (code {code}).");
    }
    if find_event(msgs, "stopped").is_none() {
        if find_event(msgs, "terminated").is_some() {
            return "program terminated.".to_owned();
        }
        return "running (no stop reported within the timeout).".to_owned();
    }
    let body = find_event(msgs, "stopped").unwrap_or(&Value::Null);
    let reason = body.get("reason").and_then(Value::as_str).unwrap_or("stopped");
    let extra = body
        .get("description")
        .or_else(|| body.get("text"))
        .and_then(Value::as_str)
        .map(|d| format!(" -- {d}"))
        .unwrap_or_default();
    format!("stopped ({reason}) at {}{extra}", top_frame(session))
}

/// Resume the target (`continue`/`stepIn`/`next`/`stepOut`) and WAIT for the resulting stop. A Lamella Link stop is
/// ASYNCHRONOUS -- the resume request only tells the device to run; the breakpoint/step/exit arrives later as an
/// event surfaced by `Debugger::poll`. So if the immediate response carried no terminal event, poll until one
/// does (or a timeout). Without this, a `continue` returns "still running" and the stop leaks into the next call.
fn resume_and_wait(session: &mut Session, command: &str, arguments: Option<Value>) -> String {
    let terminal = |msgs: &[Message]| {
        find_event(msgs, "stopped").is_some()
            || find_event(msgs, "exited").is_some()
            || find_event(msgs, "terminated").is_some()
    };
    let msgs = handle(&mut session.debugger, &mut session.seq, command, arguments);
    if terminal(&msgs) {
        return stop_summary(session, &msgs);
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let polled = session.debugger.poll();
        if terminal(&polled) {
            return stop_summary(session, &polled);
        }
        if Instant::now() >= deadline {
            return "still running after 20s (no breakpoint hit / no exit).".to_owned();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The variables of the scope named `name` in a frame whose `scopes` answer is `scopes`, as the
/// debugger lists them when asked for that scope's `variables`. None when it lists no such scope.
fn scope_variables(session: &mut Session, scopes: &[Message], name: &str) -> Vec<Value> {
    let reference = scopes.iter().find_map(|m| match m {
        Message::Response(r) if r.command == "scopes" => r
            .body
            .as_ref()
            .and_then(|b| b.get("scopes"))
            .and_then(Value::as_array)
            .and_then(|listed| listed.iter().find(|scope| scope.get("name").and_then(Value::as_str) == Some(name)))
            .and_then(|scope| scope.get("variablesReference"))
            .and_then(Value::as_i64),
        _ => None,
    });
    let Some(reference) = reference else {
        return Vec::new();
    };
    let answered = handle(&mut session.debugger, &mut session.seq, "variables", Some(json!({ "variablesReference": reference })));
    answered
        .iter()
        .find_map(|m| match m {
            Message::Response(r) if r.command == "variables" => {
                r.body.as_ref().and_then(|b| b.get("variables")).and_then(Value::as_array).cloned()
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// How many frames the stack of the paused program holds, by asking the debugger for it.
fn frames_held(session: &mut Session) -> usize {
    let st = handle(&mut session.debugger, &mut session.seq, "stackTrace", Some(json!({ "threadId": 1 })));
    st.iter()
        .find_map(|m| match m {
            Message::Response(r) if r.command == "stackTrace" => {
                r.body.as_ref().and_then(|b| b.get("stackFrames")).and_then(Value::as_array).map(Vec::len)
            }
            _ => None,
        })
        .unwrap_or(0)
}

/// What `lamella_debug_locals` answers for frame `frame` when the stack holds only `held` frames.
fn no_such_frame(frame: i64, held: usize) -> String {
    match held {
        0 => format!("no frame {frame}: the stack holds no frames, so the program is not paused."),
        1 => format!("no frame {frame}: the stack holds 1 frame, numbered from 0 at the innermost."),
        _ => format!("no frame {frame}: the stack holds {held} frames, numbered from 0 at the innermost."),
    }
}

/// One scope's part of a `lamella_debug_locals` answer: `heading:` and then a `name = value` line for
/// each variable, or `heading: none` when the scope holds none.
fn listed(heading: &str, variables: &[Value]) -> String {
    if variables.is_empty() {
        return format!("{heading}: none");
    }
    let lines: Vec<String> = variables
        .iter()
        .map(|v| {
            let name = v.get("name").and_then(Value::as_str).unwrap_or("?");
            let value = v.get("value").and_then(Value::as_str).unwrap_or("?");
            format!("  {name} = {value}")
        })
        .collect();
    format!("{heading}:\n{}", lines.join("\n"))
}

/// The debug-session registry, held by the server.
pub struct Sessions {
    map: HashMap<String, Session>,
    next: u64,
}

impl Sessions {
    pub fn new() -> Self {
        Self { map: HashMap::new(), next: 1 }
    }

    fn get(&mut self, id: &str) -> Result<&mut Session, Value> {
        self.map
            .get_mut(id)
            .ok_or_else(|| text_result(format!("no such debug session '{id}' (launch one first)."), true))
    }

    /// `lamella_debug_launch`: compile once for no board, so a program that does not compile never
    /// touches the board; HELLO it; check the scope; build for the board that answered; deploy, attach
    /// and stop at entry.
    pub fn launch(
        &mut self,
        scope: &crate::DeviceScope,
        check: &lamella_wire_host::engine::LcscCompiler,
        target: &str,
        code: &str,
        references: &[String],
    ) -> Value {
        if let Some(refused) = WireHostBackend::refusal(target) {
            return cannot_open(target, refused);
        }
        if let Err(why) = ReferenceSet::for_board(check.clone(), None)
            .naming(references)
            .and_then(|set| crate::compile_against(&set, code))
        {
            return text_result(why, true);
        }
        let backend = match WireHostBackend::open_target(target, crate::BAUD, Vec::new(), Duration::from_secs(20)) {
            Ok(b) => b,
            Err(e) => return cannot_open(target, e),
        };
        if let Err(why) = scope.permits_link_board(backend.identity().product_model) {
            return text_result(why, true);
        }
        self.launch_on(backend, check, target, code, references)
    }

    /// The rest of `lamella_debug_launch` once the board `target` names has answered its HELLO on
    /// `backend`: build for that board, deploy, attach and stop at entry.
    fn launch_on(
        &mut self,
        backend: WireHostBackend,
        check: &lamella_wire_host::engine::LcscCompiler,
        target: &str,
        code: &str,
        references: &[String],
    ) -> Value {
        let board = lamella_wire_host::boards::board_answering(backend.identity().product_model);
        let built = match compile_bake_srcmap(check, board.as_deref(), references, code) {
            Ok(built) => built,
            Err(e) => return text_result(e, true),
        };
        let backend = backend.with_image(built.image).with_srcmap(Some(built.srcmap));
        let mut session = Session { debugger: Debugger::with_backend(Box::new(backend)), seq: 1 };
        let _ = handle(&mut session.debugger, &mut session.seq, "initialize", None);
        let launched = handle(&mut session.debugger, &mut session.seq, "launch", Some(json!({ "stopOnEntry": true })));
        if !response_ok(&launched, "launch") {
            return text_result(launch_failure(target, &launched), true);
        }
        let done = handle(&mut session.debugger, &mut session.seq, "configurationDone", None);
        let summary = stop_summary(&mut session, &done);
        let id = format!("dbg{}", self.next);
        self.next += 1;
        self.map.insert(id.clone(), session);
        text_result(
            format!(
                "debug session '{id}' launched on {target}.\n{summary}\nSet breakpoints, then continue/step. Disconnect when done.\n\
                 Built for {}.\n{}",
                crate::built_for(board.as_deref()),
                built.carried
            ),
            false,
        )
    }

    pub fn set_breakpoints(&mut self, id: &str, lines: &[i64], source: &str) -> Value {
        let session = match self.get(id) {
            Ok(s) => s,
            Err(v) => return v,
        };
        let doc = if source.is_empty() { DOCUMENT } else { source };
        let bps: Vec<Value> = lines.iter().map(|l| json!({ "line": l })).collect();
        let args = json!({ "source": { "path": doc, "name": doc }, "breakpoints": bps });
        let msgs = handle(&mut session.debugger, &mut session.seq, "setBreakpoints", Some(args));
        let bound: Vec<String> = msgs
            .iter()
            .find_map(|m| match m {
                Message::Response(r) if r.command == "setBreakpoints" => {
                    r.body.as_ref().and_then(|b| b.get("breakpoints")).and_then(Value::as_array).cloned()
                }
                _ => None,
            })
            .unwrap_or_default()
            .iter()
            .map(|b| {
                let line = b.get("line").and_then(Value::as_i64).unwrap_or(0);
                let ok = b.get("verified").and_then(Value::as_bool).unwrap_or(false);
                format!("line {line}: {}", if ok { "bound" } else { "UNBOUND (no code there)" })
            })
            .collect();
        let body = if bound.is_empty() { "(no breakpoints)".to_owned() } else { bound.join("\n") };
        text_result(format!("breakpoints on {doc}:\n{body}"), false)
    }

    pub fn cont(&mut self, id: &str) -> Value {
        let session = match self.get(id) {
            Ok(s) => s,
            Err(v) => return v,
        };
        text_result(resume_and_wait(session, "continue", None), false)
    }

    pub fn step(&mut self, id: &str, kind: &str) -> Value {
        let session = match self.get(id) {
            Ok(s) => s,
            Err(v) => return v,
        };
        let command = match kind {
            "in" => "stepIn",
            "out" => "stepOut",
            _ => "next",
        };
        text_result(resume_and_wait(session, command, Some(json!({ "threadId": 1 }))), false)
    }

    pub fn stack(&mut self, id: &str) -> Value {
        let session = match self.get(id) {
            Ok(s) => s,
            Err(v) => return v,
        };
        let st = handle(&mut session.debugger, &mut session.seq, "stackTrace", Some(json!({ "threadId": 1 })));
        let frames = st.iter().find_map(|m| match m {
            Message::Response(r) if r.command == "stackTrace" => {
                r.body.as_ref().and_then(|b| b.get("stackFrames")).and_then(Value::as_array).cloned()
            }
            _ => None,
        });
        let text = match frames {
            Some(frames) if !frames.is_empty() => frames
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let name = f.get("name").and_then(Value::as_str).unwrap_or("?");
                    let line = f.get("line").and_then(Value::as_i64).unwrap_or(0);
                    let src = f.get("source").and_then(|s| s.get("name")).and_then(Value::as_str).unwrap_or(DOCUMENT);
                    format!("#{i}  {name} ({src}:{line})")
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => "(no frames -- the session may not be stopped)".to_owned(),
        };
        text_result(text, false)
    }

    /// `lamella_debug_locals`: the locals and the arguments of the paused frame `frame`, each by name
    /// and value under its own heading, the locals first.
    ///
    /// **EACH SCOPE BY ITS NAME.** The debugger lists a frame's scopes as its arguments, its locals
    /// and its evaluation stack, in that order, and this reads the first two by name, so a method's
    /// arguments are never given as its locals. A frame that holds neither is answered so, once the
    /// stack shows that it holds that frame. A target that cannot read a frame says why in a row of
    /// its own, which is shown as it comes.
    pub fn locals(&mut self, id: &str, frame: i64) -> Value {
        let session = match self.get(id) {
            Ok(s) => s,
            Err(v) => return v,
        };
        let scopes = handle(&mut session.debugger, &mut session.seq, "scopes", Some(json!({ "frameId": frame })));
        let locals = scope_variables(session, &scopes, "Locals");
        let arguments = scope_variables(session, &scopes, "Arguments");
        if locals.is_empty() && arguments.is_empty() {
            let held = frames_held(session);
            if !usize::try_from(frame).is_ok_and(|frame| frame < held) {
                return text_result(no_such_frame(frame, held), true);
            }
            return text_result(format!("Frame {frame} holds no locals and no arguments."), false);
        }
        text_result(format!("{}\n{}", listed("Locals", &locals), listed("Arguments", &arguments)), false)
    }

    /// `lamella_debug_eval`: read one variable of the paused frame `frame` by name -- a local or an
    /// argument -- as a debugger's Watch row reads it.
    ///
    /// **A NAME, READ FROM THE FRAME, AND NOTHING RUN ON THE BOARD.** The adapter answers a
    /// frame-scoped `evaluate` from the frame's own variables, and refuses anything longer than one
    /// name rather than evaluate it somewhere that cannot see the frame; that refusal is the answer
    /// here too.
    pub fn eval(&mut self, id: &str, expression: &str, frame: i64) -> Value {
        let session = match self.get(id) {
            Ok(s) => s,
            Err(v) => return v,
        };
        let arguments = json!({ "expression": expression, "frameId": frame, "context": "repl" });
        let answered = handle(&mut session.debugger, &mut session.seq, "evaluate", Some(arguments));
        let response = answered.iter().find_map(|m| match m {
            Message::Response(r) if r.command == "evaluate" => Some(r),
            _ => None,
        });
        match response {
            Some(r) if r.success => {
                let body = r.body.as_ref();
                let value = body.and_then(|b| b.get("result")).and_then(Value::as_str).unwrap_or("?");
                let kind = body.and_then(|b| b.get("type")).and_then(Value::as_str).unwrap_or_default();
                let name = expression.trim();
                let text = if kind.is_empty() { format!("{name} = {value}") } else { format!("{name} = {value} ({kind})") };
                text_result(text, false)
            }
            Some(r) => text_result(r.message.clone().unwrap_or_else(|| "the debugger refused it.".to_owned()), true),
            None => text_result("the debugger gave no answer to the evaluation.".to_owned(), true),
        }
    }

    pub fn disconnect(&mut self, id: &str) -> Value {
        let Some(mut session) = self.map.remove(id) else {
            return text_result(format!("no such debug session '{id}'."), true);
        };
        let _ = handle(&mut session.debugger, &mut session.seq, "disconnect", None);
        text_result(format!("debug session '{id}' disconnected."), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_dap::protocol::Response;

    /// **A LAUNCH THE DEBUGGER REFUSED IS ANSWERED WITH ITS REASON**, which says what the board or the
    /// image refused, in the words every host gives.
    #[test]
    fn a_failed_launch_is_answered_with_the_debuggers_reason() {
        let reason = "The session could not start: Update the board's firmware first.";
        let launched = [Message::Response(Response {
            seq: 2,
            request_seq: 2,
            success: false,
            command: "launch".to_owned(),
            message: Some(reason.to_owned()),
            body: None,
        })];
        assert_eq!(launch_failure("COM8", &launched), format!("debug launch failed on COM8: {reason}"));
    }

    /// A target paused in one frame, `Program.Main` at line 12, whose locals and arguments are the
    /// ones it is given. Every other frame holds nothing.
    struct Paused {
        locals: Vec<(&'static str, &'static str)>,
        arguments: Vec<(&'static str, &'static str)>,
    }

    impl lamella_dap::DebugBackend for Paused {
        fn launch(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn resume(&mut self) -> lamella_dap::Stop {
            lamella_dap::Stop::Breakpoint
        }
        fn step(&mut self) -> lamella_dap::Stop {
            lamella_dap::Stop::Step
        }
        fn depth(&self) -> usize {
            1
        }
        fn set_breakpoints(&mut self, _addresses: &[u64]) -> Result<(), String> {
            Ok(())
        }
        fn stack(&self) -> Vec<lamella_dap::Frame> {
            vec![lamella_dap::Frame { address: 0x4200_0100, name: String::from("Program.Main"), line: 12 }]
        }
        fn variables(&self, frame: usize, scope: lamella_dap::Scope) -> Vec<lamella_dap::Variable> {
            let held = match (frame, scope) {
                (0, lamella_dap::Scope::Locals) => &self.locals,
                (0, lamella_dap::Scope::Arguments) => &self.arguments,
                _ => return Vec::new(),
            };
            held.iter()
                .map(|(name, value)| lamella_dap::Variable {
                    name: (*name).to_owned(),
                    value: (*value).to_owned(),
                    kind: String::from("int"),
                })
                .collect()
        }
        fn read_memory(&self, _address: u64, _len: usize) -> Vec<u8> {
            Vec::new()
        }
        fn read_registers(&self) -> Vec<lamella_dap::Register> {
            Vec::new()
        }
        fn disassemble(&self, _address: u64, _offset: i64, _count: usize) -> Vec<lamella_dap::Disassembled> {
            Vec::new()
        }
        fn take_output(&mut self) -> Option<String> {
            None
        }
    }

    /// The sessions with one session, `dbg1`, over `target`, launched and stopped at its entry as
    /// `lamella_debug_launch` leaves a session.
    fn one_session_over(target: Paused) -> Sessions {
        let mut session = Session { debugger: Debugger::with_backend(Box::new(target)), seq: 1 };
        let _ = handle(&mut session.debugger, &mut session.seq, "initialize", None);
        let _ = handle(&mut session.debugger, &mut session.seq, "launch", Some(json!({ "stopOnEntry": true })));
        let _ = handle(&mut session.debugger, &mut session.seq, "configurationDone", None);
        let mut sessions = Sessions::new();
        sessions.map.insert(String::from("dbg1"), session);
        sessions
    }

    /// A tool's answer as its text and whether it is an error.
    fn answered(result: &Value) -> (String, bool) {
        let text = result["content"][0]["text"].as_str().unwrap_or_default().to_owned();
        (text, result["isError"].as_bool().unwrap_or(false))
    }

    /// **A FRAME's LOCALS ARE ANSWERED AS ITS LOCALS, AND ITS ARGUMENTS APART FROM THEM.** The
    /// debugger lists a frame's arguments before its locals, and the answer gives each list under
    /// its own heading, the locals first.
    #[test]
    fn a_frames_locals_are_answered_and_its_arguments_told_apart() {
        let mut sessions = one_session_over(Paused { locals: vec![("sum", "55")], arguments: vec![("n", "3")] });
        assert_eq!(answered(&sessions.locals("dbg1", 0)), (String::from("Locals:\n  sum = 55\nArguments:\n  n = 3"), false));
    }

    /// **A `Main()` THAT TAKES NO ARGUMENTS SHOWS ITS LOCALS**, and says that it has no arguments.
    #[test]
    fn a_main_that_takes_no_arguments_shows_its_locals() {
        let mut sessions = one_session_over(Paused {
            locals: vec![("sum", "55"), ("i", "11"), ("doubled", "0")],
            arguments: Vec::new(),
        });
        assert_eq!(
            answered(&sessions.locals("dbg1", 0)),
            (String::from("Locals:\n  sum = 55\n  i = 11\n  doubled = 0\nArguments: none"), false)
        );
    }

    /// **A FRAME THAT HOLDS NO LOCALS AND NO ARGUMENTS IS ANSWERED SO**, in a sentence about the
    /// frame. The target answered for it, so the answer does not say the target supplies none.
    #[test]
    fn a_frame_that_holds_no_locals_and_no_arguments_is_answered_so() {
        let mut sessions = one_session_over(Paused { locals: Vec::new(), arguments: Vec::new() });
        assert_eq!(
            answered(&sessions.locals("dbg1", 0)),
            (String::from("Frame 0 holds no locals and no arguments."), false)
        );
    }

    /// **A FRAME THE STACK DOES NOT HOLD IS ANSWERED AS MISSING**, with how many frames the stack
    /// holds, so a frame past the stack's end is never said to hold nothing.
    #[test]
    fn a_frame_the_stack_does_not_hold_is_answered_as_missing() {
        let mut sessions = one_session_over(Paused { locals: vec![("sum", "55")], arguments: Vec::new() });
        assert_eq!(
            answered(&sessions.locals("dbg1", 3)),
            (String::from("no frame 3: the stack holds 1 frame, numbered from 0 at the innermost."), true)
        );
    }
}
