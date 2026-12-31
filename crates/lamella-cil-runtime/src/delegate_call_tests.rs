//! A delegate's `Invoke`, and a thread started on a delegate, over methods with a body and over the runtime's own
//! methods, which have none and get no frame: called alone, and as one of the methods of a combined delegate.

use crate::interp::Session;
use crate::module::{IntrinsicFn, MethodId};
use crate::{Module, Trap, Value, Vm, asm_key, run};
use alloc::{boxed::Box, format, string::String, vec, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use lamella_cil::{Instruction, MethodBodyImage, Opcode, Operand};
use lamella_token::Token;

const INVOKE: Token = Token(0x0A00_0001);
const START_THREAD: Token = Token(0x0A00_0002);
const WRITE_BODY: Token = Token(0x0A00_0003);
const FIELD: Token = Token(0x0400_0001);
const STRUCT: Token = Token(0x0200_0001);

type Outcome = Result<Option<Value>, Trap>;

fn body(code: Vec<Instruction>) -> MethodBodyImage {
    MethodBodyImage {
        max_stack: 8,
        init_locals: true,
        local_var_sig: None,
        code: code.into_boxed_slice(),
        handlers: Box::default(),
    }
}

fn token(opcode: Opcode, token: Token) -> Instruction {
    Instruction::new(opcode, Operand::Token(token))
}

fn number(value: i32) -> Instruction {
    Instruction::new(Opcode::LdcI4, Operand::Int32(value))
}

fn write(vm: &mut Vm, text: &str) {
    vm.write(&text.encode_utf16().collect::<Vec<u16>>());
}

/// One of the runtime's own methods, `void Own(int)` and `int Own(int)` alike: it writes its argument and returns that
/// and 100.
fn own(vm: &mut Vm, _module: &Module, args: &[Value]) -> Outcome {
    let Some(&Value::Int32(n)) = args.last() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write(vm, &format!("own {n};"));
    Ok(Some(Value::Int32(n + 100)))
}

/// What the method with a body calls, to write its argument.
fn write_body(vm: &mut Vm, _module: &Module, args: &[Value]) -> Outcome {
    let Some(&Value::Int32(n)) = args.last() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write(vm, &format!("body {n};"));
    Ok(None)
}

fn add_own(module: &mut Module, func: IntrinsicFn, name: &str, arg_count: u16) -> MethodId {
    module.add_intrinsic(0, func, crate::intrinsic_registry::intrinsic_id(name), arg_count)
}

/// A module with [`own`], a method with a body that writes its argument and returns that and 1000, and an entry that
/// calls the delegate it is given with 7.
struct Fixture {
    module: Module,
    own: MethodId,
    body: MethodId,
    main: MethodId,
}

fn fixture() -> Fixture {
    let mut module = Module::new();
    let own = add_own(&mut module, own, "test_delegate_own", 1);
    let writes = add_own(&mut module, write_body, "test_delegate_write_body", 1);
    module.bind_token(0, WRITE_BODY, writes);
    let with_body = module.add_method_image(
        0,
        body(vec![
            Instruction::simple(Opcode::Ldarg0),
            token(Opcode::Call, WRITE_BODY),
            Instruction::simple(Opcode::Ldarg0),
            number(1000),
            Instruction::simple(Opcode::Add),
            Instruction::simple(Opcode::Ret),
        ]),
        1,
    );
    module.mark_delegate_invoke(0, INVOKE, 1);
    let main = module.add_method_image(
        0,
        body(vec![
            Instruction::simple(Opcode::Ldarg0),
            number(7),
            token(Opcode::Callvirt, INVOKE),
            Instruction::simple(Opcode::Ret),
        ]),
        1,
    );
    Fixture { module, own, body: with_body, main }
}

/// Each list of one to three methods, every one either the runtime's own (`true`) or one with a body.
fn lists() -> Vec<Vec<bool>> {
    (1..=3).flat_map(|length| (0..1u32 << length).map(move |bits| (0..length).map(|n| bits >> n & 1 == 1).collect())).collect()
}

/// A combined delegate calls its methods in the order of its list, each with the arguments of the call, and returns what
/// the last of them returns (ECMA-335 6th ed II.14.6, ECMA-334 2nd ed 22.3), whether a method has a body or is one of the runtime's own.
#[test]
fn a_combined_delegate_calls_each_method_in_order_and_returns_what_the_last_one_returns() {
    for list in lists() {
        let Fixture { module, own, body, main } = fixture();
        let mut vm = Vm::new();
        let bound = list.iter().map(|&is_own| (Value::Null, if is_own { own } else { body })).collect();
        let delegate = vm.heap_mut().alloc_multicast(bound, None);
        let ran = run(&module, &mut vm, main, vec![Value::Object(delegate)]);
        let expected = if list[list.len() - 1] { 107 } else { 1007 };
        assert_eq!(ran, Ok(Some(Value::Int32(expected))), "{list:?}");
        let written: String = list.iter().map(|&is_own| if is_own { "own 7;" } else { "body 7;" }).collect();
        assert_eq!(vm.output_string(), written, "{list:?}");
    }
}

/// A delegate over a struct's method holds a box of the struct, and the method takes the address of the value inside it
/// (ECMA-335 6th ed II.13.3), wherever the method stands in a combined delegate's list.
#[test]
fn a_structs_method_takes_its_receiver_by_address_wherever_it_stands_in_the_list() {
    let Fixture { mut module, own, body: with_body, main } = fixture();
    let structure = module.add_type(vec![Value::Int32(0)]);
    module.set_type_is_value_type(structure, true);
    module.bind_type_token(0, STRUCT, structure);
    module.bind_field(0, FIELD, 0);
    module.bind_field_type(0, FIELD, structure);
    let add = module.add_method_image(
        0,
        body(vec![
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::Ldarg0),
            token(Opcode::Ldfld, FIELD),
            Instruction::simple(Opcode::Ldarg1),
            Instruction::simple(Opcode::Add),
            token(Opcode::Stfld, FIELD),
            Instruction::simple(Opcode::Ldarg0),
            token(Opcode::Ldfld, FIELD),
            Instruction::simple(Opcode::Ret),
        ]),
        2,
    );
    module.set_method_type(add, structure);
    for before in [None, Some(own), Some(with_body)] {
        let mut vm = Vm::new();
        let boxed = vm.heap_mut().alloc_boxed(asm_key(0, STRUCT.0), Value::Struct(vec![Value::Int32(5)].into_boxed_slice()));
        let receiver = Value::Object(boxed);
        let mut bound: Vec<(Value, MethodId)> = before.into_iter().map(|method| (Value::Null, method)).collect();
        bound.extend([(receiver.clone(), add), (receiver, add)]);
        let delegate = vm.heap_mut().alloc_multicast(bound, None);
        let ran = run(&module, &mut vm, main, vec![Value::Object(delegate)]);
        assert_eq!(ran, Ok(Some(Value::Int32(19))), "5 and 7 and 7, in the one box, after {before:?}");
    }
}

