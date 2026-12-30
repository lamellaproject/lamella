//! `Function` and the generator function constructor, behind the `eval` cargo feature: like
//! `eval`, both compile source at run time.
//!
//! Both are CreateDynamicFunction (ECMA-262 17th ed, 20.2.1.1.1). The parameters are parsed
//! alone, the body alone, then the whole function, each a program that must be one parenthesized
//! function expression and nothing else: `(function (P\n) {})`, `(function () {\nbody\n})` and
//! `(function (P\n) {\nbody\n})`. A parameter list or body that closes the function early, or
//! carries text the other half finishes, cannot be one function alone. The whole function is
//! then run as global code, which makes it in the global environment with no binding of its name,
//! sloppy unless its own body is strict, and it is named `anonymous` afterwards (step 29).

use crate::ast::{Expression, Function, Program, Statement};
use crate::interpreter::{Completion, Interpreter};
use crate::object::{Property, PropertyKey, PropertyKind};
use crate::parser::Parsed;
use crate::string_value::JsString;
use crate::value::{JsValue, ObjectId};
use alloc::rc::Rc;

/// The two kinds of function this engine compiles at run time. The async kinds wait for async.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Normal,
    Generator,
}

/// `Function(...)` called: `new.target` is undefined, so the function's prototype is
/// `%Function.prototype%` (20.2.1.1.1 step 1).
pub(crate) fn call_function(
    interpreter: &mut Interpreter,
    _this: JsValue,
    arguments: &[JsValue],
) -> Completion {
    create_dynamic_function(interpreter, Kind::Normal, None, arguments)
}

/// `new Function(...)`, `super(...)` from a subclass, `Reflect.construct(Function, ...)`.
pub(crate) fn construct_function(
    interpreter: &mut Interpreter,
    _this: JsValue,
    arguments: &[JsValue],
) -> Completion {
    let new_target = interpreter.take_construct_new_target();
    create_dynamic_function(interpreter, Kind::Normal, new_target, arguments)
}

/// The generator function constructor called (27.3.1.1).
pub(crate) fn call_generator_function(
    interpreter: &mut Interpreter,
    _this: JsValue,
    arguments: &[JsValue],
) -> Completion {
    create_dynamic_function(interpreter, Kind::Generator, None, arguments)
}

/// The generator function constructor constructed.
pub(crate) fn construct_generator_function(
    interpreter: &mut Interpreter,
    _this: JsValue,
    arguments: &[JsValue],
) -> Completion {
    let new_target = interpreter.take_construct_new_target();
    create_dynamic_function(interpreter, Kind::Generator, new_target, arguments)
}