/// An exception that a method of the list raises ends the call, and the methods after it are not called (ECMA-334 2nd ed
/// 22.3), whether the method that raises it has a body or is one of the runtime's own.
#[test]
#[cfg(feature = "exceptions")]
fn an_exception_from_one_method_ends_the_call() {
    fn refuse(_vm: &mut Vm, _module: &Module, _args: &[Value]) -> Outcome {
        Err(Trap::DivideByZero)
    }
    let Fixture { mut module, own, body: with_body, main } = fixture();
    let own_refusal = add_own(&mut module, refuse, "test_delegate_refuse", 1);
    let body_refusal = module.add_method_image(
        0,
        body(vec![number(1), number(0), Instruction::simple(Opcode::Div), Instruction::simple(Opcode::Ret)]),
        1,
    );
    for refusal in [own_refusal, body_refusal] {
        for after in [own, with_body] {
            for before in [&[][..], &[own], &[with_body]] {
                let mut vm = Vm::new();
                let mut bound: Vec<(Value, MethodId)> = before.iter().map(|&method| (Value::Null, method)).collect();
                bound.extend([(Value::Null, refusal), (Value::Null, after)]);
                let delegate = vm.heap_mut().alloc_multicast(bound, None);
                let ran = run(&module, &mut vm, main, vec![Value::Object(delegate)]);
                assert!(matches!(&ran, Err(Trap::UnhandledException(thrown)) if thrown.type_name.as_deref() == Some("System.DivideByZeroException")), "got {ran:?}");
                let written: String = before.iter().map(|&method| if method == own { "own 7;" } else { "body 7;" }).collect();
                assert_eq!(vm.output_string(), written, "nothing after the method that refused");
            }
        }
    }
}

/// The clock of [`a_method_that_makes_its_thread_wait_does_so_before_the_next_one_is_called`].
static CLOCK: AtomicU64 = AtomicU64::new(0);

/// One of the runtime's own methods can make its thread wait, as `Thread.Sleep` does: the wait is over before the next
/// method of the list is called, whether the scheduler runs the thread or a session runs by itself.
#[test]
fn a_method_that_makes_its_thread_wait_does_so_before_the_next_one_is_called() {
    fn sleep(vm: &mut Vm, _module: &Module, args: &[Value]) -> Outcome {
        let Some(&Value::Int32(millis)) = args.last() else {
            return Err(Trap::TypeMismatch(Opcode::Call));
        };
        vm.request_sleep(u64::from(millis.unsigned_abs()));
        Ok(None)
    }
    fn write_time(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Outcome {
        write(vm, &format!("at {};", CLOCK.load(Ordering::SeqCst)));
        Ok(Some(Value::Int32(3)))
    }
    let Fixture { mut module, main, .. } = fixture();
    let sleep = add_own(&mut module, sleep, "test_delegate_sleep", 1);
    let write_time = add_own(&mut module, write_time, "test_delegate_write_time", 1);
    let list = [write_time, sleep, write_time, sleep, sleep, write_time].map(|method| (Value::Null, method));
    let mut vm = Vm::new();
    CLOCK.store(0, Ordering::SeqCst);
    vm.set_clock(|| CLOCK.load(Ordering::SeqCst), |millis| {
        CLOCK.fetch_add(millis, Ordering::SeqCst);
    });
    let delegate = vm.heap_mut().alloc_multicast(list.to_vec(), None);
    assert_eq!(run(&module, &mut vm, main, vec![Value::Object(delegate)]), Ok(Some(Value::Int32(3))));
    assert_eq!(vm.output_string(), "at 0;at 7;at 21;");
    // Outside the scheduler nothing waits, and the list still runs to its end.
    let mut vm = Vm::new();
    let delegate = vm.heap_mut().alloc_multicast(list.to_vec(), None);
    let mut session = Session::new(&module, main, vec![Value::Object(delegate)]).expect("a session");
    assert_eq!(session.run(&module, &mut vm), Ok(Some(Value::Int32(3))));
    assert_eq!(vm.output_string(), "at 21;at 21;at 21;");
}

/// The methods of the list still to be called, and the arguments of the call, are roots while one of the runtime's own
/// methods runs: a collection in a run that the method starts moves the objects, and the next method is given them where
/// they are.
#[test]
#[cfg(feature = "gc")]
fn a_collection_during_one_of_the_runtimes_own_methods_moves_the_rest_of_the_list() {
    const COLLECT: Token = Token(0x0A00_0010);
    fn ask_for_collection(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Outcome {
        vm.request_collect();
        Ok(None)
    }
    /// Runs the method bound to the type initializer's place in the module: `call COLLECT; ret`.
    fn collect_in_a_run_of_its_own(vm: &mut Vm, module: &Module, _args: &[Value]) -> Outcome {
        let nested = module.resolve(0, Token(0x0600_0042)).ok_or(Trap::StackUnderflow)?;
        Session::new(module, nested, Vec::new())?.run(module, vm)?;
        Ok(None)
    }
    /// The lengths of the two strings it is given, as the digits of one number.
    fn lengths(vm: &mut Vm, _module: &Module, args: &[Value]) -> Outcome {
        let mut all = 0;
        for arg in args {
            let &Value::Object(text) = arg else {
                return Err(Trap::TypeMismatch(Opcode::Call));
            };
            let units = vm.heap().as_string(text).ok_or(Trap::TypeMismatch(Opcode::Call))?;
            all = all * 10 + i32::try_from(units.len()).unwrap_or(0);
        }
        Ok(Some(Value::Int32(all)))
    }
    let mut module = Module::new();
    let ask = add_own(&mut module, ask_for_collection, "test_delegate_ask_for_collection", 0);
    module.bind_token(0, COLLECT, ask);
    let nested = module.add_method_image(0, body(vec![token(Opcode::Call, COLLECT), Instruction::simple(Opcode::Ret)]), 0);
    module.bind_token(0, Token(0x0600_0042), nested);
    let collect = add_own(&mut module, collect_in_a_run_of_its_own, "test_delegate_collect", 1);
    let lengths = add_own(&mut module, lengths, "test_delegate_lengths", 2);
    module.mark_delegate_invoke(0, INVOKE, 1);
    let main = module.add_method_image(
        0,
        body(vec![
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::Ldarg1),
            token(Opcode::Callvirt, INVOKE),
            Instruction::simple(Opcode::Ret),
        ]),
        2,
    );
    let mut vm = Vm::new();
    vm.heap_mut().alloc_instance(0, Vec::new());
    let texts = ["a", "bb", "ccc", "dddd"].map(|text| vm.heap_mut().alloc_text(text));
    let list = vec![(Value::Null, collect), (Value::Object(texts[1]), lengths)];
    let delegate = vm.heap_mut().alloc_multicast(list, None);
    let ran = run(&module, &mut vm, main, vec![Value::Object(delegate), Value::Object(texts[2])]);
    assert_eq!(ran, Ok(Some(Value::Int32(23))), "the second string bound, the third passed");
}

/// A thread started on a delegate calls each of its methods in turn, with a struct's receiver by address, and ends after
/// the last; `Thread.Start` of a delegate over one of the runtime's own methods, such as `Console.WriteLine`, runs that.
#[test]
fn a_thread_started_on_a_delegate_calls_each_of_its_methods() {
    fn own_mark(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Outcome {
        write(vm, "own;");
        Ok(None)
    }
    fn body_mark(vm: &mut Vm, _module: &Module, args: &[Value]) -> Outcome {
        match args {
            [] => write(vm, "body;"),
            [Value::Int32(n)] => write(vm, &format!("struct {n};")),
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        }
        Ok(None)
    }
    const MARK_FIELD: Token = Token(0x0A00_0020);
    let mut module = Module::new();
    let start = add_own(&mut module, crate::intrinsics::thread_start, "thread_start", 2);
    module.bind_token(0, START_THREAD, start);
    let own = add_own(&mut module, own_mark, "test_delegate_own_mark", 0);
    let mark = add_own(&mut module, body_mark, "test_delegate_body_mark", 0);
    module.bind_token(0, WRITE_BODY, mark);
    let mark_field = add_own(&mut module, body_mark, "test_delegate_body_mark", 1);
    module.bind_token(0, MARK_FIELD, mark_field);
    let with_body = module.add_method_image(0, body(vec![token(Opcode::Call, WRITE_BODY), Instruction::simple(Opcode::Ret)]), 0);
    let structure = module.add_type(vec![Value::Int32(0)]);
    module.set_type_is_value_type(structure, true);
    module.bind_type_token(0, STRUCT, structure);
    module.bind_field(0, FIELD, 0);
    module.bind_field_type(0, FIELD, structure);
    let of_struct = module.add_method_image(
        0,
        body(vec![
            Instruction::simple(Opcode::Ldarg0),
            token(Opcode::Ldfld, FIELD),
            token(Opcode::Call, MARK_FIELD),
            Instruction::simple(Opcode::Ret),
        ]),
        1,
    );
    module.set_method_type(of_struct, structure);
    let main = module.add_method_image(
        0,
        body(vec![
            Instruction::simple(Opcode::Ldarg0),
            number(0),
            token(Opcode::Call, START_THREAD),
            Instruction::simple(Opcode::Ret),
        ]),
        1,
    );
    let mut lists: Vec<Vec<(MethodId, &str)>> = lists()
        .into_iter()
        .map(|list| list.into_iter().map(|is_own| if is_own { (own, "own;") } else { (with_body, "body;") }).collect())
        .collect();
    lists.extend([vec![(of_struct, "struct 5;")], vec![(own, "own;"), (of_struct, "struct 5;")], vec![(of_struct, "struct 5;"), (with_body, "body;")]]);
    for list in lists {
        let mut vm = Vm::new();
        let boxed = vm.heap_mut().alloc_boxed(asm_key(0, STRUCT.0), Value::Struct(vec![Value::Int32(5)].into_boxed_slice()));
        let bound = list
            .iter()
            .map(|&(method, _)| (if method == of_struct { Value::Object(boxed) } else { Value::Null }, method))
            .collect();
        let delegate = vm.heap_mut().alloc_multicast(bound, None);
        assert_eq!(run(&module, &mut vm, main, vec![Value::Object(delegate)]), Ok(Some(Value::Int32(1))), "the thread's id");
        let written: String = list.iter().map(|&(_, text)| text).collect();
        assert_eq!(vm.output_string(), written);
    }
}

#[cfg(all(feature = "exceptions", feature = "csharp-1-and-2-rules"))]
#[test]
fn only_the_csharp_1_library_lets_join_return_after_an_unhandled_worker_exception() {
    const JOIN: Token = Token(0x0A00_0004);
    for marker in [None, Some(false), Some(true)] {
        let mut module = Module::new();
        let start = add_own(&mut module, crate::intrinsics::thread_start, "thread_start", 2);
        let join = add_own(&mut module, crate::intrinsics::thread_join, "thread_join", 1);
        let writes = add_own(&mut module, write_body, "test_delegate_write_body", 1);
        module.bind_token(0, START_THREAD, start);
        module.bind_token(0, JOIN, join);
        module.bind_token(0, WRITE_BODY, writes);
        let main = module.add_method_image(
            0,
            body(vec![
                Instruction::simple(Opcode::Ldarg0),
                number(0),
                token(Opcode::Call, START_THREAD),
                Instruction::simple(Opcode::Dup),
                token(Opcode::Call, JOIN),
                Instruction::simple(Opcode::Ret),
            ]),
            1,
        );
        let worker = module.add_method_image(
            0,
            body(vec![
                number(7),
                token(Opcode::Call, WRITE_BODY),
                Instruction::simple(Opcode::Ldnull),
                Instruction::simple(Opcode::Throw),
            ]),
            0,
        );
        let invalid = module.add_method_image(0, body(vec![Instruction::simple(Opcode::Pop)]), 0);
        if let Some(csharp1) = marker {
            module.set_csharp_1_and_2_rules(main, csharp1);
        }
        module.freeze();
        let mut vm = Vm::new();
        let list = vec![(Value::Null, worker), (Value::Null, worker)];
        let delegate = vm.heap_mut().alloc_multicast(list, None);
        let ran = run(&module, &mut vm, main, vec![Value::Object(delegate)]);
        assert_eq!(vm.output_string(), "body 7;", "the second method must never run");
        let fatal = run(&module, &mut Vm::new(), worker, vec![]).unwrap_err();
        assert!(matches!(fatal, Trap::UnhandledException(_)));
        if marker == Some(true) && cfg!(feature = "bcl") {
            assert!(vm.take_worker_exceptions().eq([fatal.clone()]));

            let mut streamed = Vm::new();
            let delegate = streamed.heap_mut().alloc_multicast(vec![(Value::Null, worker)], None);
            let mut reports = Vec::new();
            let result = crate::run_interruptible(&module, &mut streamed, main, vec![Value::Object(delegate)], &mut |vm| {
                for trap in vm.take_worker_exceptions() {
                    assert!(!vm.is_thread_finished(1));
                    reports.push(trap);
                }
                true
            });
            assert!(matches!(result, Ok(crate::Ran::Finished(Some(Value::Int32(1))))));
            assert_eq!(reports, [fatal]);
            assert!(streamed.is_thread_finished(1));
            assert_eq!(streamed.take_worker_exceptions().next(), None);
        }
        assert_eq!(vm.take_worker_exceptions().next(), None);
        if marker == Some(true) {
            assert_eq!(ran, Ok(Some(Value::Int32(1))));
            assert!(vm.is_thread_finished(1));
            assert!(!vm.hold_raised_in_nested_run());
        } else {
            assert!(
                matches!(&ran, Err(Trap::UnhandledException(e)) if e.type_name.as_deref() == Some("System.NullReferenceException")),
                "{ran:?}"
            );
        }

        let mut vm = Vm::new();
        let delegate = vm.heap_mut().alloc_multicast(vec![(Value::Null, invalid)], None);
        assert_eq!(run(&module, &mut vm, main, vec![Value::Object(delegate)]), Err(Trap::StackUnderflow));
        assert_eq!(vm.take_worker_exceptions().next(), None);
    }
}

/// A call of a delegate that was made from another one runs what the other one runs, through as many of them as there are.
#[test]
fn a_call_goes_through_every_delegate_that_a_delegate_was_made_from() {
    let Fixture { module, own, body, main } = fixture();
    let mut vm = Vm::new();
    let heap = vm.heap_mut();
    let mut over = heap.alloc_multicast(vec![(Value::Null, own), (Value::Null, body)], None);
    for _ in 0..100_000 {
        over = heap.alloc_delegate(Value::Object(over), crate::object::INVOKE_OF_TARGET, None);
    }
    assert_eq!(run(&module, &mut vm, main, vec![Value::Object(over)]), Ok(Some(Value::Int32(1007))));
    assert_eq!(vm.output_string(), "own 7;body 7;");
}

/// `newobj` of a delegate refuses a null receiver for a method that takes `this`, and takes one for a method that does not
/// (ECMA-335 6th ed II.14.6, Delegates).
#[test]
fn a_null_receiver_is_refused_for_a_method_that_takes_this() {
    const CONSTRUCTOR: Token = Token(0x0A00_0077);
    const POINTER: Token = Token(0x0600_0077);
    let Fixture { mut module, own, body: with_body, .. } = fixture();
    module.mark_delegate_ctor(0, CONSTRUCTOR, None);
    for (takes_this, method) in [(false, own), (false, with_body), (true, own), (true, with_body)] {
        if takes_this {
            module.mark_takes_this(method);
        }
        module.bind_token(0, POINTER, method);
        let makes = module.add_method_image(
            0,
            body(vec![
                Instruction::simple(Opcode::Ldnull),
                token(Opcode::Ldftn, POINTER),
                token(Opcode::Newobj, CONSTRUCTOR),
                Instruction::simple(Opcode::Ldnull),
                Instruction::simple(Opcode::Ceq),
                Instruction::simple(Opcode::Ret),
            ]),
            0,
        );
        let made = run(&module, &mut Vm::new(), makes, Vec::new());
        if takes_this {
            assert!(made.is_err(), "{method}: {made:?}");
        } else {
            assert_eq!(made, Ok(Some(Value::Int32(0))), "{method}");
        }
    }
}

/// A delegate over an extension method passes the method its receiver as the first argument, null too (ECMA-334 5th ed
/// 11.8, Method group conversions): in a call of the delegate, wherever the method stands in its list, and where a thread
/// starts at it.
#[test]
fn a_null_receiver_of_an_extension_method_is_passed_to_it() {
    /// `static void Mark(this C receiver)`.
    fn mark(vm: &mut Vm, _module: &Module, args: &[Value]) -> Outcome {
        write(vm, if matches!(args, [Value::Null]) { "null;" } else { "other;" });
        Ok(None)
    }
    let Fixture { mut module, own, main, .. } = fixture();
    let plus = module.add_method_image(
        0,
        body(vec![
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::Ldnull),
            Instruction::simple(Opcode::Ceq),
            number(1000),
            Instruction::simple(Opcode::Mul),
            Instruction::simple(Opcode::Ldarg1),
            Instruction::simple(Opcode::Add),
            Instruction::simple(Opcode::Ret),
        ]),
        2,
    );
    let own_mark = add_own(&mut module, mark, "test_delegate_mark_receiver", 1);
    let start = add_own(&mut module, crate::intrinsics::thread_start, "thread_start", 2);
    module.bind_token(0, WRITE_BODY, own_mark);
    module.bind_token(0, START_THREAD, start);
    let marks = module.add_method_image(
        0,
        body(vec![Instruction::simple(Opcode::Ldarg0), token(Opcode::Call, WRITE_BODY), Instruction::simple(Opcode::Ret)]),
        1,
    );
    let starts = module.add_method_image(
        0,
        body(vec![
            Instruction::simple(Opcode::Ldarg0),
            number(0),
            token(Opcode::Call, START_THREAD),
            Instruction::simple(Opcode::Ret),
        ]),
        1,
    );
    let over = |vm: &mut Vm, list: &[MethodId]| {
        let bound = list.iter().map(|&method| (Value::Null, method)).collect();
        Value::Object(vm.heap_mut().alloc_multicast(bound, None))
    };
    for list in [&[plus][..], &[own, plus], &[plus, plus]] {
        let mut vm = Vm::new();
        let delegate = over(&mut vm, list);
        assert_eq!(run(&module, &mut vm, main, vec![delegate]), Ok(Some(Value::Int32(1007))), "{list:?}");
    }
    for list in [&[marks][..], &[own_mark], &[own_mark, marks], &[marks, own_mark]] {
        let mut vm = Vm::new();
        let delegate = over(&mut vm, list);
        assert_eq!(run(&module, &mut vm, starts, vec![delegate]), Ok(Some(Value::Int32(1))), "the thread's id");
        assert_eq!(vm.output_string(), "null;".repeat(list.len()), "{list:?}");
    }
}