/// CreateDynamicFunction for `kind`. `new_target` is `new.target` when it is not the constructor
/// itself; its `prototype` is read only after the parse (step 25).
fn create_dynamic_function(
    interpreter: &mut Interpreter,
    kind: Kind,
    new_target: Option<ObjectId>,
    arguments: &[JsValue],
) -> Completion {
    let (parameter_args, body_arg) = match arguments.split_last() {
        Some((body, parameters)) => (parameters, Some(body)),
        None => (&[][..], None),
    };
    let mut parameters = JsString::new();
    let mark = interpreter.roots_mark();
    for (index, argument) in parameter_args.iter().enumerate() {
        interpreter.cut_back(mark);
        let text = match interpreter.to_string_value(argument) {
            Ok(text) => text,
            Err(abrupt) => return abrupt,
        };
        if index > 0 {
            parameters.push_char(',');
        }
        parameters.extend_from(&text);
    }
    let body = match body_arg {
        Some(body) => match interpreter.to_string_value(body) {
            Ok(text) => text,
            Err(abrupt) => return abrupt,
        },
        None => JsString::new(),
    };

    let prefix = match kind {
        Kind::Normal => "(function (",
        Kind::Generator => "(function* (",
    };
    let whole_units = prefix.len() + parameters.len() + "\n) {\n".len() + body.len() + "\n})".len();
    if let Err(abrupt) = crate::eval::room_to_compile(interpreter, whole_units) {
        return abrupt;
    }
    let alone = source(prefix, &parameters, "\n) {})", None);
    if let Err(abrupt) = parse_one_function(interpreter, &alone, kind, Half::Parameters) {
        return abrupt;
    }
    let alone = source(prefix, &JsString::new(), ") {\n", Some((&body, "\n})")));
    if let Err(abrupt) = parse_one_function(interpreter, &alone, kind, Half::Body) {
        return abrupt;
    }
    let whole = source(prefix, &parameters, "\n) {\n", Some((&body, "\n})")));
    let parsed = match parse_one_function(interpreter, &whole, kind, Half::Whole) {
        Ok(parsed) => parsed,
        Err(abrupt) => return abrupt,
    };
    let bytes = crate::bytecode::encode(&parsed.program, &crate::bytecode::Options::minimal());
    drop(parsed);

    let prototype = match new_target {
        Some(target) => match interpreter.get_property(target, &PropertyKey::from_str("prototype")) {
            Completion::Normal(JsValue::Object(prototype)) => Some(prototype),
            Completion::Normal(_) => None,
            abrupt => return abrupt,
        },
        None => None,
    };

    let function = match interpreter.run_indirect_eval(Rc::from(bytes)) {
        Completion::Normal(JsValue::Object(function)) => function,
        Completion::Normal(_) => {
            return interpreter.throw("SyntaxError", "a dynamic function's source made no function")
        }
        abrupt => return abrupt,
    };
    interpreter.object_mut(function).set_own(
        PropertyKey::from_str("name"),
        Property {
            kind: PropertyKind::Data { value: JsValue::string("anonymous"), writable: false },
            enumerable: false,
            configurable: true,
        },
    );
    if let Some(prototype) = prototype {
        interpreter.object_mut(function).prototype = Some(prototype);
    }
    Completion::Normal(JsValue::Object(function))
}

/// `prefix` + `first` + `between`, then the second text and its tail if there is one.
fn source(prefix: &str, first: &JsString, between: &str, second: Option<(&JsString, &str)>) -> JsString {
    let mut text = JsString::from(prefix);
    text.extend_from(first);
    text.push_str(between);
    if let Some((second, tail)) = second {
        text.extend_from(second);
        text.push_str(tail);
    }
    text
}

/// Which text a parse holds: a half wrapped in an empty function, or the whole function.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Half {
    Parameters,
    Body,
    Whole,
}

/// Parses `source`, which must be one parenthesized function expression of `kind` and nothing
/// else, with no body when it holds the parameters alone and no parameters when it holds the body
/// alone; anything else is the SyntaxError the standard's own parse of that half would throw.
fn parse_one_function(
    interpreter: &mut Interpreter,
    source: &JsString,
    kind: Kind,
    half: Half,
) -> Result<Parsed, Completion> {
    let parsed = crate::parser::parse_script_string(source, interpreter.stack_guard());
    if let Some(error) = parsed.diagnostics.iter().find(|diagnostic| diagnostic.is_error()) {
        let message = error.message.clone();
        return Err(interpreter.throw("SyntaxError", &message));
    }
    if parsed.out_of_stack {
        return Err(interpreter.stack_exhausted());
    }
    let alone = match one_function(&parsed.program) {
        Some(function) if function.is_generator == (kind == Kind::Generator) => match half {
            Half::Parameters => function.body.is_empty(),
            Half::Body => function.params.is_empty(),
            Half::Whole => true,
        },
        _ => false,
    };
    if !alone {
        let message = match half {
            Half::Parameters => "the parameters are not a parameter list alone",
            Half::Body => "the body is not a function body alone",
            Half::Whole => "the source is not one function",
        };
        return Err(interpreter.throw("SyntaxError", message));
    }
    Ok(parsed)
}

/// The function expression a program is, when it is one parenthesized function expression and
/// nothing else.
fn one_function(program: &Program) -> Option<&Function> {
    let [Statement::Expression { expression: Expression::Parenthesized { expression, .. }, .. }] =
        program.body.as_slice()
    else {
        return None;
    };
    match expression.as_ref() {
        Expression::Function(function) => Some(function),
        _ => None,
    }
}
