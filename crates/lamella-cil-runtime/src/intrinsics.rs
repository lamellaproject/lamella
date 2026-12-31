//! Runtime-native intrinsics: the Rust implementations a few BCL methods bind to.

#[cfg(feature = "reflection")]
use crate::interp::PendingCctor;
use crate::interp::{Session, Vm};
use crate::module::{AttributeRecord, BoxedPrimitive, CastElem, CastPrim, Module, TypeId, Words};
#[cfg(feature = "reflection")]
use crate::module::param_attr_key;
use crate::net::{Interest, NetResult};
use crate::tls::{ClientIdentity, IdentityError, TlsStack, TlsVersionRange, VerifyMode};
use crate::object::{Object, ObjectRef, Refused, decode_string};
use crate::trap::{RefusedWith, Trap};
use crate::value::{Location, Value};
use alloc::borrow::Cow;
#[cfg(feature = "float")]
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use lamella_cil::Opcode;

/// A desktop console uses its writer's terminator. A board sends a single line feed.
fn write_console_new_line(vm: &mut Vm) {
    #[cfg(feature = "host-environment")]
    if let Some(ending) = vm.console_new_line.take() {
        vm.write(&ending);
        vm.console_new_line = Some(ending);
        return;
    }
    if vm.environment_backend().is_some_and(|env| !env.uses_line_feed()) {
        vm.write(&[13, 10]);
    } else {
        vm.write(&[10]);
    }
}

/// Shares the terminator set through Console.Out with the static WriteLine overloads.
///
/// # Errors
/// A non-string argument other than null gives a type mismatch.
pub fn console_set_new_line(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    #[cfg(feature = "host-environment")]
    if vm.environment_backend().is_some() {
        vm.console_new_line = match args.first() {
            Some(Value::Null) => None,
            value => Some(string_arg_units(vm, value)?.into_owned()),
        };
    }
    #[cfg(not(feature = "host-environment"))]
    let _ = (vm, args);
    Ok(None)
}

/// `System.Console.WriteLine(System.String)`: write the string's characters
/// followed by a line terminator. `WriteLine(null)` writes just the terminator.
///
/// # Errors
/// Returns [`Trap::TypeMismatch`] if the argument is not a string or null
/// reference.
pub fn console_write_line(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    match args.first() {
        Some(Value::Object(reference)) => {
            let chars: Vec<u16> = vm
                .heap()
                .as_string(*reference)
                .ok_or(Trap::TypeMismatch(Opcode::Call))?
                .to_vec();
            vm.write(&chars);
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err(Trap::TypeMismatch(Opcode::Call)),
    }
    write_console_new_line(vm);
    Ok(None)
}

/// Writes `text` (UTF-16 encoded).
fn write_text(vm: &mut Vm, text: &str) {
    let chars: Vec<u16> = text.encode_utf16().collect();
    vm.write(&chars);
}

/// Writes `text` (UTF-16 encoded) followed by the line terminator.
fn write_line_text(vm: &mut Vm, text: &str) {
    write_text(vm, text);
    write_console_new_line(vm);
}

/// `System.Console.WriteLine()`: write just a line terminator.
///
/// # Errors
/// Never; the signature matches the intrinsic ABI.
pub fn console_write_line_empty(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    write_console_new_line(vm);
    Ok(None)
}

/// `System.Console.WriteLine(int)`: write an `int32` in decimal.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int32`.
pub fn console_write_line_int32(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_line_text(vm, &value.to_string());
    Ok(None)
}

/// `System.Console.WriteLine(long)`: write an `int64` in decimal.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int64`.
pub fn console_write_line_int64(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int64(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_line_text(vm, &value.to_string());
    Ok(None)
}

/// `System.Console.WriteLine(uint)`: write a `uint32` in decimal -- UNSIGNED, the full
/// magnitude with no sign. A `uint` rides the evaluation stack as an `int32` whose bits ARE
/// the unsigned value, so it is reinterpreted (`as u32`) before formatting.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int32`.
pub fn console_write_line_uint32(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_line_text(vm, &(value as u32).to_string());
    Ok(None)
}

/// `System.Console.WriteLine(ulong)`: write a `uint64` in decimal -- UNSIGNED. A `ulong` rides
/// the stack as an `int64` whose bits ARE the unsigned value (reinterpreted `as u64`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int64`.
pub fn console_write_line_uint64(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int64(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_line_text(vm, &(value as u64).to_string());
    Ok(None)
}

/// `System.Console.WriteLine(bool)`: write `True` or `False`. A `bool` is an
/// `int32` on the evaluation stack.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int32`.
pub fn console_write_line_bool(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_line_text(vm, if value != 0 { "True" } else { "False" });
    Ok(None)
}

/// `System.Console.WriteLine(char)`: write a single UTF-16 code unit. A `char` is
/// an `int32` on the evaluation stack.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int32`.
pub fn console_write_line_char(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    vm.write(&[value as u16]);
    write_console_new_line(vm);
    Ok(None)
}

/// `System.Console.Write(string)`: write the string's characters, no terminator.
/// `Write(null)` writes nothing.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a string or null reference.
pub fn console_write(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    match args.first() {
        Some(Value::Object(reference)) => {
            let chars: Vec<u16> = vm
                .heap()
                .as_string(*reference)
                .ok_or(Trap::TypeMismatch(Opcode::Call))?
                .to_vec();
            vm.write(&chars);
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err(Trap::TypeMismatch(Opcode::Call)),
    }
    Ok(None)
}

/// `System.Diagnostics.DefaultTraceListener` debug sink: write a string's characters to
/// the runtime DEBUG channel (the host renders it to STDERR), no terminator. The single
/// argument is a string or null reference; null writes nothing. This is the
/// `[RuntimeProvided]` primitive the managed `DefaultTraceListener` calls -- the
/// "debug channel" a developer sees from a bare `Debug.WriteLine` with no listener config,
/// conceptually distinct from `Console.Out`.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a string or null reference.
pub fn debug_write(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    match args.first() {
        Some(Value::Object(reference)) => {
            let chars: Vec<u16> = vm
                .heap()
                .as_string(*reference)
                .ok_or(Trap::TypeMismatch(Opcode::Call))?
                .to_vec();
            vm.debug_write(&chars);
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err(Trap::TypeMismatch(Opcode::Call)),
    }
    Ok(None)
}

/// `System.Console.Write(int)`: write an `int32` in decimal, no terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int32`.
pub fn console_write_int32(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_text(vm, &value.to_string());
    Ok(None)
}

/// `System.Console.Write(long)`: write an `int64` in decimal, no terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int64`.
pub fn console_write_int64(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int64(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_text(vm, &value.to_string());
    Ok(None)
}

/// `System.Console.Write(uint)`: write a `uint32` in decimal -- UNSIGNED (the `int32`
/// stack slot's bits reinterpreted), no terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int32`.
pub fn console_write_uint32(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_text(vm, &(value as u32).to_string());
    Ok(None)
}

/// `System.Console.Write(ulong)`: write a `uint64` in decimal -- UNSIGNED (the `int64`
/// stack slot's bits reinterpreted), no terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int64`.
pub fn console_write_uint64(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int64(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_text(vm, &(value as u64).to_string());
    Ok(None)
}

/// `System.Console.Write(bool)`: write `True` or `False`, no terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int32`.
pub fn console_write_bool(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_text(vm, if value != 0 { "True" } else { "False" });
    Ok(None)
}

/// `System.Console.Write(char)`: write a single UTF-16 code unit, no terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an `int32`.
pub fn console_write_char(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    vm.write(&[value as u16]);
    Ok(None)
}

/// Formats an `f64` as .NET's `double.ToString()` does: shortest round-trippable digits
/// (Rust matches .NET here), in fixed-point while the decimal exponent is in (-5, 17)
/// and .NET's scientific shape outside it, with `Infinity` / `-Infinity` / `NaN`
/// spelled out. The thresholds are oracle-verified: 1e16 and 12345678901234567.0
/// (exponent 16) print fixed, 1e17 prints `1E+17`, 0.0001 fixed, 0.00001 `1E-05`.
#[cfg(feature = "float")]
fn format_double(value: f64) -> String {
    if value.is_infinite() {
        return String::from(if value < 0.0 { "-Infinity" } else { "Infinity" });
    }
    apply_g_notation(value.to_string(), format!("{value:e}"), 17)
}

/// Formats an `f32` as .NET's `Single.ToString()` does: the shortest round-trippable text
/// for a finite value (Rust's `f32` formatter chooses the same fewest digits .NET does),
/// fixed-point while the decimal exponent is in (-5, 9) and scientific outside it
/// (oracle-verified: 400000000f and 123456792f -- rendered "123456790" -- print fixed,
/// 1000000000f prints `1E+09`), and `Infinity` / `-Infinity` / `NaN` for the specials.
/// The f32 path is what makes a Single render to its own (shorter) digits rather than
/// the f64-widened decimal -- e.g. `0.1f` is "0.1", and a single-precision sum like
/// `0.1f + 0.2f` is "0.3", where the double is "0.30000000000000004".
#[cfg(feature = "float")]
fn format_single(value: f32) -> String {
    if value.is_infinite() {
        return String::from(if value < 0.0 { "-Infinity" } else { "Infinity" });
    }
    apply_g_notation(value.to_string(), format!("{value:e}"), 9)
}

/// Chooses .NET's default-`ToString` notation for a finite float already rendered two
/// ways by the shortest-round-trip formatter: `fixed` (Rust `Display`, never scientific)
/// and `scientific` (Rust `LowerExp`, `d.ddde<exp>`). Fixed-point iff the scientific-form
/// exponent is greater than -5 and less than the type's round-trip digit budget (17 for a
/// double, 9 for a single -- the empirical .NET switch points); otherwise .NET's
/// scientific shape `d.dddE{+,-}NN` with the exponent zero-padded to at least two digits.
/// `NaN` carries no `e`, so it falls through to the `Display` spelling, which already
/// matches .NET's.
#[cfg(feature = "float")]
fn apply_g_notation(fixed: String, scientific: String, precision: i32) -> String {
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return fixed;
    };
    let Ok(exponent) = exponent.parse::<i32>() else {
        return fixed;
    };
    if exponent > -5 && exponent < precision {
        return fixed;
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}E{sign}{:02}", exponent.abs())
}

/// `System.Console.WriteLine(double)`: write a double, then a line terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a floating-point value.
#[cfg(feature = "float")]
pub fn console_write_line_double(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Float(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_line_text(vm, &format_double(value));
    Ok(None)
}

/// `System.Console.Write(double)`: write a double, no terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a floating-point value.
#[cfg(feature = "float")]
pub fn console_write_double(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Float(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_text(vm, &format_double(value));
    Ok(None)
}

/// `System.Console.WriteLine(float)`: write a single, then a line terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a single-precision value.
#[cfg(feature = "float")]
pub fn console_write_line_single(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Single(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_line_text(vm, &format_single(value));
    Ok(None)
}

/// `System.Console.Write(float)`: write a single, no terminator.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a single-precision value.
#[cfg(feature = "float")]
pub fn console_write_single(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Single(value)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    write_text(vm, &format_single(value));
    Ok(None)
}

/// The UTF-16 characters of a string-or-null argument; a null or missing argument
/// is the empty string.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is some non-string value.
fn string_arg_chars(vm: &Vm, arg: Option<&Value>) -> Result<Vec<u16>, Trap> {
    match arg {
        Some(Value::Object(reference)) => Ok(vm
            .heap()
            .as_string(*reference)
            .ok_or(Trap::TypeMismatch(Opcode::Call))?
            .to_vec()),
        Some(Value::Null) | None => Ok(Vec::new()),
        Some(_) => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// The UTF-16 characters of a string-or-null argument, borrowed where the string tier stores them;
/// a null or missing argument is the empty string.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is some non-string value.
fn string_arg_units<'a>(vm: &'a Vm, arg: Option<&Value>) -> Result<Cow<'a, [u16]>, Trap> {
    match arg {
        Some(Value::Object(reference)) => vm.heap().as_string(*reference).ok_or(Trap::TypeMismatch(Opcode::Call)),
        Some(Value::Null) | None => Ok(Cow::Borrowed(&[])),
        Some(_) => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// The string a string-or-null argument names; `None` for a null or missing argument, which joins
/// as the empty string.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is some non-string value.
fn string_part(vm: &Vm, arg: Option<&Value>) -> Result<Option<ObjectRef>, Trap> {
    match arg {
        Some(&Value::Object(reference)) if vm.heap().is_string(reference) => Ok(Some(reference)),
        Some(Value::Null) | None => Ok(None),
        Some(_) => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// A new string of the strings `parts` joined in order, `None` standing for the empty string, as
/// [`crate::object::Heap::try_alloc_joined`] makes it: no part is copied anywhere else on the way.
///
/// # Errors
/// [`Trap::OutOfMemory`] when the heap cannot hold the string, as [`alloc_str`] answers.
fn new_joined(vm: &mut Vm, parts: &[Option<ObjectRef>]) -> Result<Value, Trap> {
    vm.heap_mut().try_alloc_joined(parts).map(Value::Object).ok_or(Trap::OutOfMemory)
}

/// `System.String.Concat(string, string)`: concatenate two strings into a new one
/// (a null argument is the empty string), returning the new string reference.
///
/// # Errors
/// [`Trap::TypeMismatch`] if either argument is a non-string value; [`Trap::OutOfMemory`] when the
/// heap cannot hold the new string.
pub fn string_concat(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let parts = [string_part(vm, args.first())?, string_part(vm, args.get(1))?];
    new_joined(vm, &parts).map(Some)
}

/// `String.Intern(str)` (via the corlib's null-checked wrapper): the canonical interned string for
/// the argument's content -- allocated into the intern pool on first sight, so every `Intern` (and
/// `ldstr`) of the same characters returns the SAME object. The managed wrapper guards null.
pub fn string_intern(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let chars = string_arg_chars(vm, args.first())?;
    let reference = vm.heap_mut().intern_string(&chars)?;
    Ok(Some(Value::Object(reference)))
}

/// `String.IsInterned(str)` (via the corlib's null-checked wrapper): the interned string equal to
/// the argument's content if one is ALREADY in the pool, else `null` -- a query that never
/// allocates or adds (unlike [`string_intern`]).
pub fn string_is_interned(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let chars = string_arg_chars(vm, args.first())?;
    match vm.heap().interned(&chars) {
        Some(reference) => Ok(Some(Value::Object(reference))),
        None => Ok(Some(Value::Null)),
    }
}

/// `System.String.get_Length` (the `Length` property): the number of UTF-16 code
/// units. The string is the implicit `this`, the only argument.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a string.
pub fn string_get_length(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(Value::Object(reference)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let length = vm
        .heap()
        .as_string(*reference)
        .ok_or(Trap::TypeMismatch(Opcode::Call))?
        .len();
    Ok(Some(Value::Int32(
        i32::try_from(length).unwrap_or(i32::MAX),
    )))
}

/// The UTF-16 characters of a string argument, or `None` for a null reference --
/// kept distinct from the empty string so equality is correct.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is some non-string value.
fn string_opt(vm: &Vm, arg: Option<&Value>) -> Result<Option<Vec<u16>>, Trap> {
    match arg {
        Some(Value::Object(reference)) => Ok(Some(
            vm.heap()
                .as_string(*reference)
                .ok_or(Trap::TypeMismatch(Opcode::Call))?
                .to_vec(),
        )),
        Some(Value::Null) | None => Ok(None),
        Some(_) => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// `System.String.op_Equality(string, string)`: ordinal equality as a `bool` (an
/// `int32` 0/1). Two nulls are equal; a null and a string are not.
///
/// # Errors
/// [`Trap::TypeMismatch`] if either argument is a non-string value.
pub fn string_equals(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let left = string_opt(vm, args.first())?;
    let right = string_opt(vm, args.get(1))?;
    Ok(Some(Value::Int32(i32::from(left == right))))
}

/// `System.String.get_Chars(int)` (the indexer `s[i]`): the UTF-16 code unit at
/// `index`, as the `int32` a `char` is on the stack. The string is `this`, the
/// index the second argument.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a string or the index not an
/// `int32`; [`Trap::ArgumentOutOfRange`] if the index is out of bounds.
pub fn string_get_chars(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(Value::Object(reference)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(index)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let chars = vm
        .heap()
        .as_string(*reference)
        .ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let unit = usize::try_from(index)
        .ok()
        .and_then(|index| chars.get(index))
        .ok_or(Trap::IndexOutOfRange(index))?;
    Ok(Some(Value::Int32(i32::from(*unit))))
}

/// `System.String.op_Inequality(string, string)`: ordinal inequality as a `bool`.
///
/// # Errors
/// [`Trap::TypeMismatch`] if either argument is a non-string value.
pub fn string_not_equals(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let left = string_opt(vm, args.first())?;
    let right = string_opt(vm, args.get(1))?;
    Ok(Some(Value::Int32(i32::from(left != right))))
}

/// `System.String.IsNullOrEmpty(string)`: true for a null or zero-length string.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is a non-string value.
pub fn string_is_null_or_empty(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = string_opt(vm, args.first())?;
    let empty = value.is_none_or(|chars| chars.is_empty());
    Ok(Some(Value::Int32(i32::from(empty))))
}

/// `System.String.Substring(int)`: the tail from `startIndex` (which may equal the
/// length, giving the empty string). The string is `this`.
///
/// # Errors
/// [`Trap::TypeMismatch`] for bad argument types; [`Trap::ArgumentOutOfRange`] if
/// `startIndex` is negative or past the end -- the `ArgumentOutOfRangeException` site, matching
/// .NET's `String.Substring` (its out-of-range exception is `ArgumentOutOfRangeException`, not
/// the array indexer's `IndexOutOfRangeException`).
pub fn string_substring(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let chars = string_arg_units(vm, args.first())?;
    let Some(&Value::Int32(start)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let start = usize::try_from(start)
        .ok()
        .filter(|&start| start <= chars.len())
        .ok_or(Trap::ArgumentOutOfRange(0))?;
    let tail = units_vec(chars.len() - start, chars[start..].iter().copied())?;
    drop(chars);
    new_string_of(vm, tail).map(Some)
}

/// `System.String.Substring(int, int)`: `length` units from `startIndex`.
///
/// # Errors
/// [`Trap::TypeMismatch`] for bad argument types; [`Trap::ArgumentOutOfRange`] if the range
/// falls outside the string (the `ArgumentOutOfRangeException` site, as in .NET).
pub fn string_substring_len(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let chars = string_arg_units(vm, args.first())?;
    let Some(&Value::Int32(start)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(length)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let start = usize::try_from(start).map_err(|_| Trap::ArgumentOutOfRange(0))?;
    let count = usize::try_from(length).map_err(|_| Trap::ArgumentOutOfRange(1))?;
    let end = start
        .checked_add(count)
        .filter(|&end| end <= chars.len())
        .ok_or(Trap::ArgumentOutOfRange(1))?;
    let part = units_vec(count, chars[start..end].iter().copied())?;
    drop(chars);
    new_string_of(vm, part).map(Some)
}

/// `System.String.CreateFromChars(char[] chars, int start, int len)`: a new string of the `len`
/// code units of `chars` starting at `start`. This is the ONE runtime seam the managed
/// `System.Text.StringBuilder` materializes its `char[] _chars` buffer through (its `ToString`,
/// `ToString(start, len)`, and the substring paths) -- so the whole builder is ordinary managed C#
/// over a `char[]`, with only this code-unit-range-to-String copy provided by the runtime (the AOT
/// twin lowers it to `lamella_string_substring`). A `char[]` element is a `Value::Int32` holding a
/// UTF-16 code unit (see `string_to_char_array`).
///
/// # Errors
/// [`Trap::NullReference`] on a null array; [`Trap::TypeMismatch`] for a non-array / non-int
/// argument; [`Trap::ArgumentOutOfRange`] if the `[start, start + len)` range is outside the array.
pub fn string_create_from_chars(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let reference = match args.first() {
        Some(&Value::Object(reference)) => reference,
        Some(&Value::Null) => return Err(Trap::NullReference),
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let Some(&Value::Int32(start)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(len)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let start = usize::try_from(start).map_err(|_| Trap::ArgumentOutOfRange(1))?;
    let len = usize::try_from(len).map_err(|_| Trap::ArgumentOutOfRange(2))?;
    let units = match vm.heap().try_array_utf16_units(reference, start, len) {
        Some(Some(units)) => units,
        Some(None) => return Err(Trap::OutOfMemory),
        None if vm.heap().array_element_type(reference).is_none() => {
            return Err(Trap::TypeMismatch(Opcode::Call));
        }
        None => return Err(Trap::ArgumentOutOfRange(2)),
    };
    new_string_of(vm, units).map(Some)
}

/// Offset from a string's logical native address to its first UTF-16 code unit.
/// Native conversions already name that unit, so no object-header adjustment is needed.
pub fn runtime_helpers_offset_to_string_data(
    _vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(0)))
}

/// `System.String.GetPinnableReference()`: the managed pointer to the string's first UTF-16
/// code unit -- what modern C# `fixed (char* p = s)` lowers to and pins. The pointer is
/// symbolic ([`Location::StringChar`]): `conv.u` keeps it, pointer arithmetic walks its byte
/// offset, and `ldind.u2` reads code units (an empty string's pointer reads the U+0000
/// terminator, per the .NET contract).
///
/// # Errors
/// [`Trap::NullReference`] on a null receiver; [`Trap::TypeMismatch`] if the receiver is
/// not a string.
pub fn string_get_pinnable_reference(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let reference = match args.first() {
        Some(&Value::Object(reference)) => reference,
        Some(&Value::Null) => return Err(Trap::NullReference),
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    if !vm.heap().is_string(reference) {
        return Err(Trap::TypeMismatch(Opcode::Call));
    }
    Ok(Some(Value::ByRef(Location::StringChar {
        string: reference,
        byte_offset: 0,
    })))
}

/// `System.String..ctor(char*)` -- an identity anchor: `newobj` on this constructor is
/// routed by the interpreter through its frames-aware string materialization (the char*
/// may name another frame's stackalloc buffer, which an intrinsic cannot reach), so this
/// body never runs on that path; a direct `call` to a String constructor does not occur
/// in the CIL csc or lcsc emit.
///
/// # Errors
/// Always [`Trap::Unsupported`] (see above).
pub fn string_ctor_char_ptr(
    _vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Err(Trap::Unsupported(Opcode::Newobj))
}

/// `System.String..ctor(char*, int, int)` -- an identity anchor exactly like
/// [`string_ctor_char_ptr`]; the interpreter's `newobj` routing supplies the behavior.
///
/// # Errors
/// Always [`Trap::Unsupported`] (see above).
pub fn string_ctor_char_ptr_range(
    _vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Err(Trap::Unsupported(Opcode::Newobj))
}

/// `System.String..ctor(char[])` -- an identity anchor like [`string_ctor_char_ptr`], routed by
/// the interpreter's `newobj`.
///
/// The three SAFE String constructors the standard specifies are anchored the same way the two
/// unsafe ones are, for one reason: a constructor cannot return an object other than the one being
/// constructed, so a string built from its arguments has to be produced by the instruction rather
/// than by a body. That is what the runtime does for these on every implementation.
///
/// # Errors
/// Always [`Trap::Unsupported`] (see above).
pub fn string_ctor_char_array(
    _vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Err(Trap::Unsupported(Opcode::Newobj))
}

/// `System.String..ctor(char[], int, int)` -- an identity anchor exactly like
/// [`string_ctor_char_array`].
///
/// # Errors
/// Always [`Trap::Unsupported`] (see above).
pub fn string_ctor_char_array_range(
    _vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Err(Trap::Unsupported(Opcode::Newobj))
}

/// `System.String..ctor(char, int)` -- an identity anchor exactly like
/// [`string_ctor_char_array`]: `count` repetitions of one code unit.
///
/// # Errors
/// Always [`Trap::Unsupported`] (see above).
pub fn string_ctor_char_repeat(
    _vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Err(Trap::Unsupported(Opcode::Newobj))
}

/// `System.String.Concat(string, string, string)`: join three strings into a new
/// one (a null argument is the empty string).
///
/// # Errors
/// [`Trap::TypeMismatch`] if any argument is a non-string value.
pub fn string_concat3(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let parts = [string_part(vm, args.first())?, string_part(vm, args.get(1))?, string_part(vm, args.get(2))?];
    new_joined(vm, &parts).map(Some)
}

/// The host clock seam: the current time as 100-nanosecond ticks since the .NET epoch
/// (0001-01-01 00:00:00), read from the [`Vm`]. Backs the managed `DateTime.Now` /
/// `DateTime.UtcNow` (which wrap it in `new DateTime(ticks)`). The interpreter core is
/// no_std and keeps no clock of its own -- the embedder sets the value via
/// [`Vm::set_now_ticks`] (the host from `std::time`, a device from its RTC), defaulting
/// to 0 (the epoch). There is no timezone model, so `Now` and `UtcNow` report the same
/// UTC-based ticks.
///
/// # Errors
/// Never; the signature matches the intrinsic ABI (it takes no arguments).
pub fn datetime_now_ticks(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int64(vm.now_ticks())))
}

/// `Lamella.Runtime.Clock.SetTicks(long ticks)`: installs the wall clock to `ticks` (100 ns since
/// the .NET epoch), ANCHORED to the current monotonic reading so it then advances -- the corlib
/// write-side twin of `DateTime.NowTicks`, the sink a synced `SystemClock` (SNTP/NTS) writes, the
/// same [`Vm::set_now_ticks`] a device does from its RTC.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a 64-bit integer.
pub fn clock_set_ticks(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int64(ticks)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    vm.set_now_ticks(ticks);
    Ok(None)
}

/// `Lamella.Runtime.Clock.WallClockChanged(long utcTicks, bool isSet)`: tells the embedder's
/// wall-clock sink ([`Vm::set_wall_clock_sink`]) what the managed clock was just set to --
/// `Some(utcTicks)`, or `None` when the clock returned to never-set.
///
/// The managed `SetTicks` calls this after writing its own state, so every set reaches the sink,
/// whoever made it: the embedder's [`crate::set_wall_clock`], an RTC read at boot, or a managed
/// time sync.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the arguments are not a 64-bit integer and a boolean.
pub fn clock_wall_changed(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (Some(&Value::Int64(ticks)), Some(&Value::Int32(is_set))) = (args.first(), args.get(1))
    else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    vm.notify_wall_clock_sink((is_set != 0).then_some(ticks));
    Ok(None)
}

/// `Lamella.Runtime.Clock.MonotonicMilliseconds()` -> milliseconds from an arbitrary origin that
/// only ever increases, or `0` where the embedder installed no clock.
///
/// THE ONLY RUNTIME SEAM THE WALL CLOCK HAS LEFT. Setting, reading and the anchoring arithmetic are
/// managed code in `Lamella.Runtime.Clock`; this answers the one question managed code cannot,
/// because the interpreter core is `no_std` and the counter belongs to the embedder -- a host's
/// `std::time`, a board's timer peripheral. Both tiers compile the same managed body over this, so
/// an interpreted program and an ahead-of-time compiled one cannot disagree about a date.
///
/// `0` for "no clock" rather than an error: it is the value that makes the elapsed term vanish, so
/// a never-set clock answers the epoch exactly and a set one answers the instant it was set. A
/// frozen reading is the documented degradation for a board with no timer.
///
/// # Errors
/// Never; the signature matches the intrinsic ABI (it takes no arguments).
pub fn clock_monotonic_millis(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let millis = vm.now_millis().unwrap_or(0);
    Ok(Some(Value::Int64(i64::try_from(millis).unwrap_or(i64::MAX))))
}

/// `Lamella.Runtime.Clock.IsSet()` -> `1` if the wall clock has been set (RTC / seed / sync), else
/// `0` (never set -> reading the epoch). The adaptive TLS clock policy keys on this (full
/// cert-date validation when set, leap-of-faith only when unset).
pub fn clock_is_set(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from(vm.clock_is_set()))))
}

/// The BCL surface beyond the ECMA-335 Kernel Profile: the NETMFv4_4 profile's, and the
/// text, collections and float capabilities'. Compiled when ANY of those is selected, so a
/// Kernel-only build omits it entirely and a capability-only build still gets its own share;
/// every intrinsic inside carries its own single-feature gate. Its public intrinsics are
/// re-exported below so `crate::intrinsics::*` paths are unchanged.
#[cfg(any(
    feature = "NETMFv4_4",
    feature = "text",
    feature = "collections",
    feature = "float"
))]
mod extended {
    use super::{new_joined, new_string_of, string_arg_chars, string_arg_units, string_part, string_ref, units_vec};
    use crate::interp::Vm;
    use crate::module::Module;
    use crate::object::{Object, ObjectRef};
    use crate::trap::Trap;
    use crate::value::Value;
    use alloc::vec::Vec;
    use lamella_cil::Opcode;

    /// `-1` for no match, else the index as an `int32` -- the .NET convention for the
    /// `IndexOf` family.
    fn match_index(index: Option<usize>) -> Value {
        Value::Int32(
            index
                .and_then(|index| i32::try_from(index).ok())
                .unwrap_or(-1),
        )
    }

    /// The index of the first ordinal occurrence of `needle` in `haystack`. The empty
    /// needle matches at 0, as .NET's ordinal search does.
    fn find_subsequence(haystack: &[u16], needle: &[u16]) -> Option<usize> {
        if needle.is_empty() {
            return Some(0);
        }
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// ASCII upper-casing of one UTF-16 code unit (`a..z` -> `A..Z`); others are unchanged.
    /// Full Unicode/culture casing is a later refinement.
    fn ascii_upper(unit: u16) -> u16 {
        if (b'a' as u16..=b'z' as u16).contains(&unit) {
            unit - 32
        } else {
            unit
        }
    }

    /// ASCII lower-casing of one UTF-16 code unit (`A..Z` -> `a..z`); others are unchanged.
    fn ascii_lower(unit: u16) -> u16 {
        if (b'A' as u16..=b'Z' as u16).contains(&unit) {
            unit + 32
        } else {
            unit
        }
    }

    /// Whether a UTF-16 code unit is one of the ASCII whitespace characters `Trim` removes
    /// (space, tab, LF, VT, FF, CR). Unicode whitespace is a later refinement.
    fn is_ascii_space(unit: u16) -> bool {
        matches!(unit, 0x20 | 0x09 | 0x0A | 0x0B | 0x0C | 0x0D)
    }

    #[cfg(feature = "text")]
    /// `System.String.IndexOf(char)`: the index of the first occurrence of a code unit, or
    /// `-1`. The string is `this`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not a string or the argument not a char.
    pub fn string_index_of_char(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_chars(vm, args.first())?;
        let Some(&Value::Int32(target)) = args.get(1) else {
            return Err(Trap::TypeMismatch(Opcode::Call));
        };
        let target = target as u16;
        Ok(Some(match_index(chars.iter().position(|&c| c == target))))
    }

    #[cfg(feature = "text")]
    /// `System.String.IndexOf(string)`: the index of the first ordinal occurrence of a
    /// substring, or `-1`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if a receiver/argument is a non-string value.
    pub fn string_index_of_string(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_chars(vm, args.first())?;
        let needle = string_arg_chars(vm, args.get(1))?;
        Ok(Some(match_index(find_subsequence(&chars, &needle))))
    }

    #[cfg(feature = "text")]
    /// `System.String.LastIndexOf(char)`: the index of the last occurrence, or `-1`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not a string or the argument not a char.
    pub fn string_last_index_of_char(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_chars(vm, args.first())?;
        let Some(&Value::Int32(target)) = args.get(1) else {
            return Err(Trap::TypeMismatch(Opcode::Call));
        };
        let target = target as u16;
        Ok(Some(match_index(chars.iter().rposition(|&c| c == target))))
    }

    #[cfg(feature = "text")]
    /// `System.String.StartsWith(string)` (ordinal): does the string begin with `value`?
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if a receiver/argument is a non-string value.
    pub fn string_starts_with(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_chars(vm, args.first())?;
        let value = string_arg_chars(vm, args.get(1))?;
        Ok(Some(Value::Int32(i32::from(chars.starts_with(&value)))))
    }

    #[cfg(feature = "text")]
    /// `System.String.EndsWith(string)` (ordinal): does the string end with `value`?
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if a receiver/argument is a non-string value.
    pub fn string_ends_with(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_chars(vm, args.first())?;
        let value = string_arg_chars(vm, args.get(1))?;
        Ok(Some(Value::Int32(i32::from(chars.ends_with(&value)))))
    }

    #[cfg(feature = "text")]
    /// `System.String.Contains(string)` (ordinal): does the string contain `value`?
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if a receiver/argument is a non-string value.
    pub fn string_contains(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_chars(vm, args.first())?;
        let value = string_arg_chars(vm, args.get(1))?;
        Ok(Some(Value::Int32(i32::from(
            find_subsequence(&chars, &value).is_some(),
        ))))
    }

    #[cfg(feature = "text")]
    /// `System.String.ToUpper()`: an ASCII upper-cased copy.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not a string.
    pub fn string_to_upper(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let upper = units_vec(chars.len(), chars.iter().map(|&unit| ascii_upper(unit)))?;
        drop(chars);
        new_string_of(vm, upper).map(Some)
    }

    #[cfg(feature = "text")]
    /// `System.String.ToLower()`: an ASCII lower-cased copy.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not a string.
    pub fn string_to_lower(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let lower = units_vec(chars.len(), chars.iter().map(|&unit| ascii_lower(unit)))?;
        drop(chars);
        new_string_of(vm, lower).map(Some)
    }

    #[cfg(feature = "text")]
    /// `System.String.Trim()`: a copy with leading and trailing ASCII whitespace removed.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not a string.
    pub fn string_trim(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let trimmed: &[u16] = match chars.iter().position(|&c| !is_ascii_space(c)) {
            Some(start) => {
                let end = chars
                    .iter()
                    .rposition(|&c| !is_ascii_space(c))
                    .unwrap_or(start);
                &chars[start..=end]
            }
            None => &[],
        };
        let trimmed = units_vec(trimmed.len(), trimmed.iter().copied())?;
        drop(chars);
        new_string_of(vm, trimmed).map(Some)
    }

    #[cfg(feature = "text")]
    /// `System.String.Replace(char, char)`: every `from` replaced by `to`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for bad argument types.
    pub fn string_replace_char(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let Some(&Value::Int32(from)) = args.get(1) else {
            return Err(Trap::TypeMismatch(Opcode::Call));
        };
        let Some(&Value::Int32(to)) = args.get(2) else {
            return Err(Trap::TypeMismatch(Opcode::Call));
        };
        let (from, to) = (from as u16, to as u16);
        let replaced = units_vec(chars.len(), chars.iter().map(|&unit| if unit == from { to } else { unit }))?;
        drop(chars);
        new_string_of(vm, replaced).map(Some)
    }

    #[cfg(feature = "text")]
    /// `System.String.Replace(string, string)`: every non-overlapping ordinal occurrence of
    /// `old` replaced by `new`. An empty `old` leaves the string unchanged (.NET throws
    /// `ArgumentException`; the interpreter returns the original rather than trapping).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if a receiver/argument is a non-string value.
    pub fn string_replace_string(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let old = string_arg_units(vm, args.get(1))?;
        let new = string_arg_units(vm, args.get(2))?;
        let mut count = 0usize;
        let mut index = 0;
        while !old.is_empty() && index < chars.len() {
            if chars[index..].starts_with(&old) {
                count += 1;
                index += old.len();
            } else {
                index += 1;
            }
        }
        let mut replaced = units_vec(chars.len() - count * old.len() + count * new.len(), core::iter::empty())?;
        let mut index = 0;
        while index < chars.len() {
            if !old.is_empty() && chars[index..].starts_with(&old) {
                replaced.extend_from_slice(&new);
                index += old.len();
            } else {
                replaced.push(chars[index]);
                index += 1;
            }
        }
        drop((chars, old, new));
        new_string_of(vm, replaced).map(Some)
    }

    /// The single `int32` argument of a numeric intrinsic.
    fn arg_int32(args: &[Value]) -> Result<i32, Trap> {
        match args.first() {
            Some(&Value::Int32(value)) => Ok(value),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    /// The single `int64` argument of a numeric intrinsic.
    fn arg_int64(args: &[Value]) -> Result<i64, Trap> {
        match args.first() {
            Some(&Value::Int64(value)) => Ok(value),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    /// The two `int32` arguments of a binary numeric intrinsic.
    fn two_int32(args: &[Value]) -> Result<(i32, i32), Trap> {
        match (args.first(), args.get(1)) {
            (Some(&Value::Int32(left)), Some(&Value::Int32(right))) => Ok((left, right)),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    /// The two `int64` arguments of a binary numeric intrinsic.
    fn two_int64(args: &[Value]) -> Result<(i64, i64), Trap> {
        match (args.first(), args.get(1)) {
            (Some(&Value::Int64(left)), Some(&Value::Int64(right))) => Ok((left, right)),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Math.Abs(int)`: the absolute value; throws `OverflowException` for
    /// `int.MinValue`, whose magnitude is unrepresentable (matching .NET).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-int argument; [`Trap::Overflow`] for `int.MinValue`.
    pub fn math_abs_int32(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        arg_int32(args)?
            .checked_abs()
            .map(|abs| Some(Value::Int32(abs)))
            .ok_or(Trap::Overflow)
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Math.Abs(long)`: the absolute value; `OverflowException` for `long.MinValue`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-long argument; [`Trap::Overflow`] for `long.MinValue`.
    pub fn math_abs_int64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        arg_int64(args)?
            .checked_abs()
            .map(|abs| Some(Value::Int64(abs)))
            .ok_or(Trap::Overflow)
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Math.Max(int, int)`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for non-int arguments.
    pub fn math_max_int32(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (left, right) = two_int32(args)?;
        Ok(Some(Value::Int32(left.max(right))))
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Math.Min(int, int)`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for non-int arguments.
    pub fn math_min_int32(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (left, right) = two_int32(args)?;
        Ok(Some(Value::Int32(left.min(right))))
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Math.Max(long, long)`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for non-long arguments.
    pub fn math_max_int64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (left, right) = two_int64(args)?;
        Ok(Some(Value::Int64(left.max(right))))
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Math.Min(long, long)`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for non-long arguments.
    pub fn math_min_int64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (left, right) = two_int64(args)?;
        Ok(Some(Value::Int64(left.min(right))))
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Math.Sign(int)`: -1, 0, or 1.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-int argument.
    pub fn math_sign_int32(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Int32(arg_int32(args)?.signum())))
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Math.Sign(long)`: -1, 0, or 1 (returned as an `int`).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-long argument.
    pub fn math_sign_int64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Int32(arg_int64(args)?.signum() as i32)))
    }

    /// The single `f64` argument of a `Math` intrinsic.
    #[cfg(feature = "float")]
    fn arg_f64(args: &[Value]) -> Result<f64, Trap> {
        match args.first() {
            Some(&Value::Float(value)) => Ok(value),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    /// The two `f64` arguments of a binary `Math` intrinsic.
    #[cfg(feature = "float")]
    fn two_f64(args: &[Value]) -> Result<(f64, f64), Trap> {
        match (args.first(), args.get(1)) {
            (Some(&Value::Float(left)), Some(&Value::Float(right))) => Ok((left, right)),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    /// `System.Math.Abs(double)`: the magnitude, by clearing the sign bit (no libm needed).
    /// NaN stays NaN; -0.0 becomes +0.0 -- matching .NET.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "float")]
    pub fn math_abs_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let bits = arg_f64(args)?.to_bits() & 0x7FFF_FFFF_FFFF_FFFF;
        Ok(Some(Value::Float(f64::from_bits(bits))))
    }

    /// `System.Math.Max(double, double)` propagates NaN and orders +0 above -0.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for non-double arguments.
    #[cfg(feature = "float")]
    pub fn math_max_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (left, right) = two_f64(args)?;
        let result = lamella_softmath::max(left, right);
        Ok(Some(Value::Float(result)))
    }

    /// `System.Math.Min(double, double)` propagates NaN and orders -0 below +0.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for non-double arguments.
    #[cfg(feature = "float")]
    pub fn math_min_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (left, right) = two_f64(args)?;
        let result = lamella_softmath::min(left, right);
        Ok(Some(Value::Float(result)))
    }

    /// `System.Math.Sign(double)`: -1, 0, or 1 (returned as an `int`).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument; [`Trap::InvalidArgument`] for NaN.
    #[cfg(feature = "float")]
    pub fn math_sign_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let value = arg_f64(args)?;
        if value.is_nan() {
            return Err(Trap::InvalidArgument);
        }
        let sign = if value > 0.0 {
            1
        } else if value < 0.0 {
            -1
        } else {
            0
        };
        Ok(Some(Value::Int32(sign)))
    }


    /// `System.Math.Truncate(double)`: the integer part, toward zero.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "float")]
    pub fn math_truncate_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let truncated = lamella_softmath::truncate(arg_f64(args)?);
        Ok(Some(Value::Float(truncated)))
    }

    /// `System.Math.Floor(double)`: the largest integer not greater than the argument.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "float")]
    pub fn math_floor_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let floor = lamella_softmath::floor(arg_f64(args)?);
        Ok(Some(Value::Float(floor)))
    }

    /// `System.Math.Ceiling(double)`: the smallest integer not less than the argument.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "float")]
    pub fn math_ceiling_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let ceiling = lamella_softmath::ceiling(arg_f64(args)?);
        Ok(Some(Value::Float(ceiling)))
    }

    /// `System.Math.Round(double)`: round half to even (banker's rounding), matching .NET's
    /// default `MidpointRounding.ToEven`. No libm.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "float")]
    pub fn math_round_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let rounded = lamella_softmath::round_half_to_even(arg_f64(args)?);
        Ok(Some(Value::Float(rounded)))
    }

    /// `System.Convert.ToInt32(double)`: the nearest integer (round half to even, like .NET).
    ///
    /// # Errors
    /// [`Trap::Overflow`] if out of `int` range; [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "float")]
    pub fn convert_to_int32_double(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let value = arg_f64(args)?;
        if !value.is_finite() {
            return Err(Trap::Overflow);
        }
        let rounded = lamella_softmath::round_half_to_even(value);
        if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
            return Err(Trap::Overflow);
        }
        Ok(Some(Value::Int32(rounded as i32)))
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Convert.ToChar(int)`: the character with the given UTF-16 code (0..=65535).
    ///
    /// # Errors
    /// [`Trap::Overflow`] outside the code-unit range; [`Trap::TypeMismatch`] for a non-int.
    pub fn convert_to_char_int(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        match args.first() {
            Some(&Value::Int32(value)) if (0..=0xFFFF).contains(&value) => {
                Ok(Some(Value::Int32(value)))
            }
            Some(&Value::Int32(_)) => Err(Trap::Overflow),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Convert.ToByte(int)`: the byte value (0..=255).
    ///
    /// # Errors
    /// [`Trap::Overflow`] outside 0..=255; [`Trap::TypeMismatch`] for a non-int.
    pub fn convert_to_byte_int(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        match args.first() {
            Some(&Value::Int32(value)) if (0..=255).contains(&value) => {
                Ok(Some(Value::Int32(value)))
            }
            Some(&Value::Int32(_)) => Err(Trap::Overflow),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Convert.ToBoolean(int)`: false for zero, true otherwise.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-int argument.
    pub fn convert_to_boolean_int(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        match args.first() {
            Some(&Value::Int32(value)) => Ok(Some(Value::Int32(i32::from(value != 0)))),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    #[cfg(feature = "text")]
    /// `System.String.Split(char[, StringSplitOptions])`: splits on the separator character,
    /// keeping empty entries (the `StringSplitOptions` argument is not honored). Returns a
    /// `string[]`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-string receiver or non-char separator.
    pub fn string_split_char(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let separator = match args.get(1) {
            Some(&Value::Int32(code)) => code as u16,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        };
        let source = units_vec(chars.len(), chars.iter().copied())?;
        drop(chars);
        let mut parts: Vec<Value> = Vec::new();
        parts
            .try_reserve_exact(source.iter().filter(|&&unit| unit == separator).count() + 1)
            .map_err(|_| Trap::OutOfMemory)?;
        for part in source.split(|&unit| unit == separator) {
            parts.push(Value::Object(string_ref(vm, part)?));
        }
        let array = vm.heap_mut().try_alloc_array(parts).ok_or(Trap::OutOfMemory)?;
        Ok(Some(Value::Object(array)))
    }

    #[cfg(feature = "text")]
    /// `System.String.Join(string, string[])`: concatenates the array's strings with the
    /// separator between them (a null element contributes nothing).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the separator is not a string or the second argument not an array.
    pub fn string_join(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let separator = string_part(vm, args.first())?;
        let array = match args.get(1) {
            Some(&Value::Object(reference)) => reference,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        };
        let len = vm
            .heap()
            .array_len(array)
            .ok_or(Trap::TypeMismatch(Opcode::Call))?;
        let mut parts: Vec<Option<ObjectRef>> = Vec::new();
        parts.try_reserve_exact((2 * len).saturating_sub(1)).map_err(|_| Trap::OutOfMemory)?;
        for index in 0..len {
            if index > 0 {
                parts.push(separator);
            }
            if let Some(Value::Object(element)) = vm.heap().array_get(array, index) {
                parts.push(Some(element));
            }
        }
        new_joined(vm, &parts).map(Some)
    }

    /// `System.Math.Sqrt(double)`: the square root, via `libm` (IEEE correctly-rounded).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_sqrt_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::sqrt(arg_f64(args)?))))
    }

    /// `System.Math.Pow(double, double)`: base raised to the exponent, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for non-double arguments.
    #[cfg(feature = "math-transcendental")]
    pub fn math_pow_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (base, exponent) = two_f64(args)?;
        Ok(Some(Value::Float(libm::pow(base, exponent))))
    }

    /// `System.Math.Sin(double)`: the sine of an angle in radians, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_sin_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::sin(arg_f64(args)?))))
    }

    /// `System.Math.Cos(double)`: the cosine of an angle in radians, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_cos_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::cos(arg_f64(args)?))))
    }

    /// `System.Math.Tan(double)`: the tangent of an angle in radians, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_tan_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::tan(arg_f64(args)?))))
    }

    /// `System.Math.Log(double)`: the natural logarithm, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_log_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::log(arg_f64(args)?))))
    }

    /// `System.Math.Log10(double)`: the base-10 logarithm, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_log10_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::log10(arg_f64(args)?))))
    }

    /// `System.Math.Exp(double)`: e raised to the argument, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_exp_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::exp(arg_f64(args)?))))
    }

    /// `System.Math.Asin(double)`: the arc sine in radians, via `libm`. NaN when `|d| > 1`, matching .NET.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_asin_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::asin(arg_f64(args)?))))
    }

    /// `System.Math.Acos(double)`: the arc cosine in radians, via `libm`. NaN when `|d| > 1`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_acos_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::acos(arg_f64(args)?))))
    }

    /// `System.Math.Atan(double)`: the arc tangent in radians (`-pi/2..pi/2`), via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_atan_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::atan(arg_f64(args)?))))
    }

    /// `System.Math.Atan2(double y, double x)`: the angle of the vector `(x, y)`, via `libm`. The
    /// argument order is `(y, x)` -- .NET passes the y coordinate first.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_atan2_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (y, x) = two_f64(args)?;
        Ok(Some(Value::Float(libm::atan2(y, x))))
    }

    /// `System.Math.Sinh(double)`: the hyperbolic sine, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_sinh_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::sinh(arg_f64(args)?))))
    }

    /// `System.Math.Cosh(double)`: the hyperbolic cosine, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_cosh_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::cosh(arg_f64(args)?))))
    }

    /// `System.Math.Tanh(double)`: the hyperbolic tangent, via `libm`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_tanh_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Float(libm::tanh(arg_f64(args)?))))
    }

    /// `System.Math.IEEERemainder(double x, double y)`: the IEEE 754-1985 (section 5.1) remainder
    /// `x - y * round(x / y)` with round-half-to-even, via `libm::remainder`. NaN when `y` is zero.
    /// This is a DIFFERENT operation from the CIL `rem` / C# `%` operator (a truncated remainder).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_ieee_remainder_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (x, y) = two_f64(args)?;
        Ok(Some(Value::Float(libm::remainder(x, y))))
    }

    /// `System.Math.Log(double a, double newBase)`: the base-`newBase` logarithm. Applies .NET's
    /// documented special-case table before dividing -- a NaN operand returns that NaN, `newBase == 1`
    /// is NaN, and `a != 1` with `newBase` zero or +infinity is NaN; every other row falls out of
    /// `ln(a) / ln(newBase)` (a negative `a` or `newBase` yields NaN through the libm logs).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "math-transcendental")]
    pub fn math_log_base_f64(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let (a, new_base) = two_f64(args)?;
        let value = if a.is_nan() {
            a
        } else if new_base.is_nan() {
            new_base
        } else if new_base == 1.0 {
            f64::NAN
        } else if a != 1.0 && (new_base == 0.0 || new_base == f64::INFINITY) {
            f64::NAN
        } else {
            libm::log(a) / libm::log(new_base)
        };
        Ok(Some(Value::Float(value)))
    }

    /// Whether a UTF-16 code unit is an ASCII decimal digit (`0..9`).
    fn is_ascii_digit_unit(unit: u16) -> bool {
        (b'0' as u16..=b'9' as u16).contains(&unit)
    }

    /// Whether a UTF-16 code unit is an ASCII letter (`A..Z` or `a..z`).
    fn is_ascii_letter_unit(unit: u16) -> bool {
        (b'A' as u16..=b'Z' as u16).contains(&unit) || (b'a' as u16..=b'z' as u16).contains(&unit)
    }

    /// The `char` argument of a `System.Char` intrinsic, as its UTF-16 code unit (a `char`
    /// is an `int32` on the stack).
    fn arg_char(args: &[Value]) -> Result<u16, Trap> {
        Ok(arg_int32(args)? as u16)
    }

    #[cfg(feature = "text")]
    /// `System.Char.IsDigit(char)` (ASCII classification).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-char argument.
    pub fn char_is_digit(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Int32(i32::from(is_ascii_digit_unit(
            arg_char(args)?,
        )))))
    }

    #[cfg(feature = "text")]
    /// `System.Char.IsLetter(char)` (ASCII classification).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-char argument.
    pub fn char_is_letter(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Int32(i32::from(is_ascii_letter_unit(
            arg_char(args)?,
        )))))
    }

    #[cfg(feature = "text")]
    /// `System.Char.IsLetterOrDigit(char)` (ASCII classification).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-char argument.
    pub fn char_is_letter_or_digit(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let unit = arg_char(args)?;
        Ok(Some(Value::Int32(i32::from(
            is_ascii_letter_unit(unit) || is_ascii_digit_unit(unit),
        ))))
    }

    #[cfg(feature = "text")]
    /// `System.Char.IsWhiteSpace(char)` (ASCII whitespace).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-char argument.
    pub fn char_is_white_space(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Int32(i32::from(is_ascii_space(arg_char(
            args,
        )?)))))
    }

    #[cfg(feature = "text")]
    /// `System.Char.IsUpper(char)` (ASCII).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-char argument.
    pub fn char_is_upper(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let unit = arg_char(args)?;
        Ok(Some(Value::Int32(i32::from(
            (b'A' as u16..=b'Z' as u16).contains(&unit),
        ))))
    }

    #[cfg(feature = "text")]
    /// `System.Char.IsLower(char)` (ASCII).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-char argument.
    pub fn char_is_lower(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let unit = arg_char(args)?;
        Ok(Some(Value::Int32(i32::from(
            (b'a' as u16..=b'z' as u16).contains(&unit),
        ))))
    }

    #[cfg(feature = "text")]
    /// `System.Char.ToUpper(char)`: the ASCII upper-case of a code unit (as a `char`).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-char argument.
    pub fn char_to_upper(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Int32(i32::from(ascii_upper(arg_char(args)?)))))
    }

    #[cfg(feature = "text")]
    /// `System.Char.ToLower(char)`: the ASCII lower-case of a code unit (as a `char`).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-char argument.
    pub fn char_to_lower(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        Ok(Some(Value::Int32(i32::from(ascii_lower(arg_char(args)?)))))
    }

    /// The `chars` slice with leading and trailing ASCII whitespace removed.
    fn trim_ascii(chars: &[u16]) -> &[u16] {
        match chars.iter().position(|&unit| !is_ascii_space(unit)) {
            Some(start) => {
                let end = chars
                    .iter()
                    .rposition(|&unit| !is_ascii_space(unit))
                    .unwrap_or(start);
                &chars[start..=end]
            }
            None => &[],
        }
    }

    /// Parses a base-10 integer from UTF-16 chars (an `i128` accumulator): optional ASCII
    /// whitespace, an optional `+`/`-` sign, then ASCII digits. `None` for malformed input
    /// or magnitude overflow of the accumulator.
    fn parse_decimal(chars: &[u16]) -> Option<i128> {
        let body = trim_ascii(chars);
        let (negative, digits) = match body.first() {
            Some(&unit) if unit == b'-' as u16 => (true, &body[1..]),
            Some(&unit) if unit == b'+' as u16 => (false, &body[1..]),
            _ => (false, body),
        };
        if digits.is_empty() {
            return None;
        }
        let mut value: i128 = 0;
        for &unit in digits {
            if !is_ascii_digit_unit(unit) {
                return None;
            }
            value = value
                .checked_mul(10)?
                .checked_add(i128::from(unit - b'0' as u16))?;
        }
        Some(if negative { -value } else { value })
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Int32.Parse(string)`: a base-10 parse.
    ///
    /// # Errors
    /// [`Trap::InvalidArgument`] (the FormatException site) for malformed input;
    /// [`Trap::Overflow`] if the value does not fit an `int32`; [`Trap::TypeMismatch`] for a
    /// non-string argument.
    pub fn int32_parse(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_chars(vm, args.first())?;
        let value = parse_decimal(&chars).ok_or(Trap::InvalidArgument)?;
        i32::try_from(value)
            .map(|value| Some(Value::Int32(value)))
            .map_err(|_| Trap::Overflow)
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Int64.Parse(string)`: a base-10 parse.
    ///
    /// # Errors
    /// [`Trap::InvalidArgument`] for malformed input; [`Trap::Overflow`] if the value does
    /// not fit an `int64`; [`Trap::TypeMismatch`] for a non-string argument.
    pub fn int64_parse(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_chars(vm, args.first())?;
        let value = parse_decimal(&chars).ok_or(Trap::InvalidArgument)?;
        i64::try_from(value)
            .map(|value| Some(Value::Int64(value)))
            .map_err(|_| Trap::Overflow)
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Boolean.Parse(string)`: case-insensitive `True` / `False` after trimming.
    ///
    /// # Errors
    /// [`Trap::InvalidArgument`] for anything other than (trimmed, case-insensitive)
    /// `true`/`false`; [`Trap::TypeMismatch`] for a non-string argument.
    pub fn boolean_parse(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_chars(vm, args.first())?;
        let lowered: Vec<u16> = trim_ascii(&chars)
            .iter()
            .map(|&unit| ascii_lower(unit))
            .collect();
        let truthy: Vec<u16> = "true".encode_utf16().collect();
        let falsy: Vec<u16> = "false".encode_utf16().collect();
        if lowered == truthy {
            Ok(Some(Value::Int32(1)))
        } else if lowered == falsy {
            Ok(Some(Value::Int32(0)))
        } else {
            Err(Trap::InvalidArgument)
        }
    }

    /// The pad character from `args[2]` (a `char`), or a space when the one-argument
    /// overload is called.
    fn pad_char(args: &[Value]) -> Result<u16, Trap> {
        match args.get(2) {
            Some(&Value::Int32(unit)) => Ok(unit as u16),
            None => Ok(b' ' as u16),
            Some(_) => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    #[cfg(feature = "text")]
    /// `System.String.PadLeft(int [, char])`: right-justify in a field `width` wide, padding
    /// on the left; the original is returned when it is already at least that wide.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for bad argument types.
    pub fn string_pad_left(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let Some(&Value::Int32(width)) = args.get(1) else {
            return Err(Trap::TypeMismatch(Opcode::Call));
        };
        let pad = pad_char(args)?;
        let width = usize::try_from(width).unwrap_or(0);
        let padding = core::iter::repeat_n(pad, width.saturating_sub(chars.len()));
        let result = units_vec(chars.len().max(width), padding.chain(chars.iter().copied()))?;
        drop(chars);
        new_string_of(vm, result).map(Some)
    }

    #[cfg(feature = "text")]
    /// `System.String.PadRight(int [, char])`: left-justify in a field `width` wide, padding
    /// on the right.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for bad argument types.
    pub fn string_pad_right(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let Some(&Value::Int32(width)) = args.get(1) else {
            return Err(Trap::TypeMismatch(Opcode::Call));
        };
        let pad = pad_char(args)?;
        let width = usize::try_from(width).unwrap_or(0);
        let padding = core::iter::repeat_n(pad, width.saturating_sub(chars.len()));
        let result = units_vec(chars.len().max(width), chars.iter().copied().chain(padding))?;
        drop(chars);
        new_string_of(vm, result).map(Some)
    }

    #[cfg(feature = "text")]
    /// `System.String.Insert(int startIndex, string value)`: a copy with `value` inserted at
    /// `startIndex`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for bad argument types; [`Trap::ArgumentOutOfRange`] if
    /// `startIndex` is negative or past the end.
    pub fn string_insert(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let Some(&Value::Int32(index)) = args.get(1) else {
            return Err(Trap::TypeMismatch(Opcode::Call));
        };
        let value = string_arg_units(vm, args.get(2))?;
        let index = usize::try_from(index)
            .ok()
            .filter(|&index| index <= chars.len())
            .ok_or(Trap::ArgumentOutOfRange(0))?;
        let units = chars[..index].iter().chain(value.iter()).chain(chars[index..].iter()).copied();
        let out = units_vec(chars.len() + value.len(), units)?;
        drop((chars, value));
        new_string_of(vm, out).map(Some)
    }

    #[cfg(feature = "text")]
    /// `System.String.Remove(int startIndex [, int count])`: a copy with `count` units (or
    /// the tail, for the one-argument overload) removed at `startIndex`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for bad argument types; [`Trap::ArgumentOutOfRange`] if the
    /// range falls outside the string.
    pub fn string_remove(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let Some(&Value::Int32(start)) = args.get(1) else {
            return Err(Trap::TypeMismatch(Opcode::Call));
        };
        let start = usize::try_from(start)
            .ok()
            .filter(|&start| start <= chars.len())
            .ok_or(Trap::ArgumentOutOfRange(0))?;
        let end = match args.get(2) {
            Some(&Value::Int32(count)) => {
                let count = usize::try_from(count).map_err(|_| Trap::ArgumentOutOfRange(1))?;
                start
                    .checked_add(count)
                    .filter(|&end| end <= chars.len())
                    .ok_or(Trap::ArgumentOutOfRange(1))?
            }
            None => chars.len(),
            Some(_) => return Err(Trap::TypeMismatch(Opcode::Call)),
        };
        let out = units_vec(start + (chars.len() - end), chars[..start].iter().chain(chars[end..].iter()).copied())?;
        drop(chars);
        new_string_of(vm, out).map(Some)
    }

    #[cfg(feature = "text")]
    /// `System.String.ToCharArray()`: a fresh `char[]` of the string's UTF-16 code units --
    /// packed at the character width, exactly as a `newarr` `char[]` is.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not a string.
    pub fn string_to_char_array(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let chars = string_arg_units(vm, args.first())?;
        let mut bytes: Vec<u8> = Vec::new();
        bytes.try_reserve_exact(chars.len() * 2).map_err(|_| Trap::OutOfMemory)?;
        for unit in chars.iter() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        drop(chars);
        let reference = vm
            .heap_mut()
            .try_alloc_packed_from_bytes(crate::object::PrimKind::U2, bytes, 0)
            .ok_or(Trap::OutOfMemory)?;
        Ok(Some(Value::Object(reference)))
    }

    /// The `this` receiver reference (the first argument) of an instance intrinsic.
    fn receiver_ref(args: &[Value]) -> Result<ObjectRef, Trap> {
        match args.first() {
            Some(&Value::Object(reference)) => Ok(reference),
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    /// `System.BitConverter.DoubleToInt64Bits(double)`: the IEEE-754 bit pattern of the
    /// double as an `Int64`, the building block the managed `BitConverter.GetBytes(double)` /
    /// `ToDouble` use (pure managed C# cannot reinterpret a `double`'s bits without `unsafe`).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-double argument.
    #[cfg(feature = "float")]
    pub fn bitconverter_double_to_int64_bits(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let value = match args.first() {
            Some(&Value::Float(value)) => value,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        };
        Ok(Some(Value::Int64(value.to_bits() as i64)))
    }

    /// `System.BitConverter.Int64BitsToDouble(long)`: the `double` whose IEEE-754 bit
    /// pattern is `value`. The inverse of [`bitconverter_double_to_int64_bits`].
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-long argument.
    #[cfg(feature = "float")]
    pub fn bitconverter_int64_bits_to_double(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let bits = match args.first() {
            Some(&Value::Int64(bits)) => bits,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        };
        Ok(Some(Value::Float(f64::from_bits(bits as u64))))
    }

    /// `System.BitConverter.SingleToInt32Bits(float)`: the IEEE-754 bit pattern of the value
    /// as a single-precision `Int32`. The VM holds a `float` as a true `f32`, so the bits are
    /// read directly -- matching .NET's 4-byte `GetBytes(float)`.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-single argument.
    #[cfg(feature = "float")]
    pub fn bitconverter_single_to_int32_bits(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let value = match args.first() {
            Some(&Value::Single(value)) => value,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        };
        Ok(Some(Value::Int32(value.to_bits() as i32)))
    }

    /// `System.BitConverter.Int32BitsToSingle(int)`: the `float` whose single-precision
    /// IEEE-754 bit pattern is `value`. The inverse of [`bitconverter_single_to_int32_bits`].
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] for a non-int argument.
    #[cfg(feature = "float")]
    pub fn bitconverter_int32_bits_to_single(
        _vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let bits = match args.first() {
            Some(&Value::Int32(bits)) => bits,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        };
        Ok(Some(Value::Single(f32::from_bits(bits as u32))))
    }

    /// An `i32` index argument as a `usize` (a negative index is out of range).
    fn list_index(arg: Option<&Value>) -> Result<usize, Trap> {
        match arg {
            Some(&Value::Int32(index)) => {
                usize::try_from(index).map_err(|_| Trap::IndexOutOfRange(index))
            }
            _ => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    #[cfg(feature = "collections")]
    /// `System.Collections.ArrayList.Add(object)`: appends the value, returning its index.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not an array-backed list.
    pub fn list_add(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
        let value = args.get(1).cloned().unwrap_or(Value::Null);
        let this = receiver_ref(args)?;
        match vm.heap_mut().array_push(this, value) {
            Some(index) => Ok(Some(Value::Int32(index as i32))),
            None => Err(Trap::TypeMismatch(Opcode::Call)),
        }
    }

    #[cfg(feature = "collections")]
    /// `ArrayList.get_Item(int)`: the element at the index.
    ///
    /// # Errors
    /// [`Trap::IndexOutOfRange`] if out of range; [`Trap::TypeMismatch`] for a non-list receiver.
    pub fn list_get_item(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let index = list_index(args.get(1))?;
        vm.heap()
            .array_get(this, index)
            .map(Some)
            .ok_or(Trap::IndexOutOfRange(index as i32))
    }

    #[cfg(feature = "collections")]
    /// `ArrayList.set_Item(int, object)`: stores the value at the index.
    ///
    /// # Errors
    /// [`Trap::IndexOutOfRange`] if the index is out of range.
    pub fn list_set_item(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let index = list_index(args.get(1))?;
        let value = args.get(2).cloned().unwrap_or(Value::Null);
        if vm.heap_mut().array_set(this, index, value) {
            Ok(None)
        } else {
            Err(Trap::IndexOutOfRange(index as i32))
        }
    }

    #[cfg(feature = "collections")]
    /// `ArrayList.get_Count()`: the element count.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not an array-backed list.
    pub fn list_get_count(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let count = vm
            .heap()
            .array_len(this)
            .ok_or(Trap::TypeMismatch(Opcode::Call))?;
        Ok(Some(Value::Int32(count as i32)))
    }

    #[cfg(feature = "collections")]
    /// `ArrayList.Clear()`: removes every element.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not an array-backed list.
    pub fn list_clear(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        if vm.heap_mut().array_clear(this) {
            Ok(None)
        } else {
            Err(Trap::TypeMismatch(Opcode::Call))
        }
    }

    #[cfg(feature = "collections")]
    /// `ArrayList.RemoveAt(int)`: removes the element at the index.
    ///
    /// # Errors
    /// [`Trap::IndexOutOfRange`] if the index is out of range.
    pub fn list_remove_at(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let index = list_index(args.get(1))?;
        if vm.heap_mut().array_remove_at(this, index) {
            Ok(None)
        } else {
            Err(Trap::IndexOutOfRange(index as i32))
        }
    }

    #[cfg(feature = "collections")]
    /// `ArrayList.Insert(int, object)`: inserts the value before the index.
    ///
    /// # Errors
    /// [`Trap::IndexOutOfRange`] if the index is past the end.
    pub fn list_insert(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let index = list_index(args.get(1))?;
        let value = args.get(2).cloned().unwrap_or(Value::Null);
        if vm.heap_mut().array_insert(this, index, value) {
            Ok(None)
        } else {
            Err(Trap::IndexOutOfRange(index as i32))
        }
    }

    /// `Object.Equals` key semantics for a `Hashtable`: two nulls are equal; two strings by
    /// their code units; two boxed value types by their boxed value; otherwise reference
    /// identity. (Keys are scanned linearly -- no hashing yet.)
    fn value_key_equals(vm: &Vm, left: &Value, right: &Value) -> bool {
        match (left, right) {
            (Value::Null, Value::Null) => true,
            (Value::Object(a), Value::Object(b)) => {
                if a == b {
                    return true;
                }
                match (vm.heap().get(*a), vm.heap().get(*b)) {
                    (Some(Object::Str(_)), Some(Object::Str(_))) => {
                        vm.heap().as_string(*a).as_deref() == vm.heap().as_string(*b).as_deref()
                    }
                    (
                        Some(Object::Boxed { value: va, .. }),
                        Some(Object::Boxed { value: vb, .. }),
                    ) => va == vb,
                    _ => false,
                }
            }
            _ => left == right,
        }
    }

    /// The slot index of `key` in the flattened `[k, v, k, v, ...]` pair list, if present.
    fn map_find(vm: &Vm, this: ObjectRef, key: &Value) -> Option<usize> {
        let len = vm.heap().array_len(this)?;
        let mut slot = 0;
        while slot < len {
            let stored = vm.heap().array_get(this, slot).unwrap_or(Value::Null);
            if value_key_equals(vm, key, &stored) {
                return Some(slot);
            }
            slot += 2;
        }
        None
    }

    #[cfg(feature = "collections")]
    /// `System.Collections.Hashtable.Add(object key, object value)`: appends the pair. A
    /// duplicate key is not rejected (the earlier entry shadows it on lookup).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not array-backed.
    pub fn map_add(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let key = args.get(1).cloned().unwrap_or(Value::Null);
        let value = args.get(2).cloned().unwrap_or(Value::Null);
        if vm.heap_mut().array_push(this, key).is_none() {
            return Err(Trap::TypeMismatch(Opcode::Call));
        }
        vm.heap_mut().array_push(this, value);
        Ok(None)
    }

    #[cfg(feature = "collections")]
    /// `Hashtable.get_Item(object key)`: the value for `key`, or null if absent (no throw).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not array-backed.
    pub fn map_get_item(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let key = args.get(1).cloned().unwrap_or(Value::Null);
        match map_find(vm, this, &key) {
            Some(slot) => Ok(Some(
                vm.heap().array_get(this, slot + 1).unwrap_or(Value::Null),
            )),
            None => Ok(Some(Value::Null)),
        }
    }

    #[cfg(feature = "collections")]
    /// `Hashtable.set_Item(object key, object value)`: updates `key`'s value, or adds the pair.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not array-backed.
    pub fn map_set_item(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let key = args.get(1).cloned().unwrap_or(Value::Null);
        let value = args.get(2).cloned().unwrap_or(Value::Null);
        match map_find(vm, this, &key) {
            Some(slot) => {
                vm.heap_mut().array_set(this, slot + 1, value);
            }
            None => {
                vm.heap_mut().array_push(this, key);
                vm.heap_mut().array_push(this, value);
            }
        }
        Ok(None)
    }

    #[cfg(feature = "collections")]
    /// `Hashtable.get_Count()`: the number of key/value pairs.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not array-backed.
    pub fn map_get_count(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let len = vm
            .heap()
            .array_len(this)
            .ok_or(Trap::TypeMismatch(Opcode::Call))?;
        Ok(Some(Value::Int32((len / 2) as i32)))
    }

    #[cfg(feature = "collections")]
    /// `Hashtable.Contains(object key)` / `ContainsKey(object key)`: whether `key` is present.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not array-backed.
    pub fn map_contains(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let key = args.get(1).cloned().unwrap_or(Value::Null);
        let present = map_find(vm, this, &key).is_some();
        Ok(Some(Value::Int32(i32::from(present))))
    }

    #[cfg(feature = "collections")]
    /// `Hashtable.Remove(object key)`: removes `key`'s pair if present.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not array-backed.
    pub fn map_remove(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let key = args.get(1).cloned().unwrap_or(Value::Null);
        if let Some(slot) = map_find(vm, this, &key) {
            vm.heap_mut().array_remove_at(this, slot + 1);
            vm.heap_mut().array_remove_at(this, slot);
        }
        Ok(None)
    }

    #[cfg(feature = "collections")]
    /// `Stack.Push(object)` / `Queue.Enqueue(object)`: appends the value to the backing list.
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not array-backed.
    pub fn collection_push(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let value = args.get(1).cloned().unwrap_or(Value::Null);
        let this = receiver_ref(args)?;
        if vm.heap_mut().array_push(this, value).is_none() {
            return Err(Trap::TypeMismatch(Opcode::Call));
        }
        Ok(None)
    }

    #[cfg(feature = "collections")]
    /// `Stack.Pop()`: removes and returns the top (the last element).
    ///
    /// # Errors
    /// [`Trap::InvalidArgument`] if the stack is empty (.NET throws `InvalidOperationException`).
    pub fn stack_pop(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let len = vm
            .heap()
            .array_len(this)
            .ok_or(Trap::TypeMismatch(Opcode::Call))?;
        if len == 0 {
            return Err(Trap::InvalidArgument);
        }
        let value = vm.heap().array_get(this, len - 1).unwrap_or(Value::Null);
        vm.heap_mut().array_remove_at(this, len - 1);
        Ok(Some(value))
    }

    #[cfg(feature = "collections")]
    /// `Stack.Peek()`: returns the top (the last element) without removing it.
    ///
    /// # Errors
    /// [`Trap::InvalidArgument`] if the stack is empty.
    pub fn stack_peek(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let len = vm
            .heap()
            .array_len(this)
            .ok_or(Trap::TypeMismatch(Opcode::Call))?;
        if len == 0 {
            return Err(Trap::InvalidArgument);
        }
        Ok(Some(
            vm.heap().array_get(this, len - 1).unwrap_or(Value::Null),
        ))
    }

    #[cfg(feature = "collections")]
    /// `Queue.Dequeue()`: removes and returns the front (the first element).
    ///
    /// # Errors
    /// [`Trap::InvalidArgument`] if the queue is empty.
    pub fn queue_dequeue(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let len = vm
            .heap()
            .array_len(this)
            .ok_or(Trap::TypeMismatch(Opcode::Call))?;
        if len == 0 {
            return Err(Trap::InvalidArgument);
        }
        let value = vm.heap().array_get(this, 0).unwrap_or(Value::Null);
        vm.heap_mut().array_remove_at(this, 0);
        Ok(Some(value))
    }

    #[cfg(feature = "collections")]
    /// `Queue.Peek()`: returns the front (the first element) without removing it.
    ///
    /// # Errors
    /// [`Trap::InvalidArgument`] if the queue is empty.
    pub fn queue_peek(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let len = vm
            .heap()
            .array_len(this)
            .ok_or(Trap::TypeMismatch(Opcode::Call))?;
        if len == 0 {
            return Err(Trap::InvalidArgument);
        }
        Ok(Some(vm.heap().array_get(this, 0).unwrap_or(Value::Null)))
    }

    #[cfg(feature = "collections")]
    /// `Stack.Contains(object)` / `Queue.Contains(object)`: whether an equal element is present
    /// (by `Object.Equals` semantics; see [`value_key_equals`]).
    ///
    /// # Errors
    /// [`Trap::TypeMismatch`] if the receiver is not array-backed.
    pub fn collection_contains(
        vm: &mut Vm,
        _module: &Module,
        args: &[Value],
    ) -> Result<Option<Value>, Trap> {
        let this = receiver_ref(args)?;
        let needle = args.get(1).cloned().unwrap_or(Value::Null);
        let len = vm
            .heap()
            .array_len(this)
            .ok_or(Trap::TypeMismatch(Opcode::Call))?;
        let mut present = false;
        let mut index = 0;
        while index < len {
            let element = vm.heap().array_get(this, index).unwrap_or(Value::Null);
            if value_key_equals(vm, &needle, &element) {
                present = true;
                break;
            }
            index += 1;
        }
        Ok(Some(Value::Int32(i32::from(present))))
    }
}

#[cfg(any(
    feature = "NETMFv4_4",
    feature = "text",
    feature = "collections",
    feature = "float"
))]
pub use extended::*;

/// `System.Object.ReferenceEquals(object, object)`: reference identity (two nulls are
/// equal; a null and an object are not). Value-type arguments arrive boxed, so distinct
/// boxes compare unequal -- matching .NET. Reflection handles name their canonical
/// objects across assembly references. A Kernel-Profile member.
///
/// # Errors
/// Never; the signature matches the intrinsic ABI.
pub fn object_reference_equals(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let same = match (args.first(), args.get(1)) {
        (Some(Value::Object(left)), Some(Value::Object(right))) => left == right,
        (Some(Value::NativeInt(left)), Some(Value::NativeInt(right))) => {
            reflect_handles_equal(module, *left, *right)
        }
        (Some(Value::Null), Some(Value::Null)) => true,
        _ => false,
    };
    Ok(Some(Value::Int32(i32::from(same))))
}

/// `System.Object.MemberwiseClone()`: a new object of the receiver's exact runtime type whose instance
/// fields hold the receiver's values, a reference field's value being the reference and not a copy of
/// what it names (ECMA-335 6th ed IV.5.3, the BCL's `System.Object`). A struct reaches it boxed, and
/// its clone is a second box of the same value. State the virtual machine keeps beside an exception
/// rather than in its fields, its message and its inner exception, is the clone's too, as the fields
/// holding it are on .NET; the clone's identity hash and lock are its own, and a type with a finalizer
/// registers the clone for finalization, as any new object of that type is.
///
/// # Errors
/// [`Trap::NullReference`] for a null receiver, [`Trap::TypeMismatch`] for a receiver that is not an
/// object, and [`Trap::OutOfMemory`] at the object budget.
pub fn object_memberwise_clone(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let this = match args.first() {
        Some(&Value::Object(this)) => this,
        Some(Value::Null) | None => return Err(Trap::NullReference),
        Some(_) => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    crate::interp::check_alloc_budget(vm)?;
    let clone = match vm.heap_mut().try_clone_object(this) {
        Ok(Some(clone)) => clone,
        Ok(None) => return Err(Trap::NullReference),
        Err(Refused) => return Err(Trap::OutOfMemory),
    };
    if let Some(message) = vm.exception_message(this) {
        vm.set_exception_message(clone, message);
    }
    #[cfg(feature = "exceptions")]
    if let Some(inner) = vm.exception_inner(this) {
        vm.set_exception_inner(clone, inner);
    }
    #[cfg(feature = "finalizers")]
    if let Some(type_id) = vm.heap().type_of(clone)
        && module.finalizer_of(type_id).is_some()
    {
        vm.heap_mut().register_finalizer(clone);
    }
    let _ = module;
    Ok(Some(Value::Object(clone)))
}

/// Supplies one instance field to the managed comparison and hash methods of `ValueType`.
/// The end marker belongs to the caller, so even a null field has a distinct answer.
///
/// # Errors
/// A receiver that is not a boxed structure has no such fields.
pub fn value_type_field_at(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    use crate::module::FieldStorage;

    let [Value::Object(reference), Value::Int32(index), end] = args else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(Object::Boxed { type_token, value: Value::Struct(fields) }) = vm.heap().get(*reference) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let slot = *index as usize;
    let Some(field) = fields.get(slot).cloned() else {
        return Ok(Some(end.clone()));
    };
    if matches!(field, Value::Null | Value::Object(_)) {
        return Ok(Some(field));
    }
    let storage = module.type_id_by_handle(*type_token).and_then(|id| module.type_field_storage(id, slot));
    let handle = match storage {
        Some(FieldStorage::ValueType(id)) => module.type_handle_of(id),
        Some(FieldStorage::Reference) => return Ok(Some(field)),
        _ => scalar_box(module, &field),
    };
    Ok(Some(box_as_declared(vm, module, handle.unwrap_or(0), field)))
}

/// The type of the box in which [`value_type_field_at`] hands out a number.
pub(crate) fn scalar_box(module: &Module, field: &Value) -> Option<u64> {
    match field {
        #[cfg(feature = "float")]
        Value::Single(_) => element_handle(module, &CastElem::Prim(CastPrim::F4)),
        _ => module.primitive_type_token(field),
    }
}

/// Compares boxes of the same value type. The loader selects this method for enumerations
/// and structures whose fields can be compared without calling a managed override.
///
/// # Errors
/// Never errors.
pub fn value_type_equals(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let equal = match (args.first(), args.get(1)) {
        (Some(Value::Object(left)), Some(Value::Object(right))) => {
            boxed_values_equal(vm, module, *left, *right)
        }
        _ => false,
    };
    Ok(Some(Value::Int32(i32::from(equal))))
}

/// Whether two heap references are boxes of the same value type carrying equal values -- the
/// core of [`value_type_equals`], separated so the type-identity rule has one home.
fn boxed_values_equal(vm: &Vm, module: &Module, left: ObjectRef, right: ObjectRef) -> bool {
    if left == right {
        return true;
    }
    let (Some(left_token), Some(right_token)) = (
        vm.heap().boxed_type_token(left),
        vm.heap().boxed_type_token(right),
    ) else {
        return false;
    };
    if !same_boxed_type(module, left_token, right_token) {
        return false;
    }
    match (vm.heap().boxed_value(left), vm.heap().boxed_value(right)) {
        (Some(left_value), Some(right_value)) => {
            struct_fields_equal(vm, &left_value, &right_value)
        }
        _ => false,
    }
}

/// Compares plain values recursively. Libraries without the managed field walk also
/// reach this code for references. In that case strings compare by their characters
/// and other references compare by identity.
fn struct_fields_equal(vm: &Vm, left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Struct(left_fields), Value::Struct(right_fields)) => {
            left_fields.len() == right_fields.len()
                && left_fields
                    .iter()
                    .zip(right_fields.iter())
                    .all(|(left_field, right_field)| {
                        struct_fields_equal(vm, left_field, right_field)
                    })
        }
        (Value::Object(left_ref), Value::Object(right_ref)) => {
            left_ref == right_ref || heap_strings_equal(vm, *left_ref, *right_ref)
        }
        // As the field's own `Equals` answers: every NaN is equal to every other one.
        #[cfg(feature = "float")]
        (Value::Float(left), Value::Float(right)) => left == right || (left.is_nan() && right.is_nan()),
        #[cfg(feature = "float")]
        (Value::Single(left), Value::Single(right)) => left == right || (left.is_nan() && right.is_nan()),
        _ => left == right,
    }
}

/// Whether two references are both heap strings holding the same characters -- the field-wise
/// comparison [`struct_fields_equal`] gives a reference field, answering what that field's own
/// `String.Equals` would. `false` when either reference is not a string.
fn heap_strings_equal(vm: &Vm, left: ObjectRef, right: ObjectRef) -> bool {
    match (vm.heap().as_string(left), vm.heap().as_string(right)) {
        (Some(left_text), Some(right_text)) => left_text == right_text,
        _ => false,
    }
}

/// Whether two asm-folded box tags name one value type: by resolved [`Module::type_id_by_handle`]
/// when both resolve (the cross-assembly case), else by raw handle identity.
fn same_boxed_type(module: &Module, left: u64, right: u64) -> bool {
    match (
        module.type_id_by_handle(left),
        module.type_id_by_handle(right),
    ) {
        (Some(left_id), Some(right_id)) => left_id == right_id,
        _ => left == right,
    }
}

/// `System.Object..ctor()`: the base constructor every constructor chains to. With
/// no object header to initialize here, it is a no-op (it still receives `this`).
///
/// # Errors
/// Never errors.
pub fn object_ctor(_vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    Ok(None)
}

/// `System.Exception..ctor()` / `.ctor(string)` / `.ctor(string, Exception)`: records
/// the message argument (if a string is present) as the exception's message; the inner
/// exception is dropped for now. `this` is the exception object (arg 0).
///
/// # Errors
/// Never errors (an absent or non-string message is simply not recorded).
pub fn exception_ctor(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    if let (Some(&Value::Object(this)), Some(&Value::Object(message))) = (args.first(), args.get(1))
    {
        vm.set_exception_message(this, message);
    }
    Ok(None)
}

/// `System.Exception.RuntimeMessage`: the message of an exception the RUNTIME raised, or NULL for
/// one managed code constructed. `this` is the exception.
///
/// The null matters and is not a "not found" placeholder: it is what tells corlib's `Message` to
/// fall through to its own `_message` field. A runtime-raised exception carries no field storage,
/// so the two cases have to be distinguishable -- an empty string here would make every managed
/// exception's message read as `""`.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not an object reference, and [`Trap::OutOfMemory`] where the
/// string is made only now, for an `OutOfMemoryException` raised on a full heap, and the heap cannot
/// hold it now either.
pub fn exception_runtime_message(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(this)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    Ok(Some(match vm.kept_message(this)? {
        Some(message) => Value::Object(message),
        None => Value::Null,
    }))
}

/// `System.Exception.RuntimeInnerException`: the exception a RUNTIME-raised exception wraps, or
/// NULL for one managed code constructed. `this` is the exception.
///
/// The exact shape of [`exception_runtime_message`], for the exact reason: a runtime-raised
/// exception has no field storage, so `InnerException` reading `_innerException` on one TRAPS
/// (`FieldSlotMissing`, measured) rather than answering null. The only wrapper the VES mints today
/// is the `TypeInitializationException` a failed `.cctor` leaves behind, and .NET's carries the
/// constructor's own exception -- so without this seam the wrapper is either a trap or a lie.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not an object reference.
pub fn exception_runtime_inner_exception(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(this)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    Ok(Some(match vm.exception_inner(this) {
        Some(inner) => Value::Object(inner),
        None => Value::Null,
    }))
}

/// `System.TypeInitializationException.RuntimeTypeName`: the declared name of the type whose
/// initializer failed, for a wrapper the RUNTIME raised, or NULL for one managed code constructed.
/// `this` is the exception.
///
/// Read back from the poisoned-type table rather than stored per-exception: the table already maps
/// the failing type to its wrapper, and the type's name is in the module. That keeps the runtime
/// state to ONE fact (which type failed, and with what) instead of three parallel side tables.
///
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not an object reference.
#[cfg(feature = "exceptions")]
pub fn type_initialization_exception_runtime_type_name(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(this)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(type_id) = vm.failed_type_of(this) else {
        return Ok(Some(Value::Null));
    };
    let Some(name) = module.initializer_type_name(type_id) else {
        return Ok(Some(Value::Null));
    };
    let name = alloc::string::String::from(name);
    let text = text_ref(vm, &name)?;
    Ok(Some(Value::Object(text)))
}

/// `System.Exception.get_Message`: the stored message string, or an empty string if
/// none was given (`Message` is conventionally non-null). `this` is the exception.
///
/// # Errors
/// As [`exception_runtime_message`].
pub fn exception_get_message(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(this)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let message = match vm.kept_message(this)? {
        Some(message) => message,
        None => text_ref(vm, "")?,
    };
    Ok(Some(Value::Object(message)))
}

/// Allocates a `System.String` holding `text` and returns it as a value.
///
/// # Errors
/// [`Trap::OutOfMemory`] when the heap cannot hold the string: the program's `OutOfMemoryException`,
/// raised where the call was made after one collection.
fn alloc_str(vm: &mut Vm, text: &str) -> Result<Value, Trap> {
    text_ref(vm, text).map(Value::Object)
}

/// [`alloc_str`]'s string, as a reference.
///
/// # Errors
/// As [`alloc_str`].
fn text_ref(vm: &mut Vm, text: &str) -> Result<ObjectRef, Trap> {
    vm.heap_mut().try_alloc_text(text).ok_or(Trap::OutOfMemory)
}

/// [`new_string`]'s string, as a reference.
///
/// # Errors
/// As [`new_string`].
fn string_ref(vm: &mut Vm, units: &[u16]) -> Result<ObjectRef, Trap> {
    vm.heap_mut().try_alloc_string(units)?.ok_or(Trap::OutOfMemory)
}

/// Allocates a `System.String` of the UTF-16 code units `units` and returns it as a value.
///
/// # Errors
/// As [`alloc_str`], and [`Trap::EncoderFallback`] where the string tier cannot hold a unit
/// ([`crate::object::Heap::alloc_string`]).
fn new_string(vm: &mut Vm, units: &[u16]) -> Result<Value, Trap> {
    vm.heap_mut().try_alloc_string(units)?.map(Value::Object).ok_or(Trap::OutOfMemory)
}

/// Allocates a `System.String` whose storage is `units` where the string tier allows, as
/// [`crate::object::Heap::try_alloc_units`] does, and returns it as a value.
///
/// # Errors
/// As [`new_string`].
fn new_string_of(vm: &mut Vm, units: Vec<u16>) -> Result<Value, Trap> {
    vm.heap_mut().try_alloc_units(units)?.map(Value::Object).ok_or(Trap::OutOfMemory)
}

/// A `Vec` of the UTF-16 code units `units` yields, its memory asked for fallibly and at most `room`
/// units of it, so that a call on a full heap answers [`Trap::OutOfMemory`] rather than ending the
/// program. A string made from it with [`new_string_of`] is not copied again where `units` yields
/// exactly `room`.
///
/// # Errors
/// [`Trap::OutOfMemory`] when the memory for `room` units cannot be had.
fn units_vec(room: usize, units: impl IntoIterator<Item = u16>) -> Result<Vec<u16>, Trap> {
    let mut vec = Vec::new();
    vec.try_reserve_exact(room).map_err(|_| Trap::OutOfMemory)?;
    for unit in units {
        if vec.len() == vec.capacity() {
            vec.try_reserve(1).map_err(|_| Trap::OutOfMemory)?;
        }
        vec.push(unit);
    }
    Ok(vec)
}

/// Text of at most `N` bytes, formatted where it is kept, with no memory asked for: a number's
/// `ToString` asks only for the string it makes, which a full heap can refuse without ending the
/// program.
struct StackText<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> StackText<N> {
    /// `value` formatted; text past `N` bytes is cut, which no caller's value reaches.
    fn of(value: impl core::fmt::Display) -> StackText<N> {
        let mut text = StackText { bytes: [0; N], len: 0 };
        let _ = core::fmt::write(&mut text, format_args!("{value}"));
        text
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }
}

impl<const N: usize> core::fmt::Write for StackText<N> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let take = text.len().min(N - self.len);
        self.bytes[self.len..self.len + take].copy_from_slice(&text.as_bytes()[..take]);
        self.len += take;
        if take < text.len() { Err(core::fmt::Error) } else { Ok(()) }
    }
}

/// The `this` of a 32-bit value-type `ToString`: the `Int32` directly (a managed
/// pointer the caller has dereferenced) or a boxed one.
fn int32_self(vm: &Vm, args: &[Value]) -> Option<i32> {
    match args.first()? {
        Value::Int32(value) => Some(*value),
        Value::Object(reference) => match vm.heap().boxed_value(*reference) {
            Some(Value::Int32(value)) => Some(value),
            _ => None,
        },
        _ => None,
    }
}

/// `System.Int32.ToString()`: the value's decimal text.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not an `Int32` (or a boxed one).
pub fn int32_to_string(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = int32_self(vm, args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    alloc_str(vm, StackText::<11>::of(value).as_str()).map(Some)
}

/// `System.Boolean.ToString()`: "True" or "False".
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not a boolean (an `Int32` 0/1).
pub fn boolean_to_string(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = int32_self(vm, args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    alloc_str(vm, if value != 0 { "True" } else { "False" }).map(Some)
}

/// `System.Char.ToString()`: the single character.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not a char (an `Int32` code unit).
pub fn char_to_string(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = int32_self(vm, args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    new_string(vm, &[value as u16]).map(Some)
}

/// `System.Int64.ToString()`: the value's decimal text.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not an `Int64`.
pub fn int64_to_string(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(Value::Int64(value) | Value::NativeInt(value)) => *value,
        Some(Value::Object(reference)) => match vm.heap().boxed_value(*reference) {
            Some(Value::Int64(value)) => value,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        },
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    alloc_str(vm, StackText::<20>::of(value).as_str()).map(Some)
}

/// `System.Double.ToString()`: the value's text (Infinity / NaN spelled out).
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not a `Double`.
#[cfg(feature = "float")]
pub fn double_to_string(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(Value::Float(value)) => *value,
        Some(Value::Object(reference)) => match vm.heap().boxed_value(*reference) {
            Some(Value::Float(value)) => value,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        },
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    alloc_str(vm, &format_double(value)).map(Some)
}

/// `System.Single.ToString()`: the value's shortest round-trippable text (Infinity / NaN spelled
/// out), rendered at f32 precision so a Single prints its own digits, not the f64-widened decimal.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not a `Single`.
#[cfg(feature = "float")]
pub fn single_to_string(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(Value::Single(value)) => *value,
        Some(Value::Object(reference)) => match vm.heap().boxed_value(*reference) {
            Some(Value::Single(value)) => value,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        },
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    alloc_str(vm, &format_single(value)).map(Some)
}

/// `System.Single.ToFixed(float, int)`: the value rendered with EXACTLY `decimals` fractional
/// digits (.NET's "F" formatter for a Single), rounding the exact decimal value of the IEEE-754
/// single half-to-even. The Single is widened to `f64` only AFTER it already carries the
/// single-rounded value, so the fixed-point digits are those of the f32 -- matching .NET.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the value is not a single or the precision is not an `Int32`.
#[cfg(feature = "float")]
pub fn single_to_fixed(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(&Value::Single(value)) => value,
        Some(&Value::Object(reference)) => match vm.heap().boxed_value(reference) {
            Some(Value::Single(value)) => value,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        },
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let decimals = match args.get(1) {
        Some(&Value::Int32(decimals)) => decimals.max(0) as usize,
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let text = if value.is_nan() {
        String::from("NaN")
    } else if value.is_infinite() {
        String::from(if value < 0.0 { "-Infinity" } else { "Infinity" })
    } else {
        format!("{:.*}", decimals, f64::from(value))
    };
    alloc_str(vm, &text).map(Some)
}

/// `System.Double.ToFixed(double, int)`: the value rendered with EXACTLY `decimals`
/// fractional digits (.NET's "F" / "N"-without-grouping body). Rust's core float
/// formatter (`{:.*}`) rounds the EXACT decimal value of the IEEE-754 double
/// half-to-even, byte-for-byte the way .NET's fixed-point formatter does -- so
/// `(2.005).ToString("F2")` is "2.00" (not "2.01") and `(9.995).ToString("F2")` is
/// "9.99", matching .NET. The specials carry .NET's spelling (`{:.*}` would print
/// "inf"/"NaN" without a sign on -inf), so they are handled here rather than delegated.
/// Negative precision is treated as zero. The managed `Double.ToString` calls this for
/// the digits, then does any thousands grouping ("N") in managed code.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the value is not a double or the precision is not an `Int32`.
#[cfg(feature = "float")]
pub fn double_to_fixed(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(&Value::Float(value)) => value,
        Some(&Value::Object(reference)) => match vm.heap().boxed_value(reference) {
            Some(Value::Float(value)) => value,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        },
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let decimals = match args.get(1) {
        Some(&Value::Int32(decimals)) => decimals.max(0) as usize,
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let text = if value.is_nan() {
        String::from("NaN")
    } else if value.is_infinite() {
        String::from(if value < 0.0 { "-Infinity" } else { "Infinity" })
    } else {
        format!("{value:.decimals$}")
    };
    alloc_str(vm, &text).map(Some)
}

/// Renders `value` in .NET exponential ("E"/"e") format: a normalized mantissa carrying `precision`
/// fractional digits, then the `E`/`e` letter, a mandatory sign, and an exponent of at least three
/// digits (e.g. `1.234500E+003`). Rust's `{:e}` supplies the value-accurate normalized digits (the
/// same float engine the F/G formatters use, which match .NET); only the exponent's sign-and-width
/// layout is reshaped to .NET's. Specials spell out as `NaN` / `Infinity` / `-Infinity`.
#[cfg(feature = "float")]
fn format_exponential(value: f64, precision: usize, upper: bool) -> String {
    if value.is_nan() {
        return String::from("NaN");
    }
    if value.is_infinite() {
        return String::from(if value < 0.0 { "-Infinity" } else { "Infinity" });
    }
    let raw = format!("{value:.precision$e}");
    let Some((mantissa, exponent)) = raw.split_once('e') else {
        return raw;
    };
    let exp = exponent.parse::<i32>().unwrap_or(0);
    let exp_char = if upper { 'E' } else { 'e' };
    let exp_sign = if exp < 0 { '-' } else { '+' };
    format!("{mantissa}{exp_char}{exp_sign}{:03}", exp.unsigned_abs())
}

/// `System.Double.ToExponential(double, int, bool)`: the "E"/"e" exponential rendering (the managed
/// formatter's exponential body; `upper` selects the `E`/`e` letter case).
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not a `Double`.
#[cfg(feature = "float")]
pub fn double_to_exponential(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(&Value::Float(value)) => value,
        Some(&Value::Object(reference)) => match vm.heap().boxed_value(reference) {
            Some(Value::Float(value)) => value,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        },
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let precision = match args.get(1) {
        Some(&Value::Int32(precision)) => precision.max(0) as usize,
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let upper = matches!(args.get(2), Some(&Value::Int32(flag)) if flag != 0);
    alloc_str(vm, &format_exponential(value, precision, upper)).map(Some)
}

/// `System.Single.ToExponential(float, int, bool)`: the "E"/"e" exponential rendering for a Single
/// (widened to f64 exactly, like the Single "F" body).
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not a `Single`.
#[cfg(feature = "float")]
pub fn single_to_exponential(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(&Value::Single(value)) => value,
        Some(&Value::Object(reference)) => match vm.heap().boxed_value(reference) {
            Some(Value::Single(value)) => value,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        },
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let precision = match args.get(1) {
        Some(&Value::Int32(precision)) => precision.max(0) as usize,
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let upper = matches!(args.get(2), Some(&Value::Int32(flag)) if flag != 0);
    alloc_str(vm, &format_exponential(f64::from(value), precision, upper)).map(Some)
}

/// `text` with any group separators removed, BORROWED when there are none.
///
/// A separator carries no value and Rust's float parser has no notion of one. Where it is legal is
/// decided by the managed validator before this seam is reached -- the integer part, after at least
/// one digit, per .NET's default `NumberStyles.Float | AllowThousands` -- so stripping here cannot
/// widen what `Parse` accepts. One helper rather than an arm in each of the two seams, because the
/// two seams already differ only in their float width and this is the third thing that would have
/// had to stay in step.
#[cfg(feature = "float")]
fn without_group_separators(text: &str) -> alloc::borrow::Cow<'_, str> {
    if text.contains(',') {
        alloc::borrow::Cow::Owned(text.replace(',', ""))
    } else {
        alloc::borrow::Cow::Borrowed(text)
    }
}

/// `System.Double::ParseValid(string)`: the numeric conversion behind the managed `Double.Parse` /
/// `TryParse`, which have ALREADY validated the format (so the only work left is the
/// decimal-to-nearest-double rounding managed C# cannot do without `unsafe`). Recognizes the .NET
/// specials (`NaN` / `[+-]Infinity`, case-insensitively, after trimming) and otherwise rounds the
/// decimal with Rust's `f64` parser -- matching .NET's invariant rounding. Malformed input cannot
/// reach here (the managed validator gates it), but a stray case still traps rather than guessing.
/// The `f32` twin is [`single_parse`].
///
/// # Errors
/// [`Trap::InvalidArgument`] if the (already-validated) text somehow does not parse;
/// [`Trap::TypeMismatch`] for a non-string argument.
#[cfg(feature = "float")]
pub fn double_parse(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let chars = string_arg_chars(vm, args.first())?;
    let text = String::from_utf16(&chars).map_err(|_| Trap::InvalidArgument)?;
    let trimmed = without_group_separators(text.trim());
    let trimmed = trimmed.as_ref();
    let value = match trimmed.to_ascii_lowercase().as_str() {
        "nan" => f64::NAN,
        "infinity" | "+infinity" => f64::INFINITY,
        "-infinity" => f64::NEG_INFINITY,
        _ => trimmed.parse::<f64>().map_err(|_| Trap::InvalidArgument)?,
    };
    Ok(Some(Value::Float(value)))
}

/// `System.Single::ParseValid(string)`: the numeric conversion behind the managed `Single.Parse` /
/// `TryParse`, which have ALREADY validated the format (so the only work left is the
/// decimal-to-nearest-single rounding managed C# cannot do without `unsafe`). Recognizes the .NET
/// specials (`NaN` / `[+-]Infinity`, case-insensitively, after trimming) and otherwise rounds the
/// decimal with Rust's `f32` parser -- matching .NET's invariant rounding. Malformed input cannot
/// reach here (the managed validator gates it), but a stray case still traps rather than guessing.
///
/// # Errors
/// [`Trap::InvalidArgument`] if the (already-validated) text somehow does not parse;
/// [`Trap::TypeMismatch`] for a non-string argument.
#[cfg(feature = "float")]
pub fn single_parse(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let chars = string_arg_chars(vm, args.first())?;
    let text = String::from_utf16(&chars).map_err(|_| Trap::InvalidArgument)?;
    let trimmed = without_group_separators(text.trim());
    let trimmed = trimmed.as_ref();
    let value = match trimmed.to_ascii_lowercase().as_str() {
        "nan" => f32::NAN,
        "infinity" | "+infinity" => f32::INFINITY,
        "-infinity" => f32::NEG_INFINITY,
        _ => trimmed.parse::<f32>().map_err(|_| Trap::InvalidArgument)?,
    };
    Ok(Some(Value::Single(value)))
}

/// `System.Object.ToString()`: a value's display text -- a boxed value type by its
/// representation, a string verbatim, an instance or a delegate by its type's full name, anything
/// else as "object".
///
/// # Errors
/// Never errors.
pub fn object_to_string(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let text = object_text(vm, module, args.first());
    alloc_str(vm, &text).map(Some)
}

/// `System.Console.WriteLine(object)`: the object's text, then a line terminator.
///
/// # Errors
/// Never errors.
pub fn console_write_line_object(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let text = object_text(vm, module, args.first());
    write_line_text(vm, &text);
    Ok(None)
}

#[cfg(feature = "reflection")]
mod member_text;
#[cfg(feature = "reflection")]
pub use member_text::method_signature_type_name;

/// Renders an object for `Object.ToString` and `WriteLine(object)`. Strings and boxes
/// supply their contents. Instances, delegates and arrays supply their type names.
/// A null reference renders as an empty string.
fn object_text(vm: &Vm, module: &Module, value: Option<&Value>) -> String {
    match value {
        Some(Value::Object(reference)) => match vm.heap().get(*reference) {
            Some(Object::Str(chars)) => String::from_utf16_lossy(&decode_string(chars)),
            Some(Object::StringBuilder { buf, .. }) => String::from_utf16_lossy(buf),
            Some(Object::Boxed { type_token, value }) => boxed_text(module, *type_token, value),
            Some(
                Object::Instance { type_id, .. }
                | Object::Delegate {
                    type_id: Some(type_id),
                    ..
                },
            ) => module
                .type_full_name(*type_id)
                .map_or_else(|| String::from("object"), String::from),
            Some(Object::Array { .. } | Object::MdArray { .. }) => array_type_handle(vm, *reference)
                .and_then(|handle| type_handle_text(module, handle as i64))
                .unwrap_or_else(|| String::from("object")),
            _ => String::from("object"),
        },
        Some(Value::Null) | None => String::new(),
        Some(value @ Value::NativeInt(handle)) => {
            #[cfg(feature = "reflection")]
            if let Some(text) = member_text::display(module, *handle as u64) {
                return text;
            }
            type_handle_text(module, *handle).unwrap_or_else(|| scalar_text(value))
        }
        Some(other) => scalar_text(other),
    }
}

/// The type name a reflection handle stands for, or `None` when the handle names no type this
/// module knows -- which is what keeps an ordinary `IntPtr` rendering as the number it is.
///
/// # Why it does not simply read the reflection record
///
/// **THE TWO corlib-RESOLUTION TIERS DO NOT BOTH HAVE ONE.** `bind_reflect_type` runs in the eager
/// load walk; the lazy tier materializes corlib types on demand and records no reflection entry for
/// them. Keying this on the record alone made the REPL's `r.GetType()` answer `System.Int32` on
/// eager and `8606711811` on lazy -- caught by `tier_differential`, whose own message states the
/// rule it exists for: *"lazy resolution is a strategy, not a semantic, so every one of these is a
/// bug in the lazy tier."*
///
///
/// So the identity is what is read, and the record is only the first place it is looked for: the
/// `TypeId` behind the handle exists on both tiers, and `type_full_name` answers from it.
fn type_handle_text(module: &Module, handle: i64) -> Option<String> {
    let handle = handle as u64;
    if let Some(info) = module.reflect_type(handle) {
        #[cfg(feature = "reflection")]
        if info.generic_definition && let Some(names) = module.type_parameters(handle) {
            return Some(alloc::format!("{}[{names}]", info.full_name));
        }
        return Some(info.full_name);
    }
    if let Some(type_id) = module.type_id_by_handle(handle) {
        return module.type_full_name(type_id).map(String::from);
    }
    array_or_pointer_text(module, handle, true)
}

/// `System.String.Concat(object, object)`: each argument rendered by `ToString` (null as
/// empty) and joined -- the form `string + value` lowers to. A Kernel-Profile member.
///
/// # Errors
/// Never; a non-string argument renders via its boxed representation.
pub fn string_concat_object2(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let mut text = object_text(vm, module, args.first());
    text.push_str(&object_text(vm, module, args.get(1)));
    let reference = text_ref(vm, &text)?;
    Ok(Some(Value::Object(reference)))
}

/// `System.String.Concat(object, object, object)`: three arguments rendered by `ToString`
/// and joined (the flattened `+` chain `a + b + c` over mixed types). A Kernel member.
///
/// # Errors
/// Never; a non-string argument renders via its boxed representation.
pub fn string_concat_object3(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let mut text = object_text(vm, module, args.first());
    text.push_str(&object_text(vm, module, args.get(1)));
    text.push_str(&object_text(vm, module, args.get(2)));
    let reference = text_ref(vm, &text)?;
    Ok(Some(Value::Object(reference)))
}

/// Renders a boxed value type: a `bool`/`char` by its true kind (`box` collapses both to
/// [`Value::Int32`]), an enum as its constant name (when the value is a known constant of that
/// enum), a struct as its type's full name, otherwise the underlying value's text. The boxed
/// `type_token` is the asm-folded handle (the assembly folded in at the `box` site), so the
/// primitive-kind and enum maps are queried by that handle directly. Only the struct's name needs
/// the handle resolved to a type, and where it cannot be -- the incremental REPL, with no corlib
/// loaded in the runtime -- a struct keeps the underlying value's text.
fn boxed_text(module: &Module, type_token: u64, value: &Value) -> String {
    if let (Some(kind), &Value::Int32(raw)) = (module.box_primitive_by_handle(type_token), value) {
        return match kind {
            BoxedPrimitive::Boolean => String::from(if raw != 0 { "True" } else { "False" }),
            BoxedPrimitive::Char => String::from_utf16_lossy(&[raw as u16]),
        };
    }
    if let Some(integer) = enum_underlying(value) {
        let integer = module.enum_value_declared(type_token, integer);
        if let Some(text) = module.enum_name_or_flags(type_token, integer, false) {
            return text;
        }
        if module.is_enum_by_handle(type_token) {
            return module.enum_value_text(type_token, integer);
        }
    }
    if matches!(value, Value::Struct(_)) {
        if let Some(name) = module
            .type_id_by_handle(type_token)
            .and_then(|type_id| module.type_full_name(type_id))
        {
            return String::from(name);
        }
    }
    scalar_text(value)
}

/// The underlying integer of an enum value, for the constant-name lookup.
fn enum_underlying(value: &Value) -> Option<i64> {
    match value {
        Value::Int32(n) => Some(i64::from(*n)),
        Value::Int64(n) => Some(*n),
        _ => None,
    }
}

/// Renders a scalar value (the numeric kinds) as text; anything else as "object".
fn scalar_text(value: &Value) -> String {
    match value {
        Value::Int32(value) => value.to_string(),
        Value::Int64(value) | Value::NativeInt(value) => value.to_string(),
        #[cfg(feature = "float")]
        Value::Float(value) => format_double(*value),
        #[cfg(feature = "float")]
        Value::Single(value) => format_single(*value),
        _ => String::from("object"),
    }
}

/// `System.Delegate.Combine(a, b)`: a delegate whose invocation list is a's followed by
/// b's (multicast, the `+=` operator). A null operand leaves the other operand unchanged.
///
/// The result's TYPE is the first operand's, falling back to the second's, so combining onto a
/// null source still carries one. That is what makes the cast in `(D)Delegate.Combine(a, b)` --
/// which every `d += h` lowers to -- a legal one: an untyped result would fail the cast, or pass
/// it and then answer `GetType()` with nothing.
///
/// # Errors
/// Never errors (a non-delegate operand contributes no invocations).
pub fn delegate_combine(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (first, following) = match (delegate_operand(vm, args.first()), delegate_operand(vm, args.get(1))) {
        (Some(first), Some(following)) => (first, following),
        (one, other) => return Ok(Some(one.or(other).map_or(Value::Null, Value::Object))),
    };
    require_one_type(vm, first, following)?;
    let whole = |delegate| (delegate, 0..vm.heap().delegate_length(delegate).unwrap_or(0));
    let list = joined_entries(vm, &[whole(first), whole(following)]).ok_or(Trap::OutOfMemory)?;
    let type_id = vm.heap().delegate_type_id(first).or_else(|| vm.heap().delegate_type_id(following));
    let reference = vm.heap_mut().try_alloc_delegate_list(list, type_id).ok_or(Trap::OutOfMemory)?;
    Ok(Some(Value::Object(reference)))
}

/// The delegate that `value` is, or `None` for null and for any other object.
fn delegate_operand(vm: &Vm, value: Option<&Value>) -> Option<ObjectRef> {
    match value {
        Some(&Value::Object(reference)) => vm.heap().delegate_length(reference).map(|_| reference),
        _ => None,
    }
}

/// Whether two delegates are of one type. A delegate whose type nothing recorded passes for one of any type.
fn of_one_type(vm: &Vm, a: ObjectRef, b: ObjectRef) -> bool {
    match (vm.heap().delegate_type_id(a), vm.heap().delegate_type_id(b)) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Refuses two delegates of different types with the `ArgumentException` that .NET's `Combine` and `Remove` throw.
fn require_one_type(vm: &Vm, a: ObjectRef, b: ObjectRef) -> Result<(), Trap> {
    if of_one_type(vm, a, b) {
        return Ok(());
    }
    Err(Trap::Refused(crate::trap::RefusedWith::Argument, "Delegates must be of the same type.".into()))
}

/// The entries of `parts` joined in order, each part a delegate and a range of its invocation list, in memory asked
/// for fallibly: `None` when that memory cannot be had.
fn joined_entries(vm: &Vm, parts: &[(ObjectRef, core::ops::Range<usize>)]) -> Option<Vec<ObjectRef>> {
    let mut list = Vec::new();
    list.try_reserve_exact(parts.iter().map(|(_, range)| range.len()).sum()).ok()?;
    for (delegate, range) in parts {
        list.extend(range.clone().filter_map(|index| vm.heap().delegate_entry(*delegate, index)));
    }
    Some(list)
}

/// `System.Delegate.Remove(source, value)`: `source`'s invocation list with the LAST
/// occurrence of `value`'s list -- matched as one contiguous run, not entry-by-entry --
/// removed (the `-=` operator). No match returns `source` unchanged; an emptied list is
/// null. (`d -= H` on `[H, H]` leaves `[H]`: one occurrence, exactly .NET's semantics.)
///
/// # Errors
/// Never errors.
pub fn delegate_remove(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let source_value = args.first().cloned().unwrap_or(Value::Null);
    let (Some(source), Some(removed)) = (delegate_operand(vm, args.first()), delegate_operand(vm, args.get(1))) else {
        return Ok(Some(source_value));
    };
    require_one_type(vm, source, removed)?;
    let length = vm.heap().delegate_length(source).unwrap_or(0);
    let window = vm.heap().delegate_length(removed).unwrap_or(0);
    let found = length
        .checked_sub(window)
        .and_then(|last| (0..=last).rev().find(|&start| same_entries(vm, (source, start), (removed, 0), window)));
    let Some(start) = found else {
        return Ok(Some(source_value));
    };
    let end = start + window;
    match length - window {
        0 => return Ok(Some(Value::Null)),
        1 => {
            let left = vm.heap().delegate_entry(source, if start == 0 { end } else { 0 });
            return Ok(Some(left.map_or(Value::Null, Value::Object)));
        }
        _ => {}
    }
    let list = joined_entries(vm, &[(source, 0..start), (source, end..length)]).ok_or(Trap::OutOfMemory)?;
    let type_id = vm.heap().delegate_type_id(source);
    let reference = vm.heap_mut().try_alloc_delegate_list(list, type_id).ok_or(Trap::OutOfMemory)?;
    Ok(Some(Value::Object(reference)))
}

/// Whether `count` entries of two delegates' invocation lists, each list read from its own start, are bound alike,
/// one for one.
fn same_entries(vm: &Vm, a: (ObjectRef, usize), b: (ObjectRef, usize), count: usize) -> bool {
    let entry = |(delegate, start): (ObjectRef, usize), offset| vm.heap().delegate_entry(delegate, start + offset);
    (0..count).all(|offset| {
        matches!((entry(a, offset), entry(b, offset)), (Some(a), Some(b)) if vm.heap().bound_alike(a, b))
    })
}

/// Whether two operands are EQUAL DELEGATES, the one rule behind `==`, `!=` and `Equals`: of the
/// same type, with invocation lists that match entry for entry -- the same method, bound to the
/// same target by reference identity, or to none for a static method -- in the same order.
/// `delegate_remove` matches entries by the same pair. Two separately-constructed `new A(M)` are
/// equal; `null` against `null` is equal (two empty lists); `null` against any delegate is not.
///
fn delegates_equal(vm: &Vm, a: Option<&Value>, b: Option<&Value>) -> bool {
    let (a, b) = match (delegate_operand(vm, a), delegate_operand(vm, b)) {
        (Some(a), Some(b)) => (a, b),
        (a, b) => return a == b,
    };
    let length = vm.heap().delegate_length(a);
    a == b
        || of_one_type(vm, a, b)
            && length == vm.heap().delegate_length(b)
            && same_entries(vm, (a, 0), (b, 0), length.unwrap_or(0))
}

/// `System.Delegate.op_Equality` (`a == b` on delegates): [`delegates_equal`].
///
/// # Errors
/// Never errors.
pub fn delegate_equals(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from(delegates_equal(vm, args.first(), args.get(1))))))
}

/// `System.Delegate.op_Inequality`: the complement of [`delegate_equals`].
///
/// # Errors
/// Never errors.
pub fn delegate_not_equals(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from(!delegates_equal(vm, args.first(), args.get(1))))))
}

/// `System.Delegate.Equals(object)` and `System.MulticastDelegate.Equals(object)`: whether `obj`
/// is a delegate equal to the receiver by [`delegates_equal`]. Anything that is not a delegate --
/// null, a string, any other object -- is not equal to one.
///
/// # Errors
/// Never errors.
pub fn delegate_equals_object(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let other_is_delegate = match args.get(1) {
        Some(Value::Object(reference)) => vm.heap().delegate_length(*reference).is_some(),
        _ => false,
    };
    let equal = other_is_delegate && delegates_equal(vm, args.first(), args.get(1));
    Ok(Some(Value::Int32(i32::from(equal))))
}

/// `System.Delegate.GetHashCode()` and `System.MulticastDelegate.GetHashCode()`: a hash of the
/// invocation list's METHODS, in order.
///
///
/// # Errors
/// Never errors.
pub fn delegate_get_hash_code(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let mut hash = FNV_OFFSET;
    if let Some(delegate) = delegate_operand(vm, args.first()) {
        let heap = vm.heap();
        for index in 0..heap.delegate_length(delegate).unwrap_or(0) {
            let entry = heap.delegate_entry(delegate, index).and_then(|entry| heap.delegate_method(entry));
            hash = fnv_mix(hash, entry.map_or(0, |(_, method)| method as i32));
        }
    }
    Ok(Some(Value::Int32(hash as i32)))
}

/// The core of `System.Delegate.Target`, `Delegate.TargetOf(Delegate)`: the object whose method the delegate calls,
/// or null when the method is static. A delegate with several entries answers for the last one.
///
/// # Errors
/// Never errors; an argument that is no delegate answers null.
pub fn delegate_target(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let heap = vm.heap();
    let last = delegate_operand(vm, args.first())
        .and_then(|delegate| heap.delegate_entry(delegate, heap.delegate_length(delegate)?.checked_sub(1)?))
        .and_then(|entry| heap.delegate_method(entry));
    Ok(Some(last.map_or(Value::Null, |(target, _)| target.clone())))
}

/// The core of `System.Delegate.GetInvocationList`, `Delegate.Entries(Delegate, Delegate[])`: how many entries the
/// delegate's invocation list has. An array that is given gets them, in order, each the object that the program
/// combined.
///
/// # Errors
/// Never errors; an argument that is no delegate has no entries.
pub fn delegate_entries(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(delegate) = delegate_operand(vm, args.first()) else {
        return Ok(Some(Value::Int32(0)));
    };
    let length = vm.heap().delegate_length(delegate).unwrap_or(0);
    if let Some(&Value::Object(into)) = args.get(1) {
        for index in 0..length {
            let entry = vm.heap().delegate_entry(delegate, index).map_or(Value::Null, Value::Object);
            vm.heap_mut().array_set(into, index, entry);
        }
    }
    Ok(Some(Value::Int32(length as i32)))
}

/// Copy the individual bindings of the source into the prototype's delegate
/// type. An entry that is itself bound to Invoke stays a single entry.
///
/// # Errors
/// Reject a malformed prototype or an allocation the heap cannot satisfy.
pub fn delegate_copy_entries(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let invalid = || Trap::TypeMismatch(Opcode::Call);
    let prototype = delegate_operand(vm, args.first()).ok_or_else(invalid)?;
    let type_id = vm.heap().delegate_type_id(prototype);
    let Some((&Value::Object(source), crate::object::INVOKE_OF_TARGET)) = vm.heap().delegate_method(prototype)
    else {
        return Err(invalid());
    };
    let length = vm.heap().delegate_length(source).ok_or_else(invalid)?;
    let mut entries = Vec::new();
    entries.try_reserve_exact(length).map_err(|_| Trap::OutOfMemory)?;
    for index in 0..length {
        let entry = vm.heap().delegate_entry(source, index).ok_or_else(invalid)?;
        let (target, method) = vm.heap().delegate_method(entry).ok_or_else(invalid)?;
        let target = target.clone();
        let copy = vm.heap_mut().try_alloc_delegate(target, method, type_id).ok_or(Trap::OutOfMemory)?;
        if length == 1 {
            return Ok(Some(Value::Object(copy)));
        }
        entries.push(copy);
    }
    let copy = vm.heap_mut().try_alloc_delegate_list(entries, type_id).ok_or(Trap::OutOfMemory)?;
    Ok(Some(Value::Object(copy)))
}

/// `System.Delegate.Clone()`: .NET's shallow copy -- a NEW delegate of the receiver's type over
/// the same invocation list, so it is `Equals` to the receiver and is not the same object.
///
/// # Errors
/// Never errors; a receiver that is not a delegate clones to null.
pub fn delegate_clone(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(delegate) = delegate_operand(vm, args.first()) else {
        return Ok(Some(Value::Null));
    };
    let copy = vm.heap_mut().try_clone_object(delegate).map_err(|Refused| Trap::OutOfMemory)?;
    Ok(Some(copy.map_or(Value::Null, Value::Object)))
}

/// `System.Threading.Interlocked.CompareExchange<T>(ref T location, T value, T comparand)`. The call does it itself, because its
/// location can stand in a frame, which no method here reaches, so this is never run.
///
/// # Errors
/// Always.
pub fn interlocked_compare_exchange(
    _vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Err(Trap::TypeMismatch(Opcode::Call))
}

/// Detaches the call at a suspension point (runtime async draft I.8.4.5).
///
/// # Errors
/// A call outside the interpreter has no stack to detach.
#[cfg(feature = "runtime-async")]
pub fn async_suspend(_vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    Err(Trap::TypeMismatch(Opcode::Call))
}

/// Restores the call that owns a notification (runtime async draft I.8.4.5).
///
/// # Errors
/// A call outside the interpreter has no stack to resume on.
#[cfg(feature = "runtime-async")]
pub fn async_resume(_vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    Err(Trap::TypeMismatch(Opcode::Call))
}

/// `System.GC.SuppressFinalize(object)`: cancels the object's finalization -- the
/// deterministic-cleanup (Dispose) pattern. Present only with the `finalizers` feature; a
/// build without it omits the `System.GC` finalization surface entirely.
///
/// # Errors
/// Never errors (a non-object argument is ignored).
#[cfg(feature = "finalizers")]
pub fn suppress_finalize(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    if let Some(&Value::Object(object)) = args.first() {
        vm.heap_mut().suppress_finalizer(object);
        vm.cancel_pending_finalizer(object);
    }
    Ok(None)
}

/// `System.GC.ReRegisterForFinalize(object)`: re-arms the object's finalization after a
/// prior suppression. Present only with the `finalizers` feature.
///
/// # Errors
/// Never errors (a non-object argument is ignored).
#[cfg(feature = "finalizers")]
pub fn reregister_finalize(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    if let Some(&Value::Object(object)) = args.first() {
        vm.heap_mut().register_finalizer(object);
    }
    Ok(None)
}

/// `System.GC.Collect()`: requests a collection at the next safepoint. Present only with
/// the `gc` feature; a no-GC build omits the `System.GC` class entirely.
///
/// # Errors
/// Never errors.
#[cfg(feature = "gc")]
pub fn gc_collect(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    vm.request_collect();
    Ok(None)
}

/// `System.WeakReference.MakeWeakCell(object)`: allocates a weak cell holding `target` and returns
/// a reference to it. `System.WeakReference` stores the cell by a STRONG reference, so the cell
/// lives with the WeakReference; the collector treats the cell's target weakly. Present only with
/// the `gc` feature (a weak reference is meaningless without a collector).
///
/// # Errors
/// Never errors (a missing argument is treated as a null target).
#[cfg(feature = "gc")]
pub fn weak_make_cell(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let target = args.first().cloned().unwrap_or(Value::Null);
    let cell = vm.heap_mut().alloc_weak(target);
    Ok(Some(Value::Object(cell)))
}

/// `System.WeakReference.ReadWeakCell(object cell)`: the weak cell's current target -- `Null` once
/// the target has been reclaimed (which is what makes `IsAlive` go false).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a weak-cell reference.
#[cfg(feature = "gc")]
pub fn weak_read_cell(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(cell)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    Ok(Some(vm.heap().weak_cell_target(cell).unwrap_or(Value::Null)))
}

/// `System.WeakReference.WriteWeakCell(object cell, object target)`: re-points the weak cell at a
/// new target (the `WeakReference.Target` setter).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the first argument is not a weak-cell reference.
#[cfg(feature = "gc")]
pub fn weak_write_cell(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(cell)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let target = args.get(1).cloned().unwrap_or(Value::Null);
    vm.heap_mut().set_weak_cell_target(cell, target);
    Ok(None)
}

/// `System.Threading.Thread.StartThread`: reads the delegate's bound `(target,
/// method)` pairs, reserves a green-thread id, and asks the scheduler to spawn a thread running them in turn (a
/// thread IS a reified `Session`); returns the id, which the managed `Thread` stores for `Join`.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a delegate over at least one method;
/// [`Trap::OutOfMemory`] when the memory for the list of its methods cannot be had.
pub fn thread_start(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(delegate)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let background = matches!(args.get(1), Some(&Value::Int32(flag)) if flag != 0);
    let invocations = vm
        .heap()
        .delegate_invocations(delegate)
        .map_err(|_| Trap::OutOfMemory)?
        .ok_or(Trap::TypeMismatch(Opcode::Call))?;
    if invocations.is_empty() {
        return Err(Trap::TypeMismatch(Opcode::Call));
    }
    // Earlier libraries pass only the delegate and its background flag.
    let owner = match args.get(2) {
        Some(Value::Object(thread)) => Some(*thread),
        None => None,
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let id = vm.alloc_thread_id();
    // Thread.Start needs a positive Int32 and treats a negative result as failure.
    let Ok(managed_id) = i32::try_from(id) else {
        return Ok(Some(Value::Int32(-1)));
    };
    vm.request_thread_spawn(id, invocations, background, owner);
    Ok(Some(Value::Int32(managed_id)))
}

/// The library supplies Main and, on a second call, a new Thread for a runtime thread.
///
/// # Errors
/// [`Trap::TypeMismatch`] if Main is missing or the new object is neither a reference nor null.
pub fn thread_current(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let [Value::Object(main), created] = args else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let created = match created {
        Value::Null => None,
        Value::Object(thread) => Some(*thread),
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let owner = vm.current_thread_object(*main, created, module.finalizer_reset().is_some());
    Ok(Some(owner.map_or(Value::Null, Value::Object)))
}

/// `Lamella.Hardware.PinEvents.StartThread()`: makes the thread that the pin-change callbacks run on, unless the
/// program has it already.
///
/// # Errors
/// [`Trap::OutOfMemory`] where there is no memory for it.
pub fn pin_callback_thread(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    if vm.make_callback_thread() { Ok(None) } else { Err(Trap::OutOfMemory) }
}

/// `System.Threading.Thread.ThreadFinished(int)`: whether thread `id` has run to completion.
///
///
/// It is NOT consumed on read, unlike the timed-park verdict beside it: a thread stays finished and
/// `IsAlive` may be asked any number of times.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an int.
pub fn thread_finished(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(id)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let finished = vm.is_thread_finished(id as u32);
    Ok(Some(Value::Int32(i32::from(finished))))
}

/// `System.Threading.Thread.JoinThread(int)`: blocks the running thread until thread `id` finishes.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an int.
pub fn thread_join(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let id = match args.first() {
        Some(&Value::Int32(id)) => id as u32,
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    vm.request_join(id, None);
    Ok(None)
}

/// `System.Threading.Thread.JoinThreadTimeout(int, int)`: [`thread_join`] with a DEADLINE. The
/// thread parks on the target exactly as an untimed join does, and is additionally woken once
/// `millisecondsTimeout` has passed.
///
/// It returns nothing, for the same reason the timed `Monitor.Wait` does: this call returns BEFORE
/// the thread parks, and whether the join ended by completion or by deadline is decided at WAKE
/// time. The managed `Join(int)` reads [`monitor_wait_timed_out`] once it resumes -- one verdict for
/// every timed park, since a thread is in exactly one at a time.
///
/// A NEGATIVE timeout is an untimed join, which is `Timeout.Infinite`'s contract and is checked by
/// the managed caller before it gets here. A zero timeout still parks and is simply already due, so
/// it behaves as the immediate poll .NET specifies rather than becoming an untimed join.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the arguments are not two ints.
pub fn thread_join_timeout(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (Some(&Value::Int32(id)), Some(&Value::Int32(millis))) = (args.first(), args.get(1)) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let deadline = if millis < 0 {
        None
    } else {
        Some(vm.now_millis().map_or(0, |now| now.saturating_add(millis as u64)))
    };
    vm.request_join(id as u32, deadline);
    Ok(None)
}

/// `System.Threading.Thread.YieldThread()`: cooperatively yields to the scheduler (the body of
/// `Thread.Yield`).
///
/// # Errors
/// Never errors.
pub fn thread_yield(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    vm.request_yield();
    Ok(None)
}

/// `System.Threading.Thread.SleepThread(int)`: blocks the running thread for `millisecondsTimeout`
/// milliseconds (`Thread.Sleep`). Other green threads run meanwhile and the scheduler idle-sleeps the
/// OS thread to the nearest deadline; without a host clock it degrades to a cooperative yield (no
/// real delay). `Timeout.Infinite` (-1) parks the thread for good: nothing wakes it, and the program
/// goes on running its other threads, timers and pin events.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an int.
pub fn thread_sleep(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(millis)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    match u64::try_from(millis) {
        Ok(millis) => vm.request_sleep(millis),
        Err(_) => vm.request_sleep_forever(),
    }
    Ok(None)
}


/// Returned when a socket op parked the thread; the managed caller re-invokes it on wake.
const WOULD_BLOCK: i32 = -1;
/// Returned when a socket op failed; the managed caller throws a `SocketException`.
const SOCK_ERROR: i32 = -2;

/// Decodes a socket-handle argument (a non-negative `int`) at `args[index]`.
fn socket_arg(args: &[Value], index: usize) -> Result<u32, Trap> {
    match args.get(index) {
        Some(&Value::Int32(handle)) => Ok(handle as u32),
        _ => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// Reads a managed `byte[]` IP address (4 octets IPv4 / 16 IPv6, network order) into a byte vector
/// for the seam, which picks the address family from the length.
fn read_addr_bytes(vm: &mut Vm, array: ObjectRef) -> alloc::vec::Vec<u8> {
    let len = vm.heap_mut().array_len(array).unwrap_or(0);
    let mut bytes = alloc::vec![0u8; len];
    for (i, slot) in bytes.iter_mut().enumerate() {
        if let Some(Value::Int32(octet)) = vm.heap_mut().array_get(array, i) {
            *slot = octet as u8;
        }
    }
    bytes
}

/// `Socket.ConnectStart(int addr, int port)`: opens a TCP socket and begins connecting (IPv4, host
/// byte order). Returns the socket handle (>= 0) immediately, or `SOCK_ERROR`; the managed caller then
/// loops on `ConnectPoll` until the connection completes.
pub fn socket_connect_start(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(addr_array)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(port)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let addr = read_addr_bytes(vm, addr_array);
    let result = match vm.net_backend() {
        Some(backend) => backend.tcp_connect(&addr, port as u16),
        None => return Ok(Some(Value::Int32(SOCK_ERROR))),
    };
    Ok(Some(Value::Int32(match result {
        NetResult::Ready(handle) => handle as i32,
        _ => SOCK_ERROR,
    })))
}

/// `Socket.ConnectPoll(int handle)`: `0` connected, `WOULD_BLOCK` still connecting (the thread parks
/// for writability), `SOCK_ERROR` the connect failed.
pub fn socket_connect_poll(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let result = match vm.net_backend() {
        Some(backend) => backend.connect_check(handle),
        None => return Ok(Some(Value::Int32(SOCK_ERROR))),
    };
    Ok(Some(Value::Int32(match result {
        NetResult::Ready(()) => 0,
        NetResult::WouldBlock => {
            vm.request_block_on_io(handle, Interest::Write);
            WOULD_BLOCK
        }
        NetResult::Error => SOCK_ERROR,
    })))
}

/// `Socket.ListenStart(int addr, int port, int backlog)`: binds a TCP listener (port 0 = ephemeral)
/// and begins listening. Returns the listener handle (>= 0) or `SOCK_ERROR`.
pub fn socket_listen(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(addr_array)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(port)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(backlog)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let addr = read_addr_bytes(vm, addr_array);
    let result = match vm.net_backend() {
        Some(backend) => backend.tcp_listen(&addr, port as u16, backlog),
        None => return Ok(Some(Value::Int32(SOCK_ERROR))),
    };
    Ok(Some(Value::Int32(match result {
        NetResult::Ready(handle) => handle as i32,
        _ => SOCK_ERROR,
    })))
}

/// `Socket.AcceptPoll(int listener)`: a newly accepted connection's handle (>= 0), `WOULD_BLOCK` (no
/// connection pending -- the thread parks for readability), or `SOCK_ERROR`.
pub fn socket_accept(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let listener = socket_arg(args, 0)?;
    let result = match vm.net_backend() {
        Some(backend) => backend.accept(listener),
        None => return Ok(Some(Value::Int32(SOCK_ERROR))),
    };
    Ok(Some(Value::Int32(match result {
        NetResult::Ready(handle) => handle as i32,
        NetResult::WouldBlock => {
            vm.request_block_on_io(listener, Interest::Read);
            WOULD_BLOCK
        }
        NetResult::Error => SOCK_ERROR,
    })))
}

/// `Socket.SendPoll(int handle, byte[] buffer, int offset, int count)`: bytes sent (>= 0),
/// `WOULD_BLOCK` (the send buffer is full -- the thread parks for writability), or `SOCK_ERROR`.
pub fn socket_send(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(offset)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(count)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let result = {
        let (heap, backend) = vm.heap_and_net();
        let Some(backend) = backend else {
            return Ok(Some(Value::Int32(SOCK_ERROR)));
        };
        match heap.array_u8_slice(array, offset, count) {
            Some(segment) => backend.send(handle, segment),
            None => {
                let mut buf = alloc::vec![0u8; count];
                for (i, slot) in buf.iter_mut().enumerate() {
                    if let Some(Value::Int32(byte)) = heap.array_get(array, offset + i) {
                        *slot = byte as u8;
                    }
                }
                backend.send(handle, &buf)
            }
        }
    };
    Ok(Some(Value::Int32(match result {
        NetResult::Ready(n) => n as i32,
        NetResult::WouldBlock => {
            vm.request_block_on_io(handle, Interest::Write);
            WOULD_BLOCK
        }
        NetResult::Error => SOCK_ERROR,
    })))
}

/// `Socket.ReceivePoll(int handle, byte[] buffer, int offset, int count)`: bytes received (>= 0; `0`
/// = the peer closed cleanly), `WOULD_BLOCK` (no data yet -- the thread parks for readability), or
/// `SOCK_ERROR`.
pub fn socket_recv(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(offset)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(count)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let result = {
        let (heap, backend) = vm.heap_and_net();
        let Some(backend) = backend else {
            return Ok(Some(Value::Int32(SOCK_ERROR)));
        };
        match heap.array_u8_slice_mut(array, offset, count) {
            Some(segment) => backend.recv(handle, segment),
            None => {
                let mut buf = alloc::vec![0u8; count];
                let result = backend.recv(handle, &mut buf);
                if let NetResult::Ready(n) = result {
                    for i in 0..n {
                        heap.array_set(array, offset + i, Value::Int32(i32::from(buf[i])));
                    }
                }
                result
            }
        }
    };
    match result {
        NetResult::Ready(n) => Ok(Some(Value::Int32(n as i32))),
        NetResult::WouldBlock => {
            vm.request_block_on_io(handle, Interest::Read);
            Ok(Some(Value::Int32(WOULD_BLOCK)))
        }
        NetResult::Error => Ok(Some(Value::Int32(SOCK_ERROR))),
    }
}

/// `Socket.LocalPort(int handle)`: the local port the socket/listener is bound to, or `-1`.
pub fn socket_local_port(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let port = match vm.net_backend() {
        Some(backend) => backend.local_port(handle),
        None => None,
    };
    Ok(Some(Value::Int32(port.map_or(-1, i32::from))))
}

/// `Socket.UdpMaxDatagram(int handle)`: the largest datagram the network backend can deliver on the
/// socket (`NetBackend::udp_max_datagram`), which `UdpClient` sizes its receive buffer by. With no
/// backend installed it answers 65,536, every UDP payload -- the managed default's own answer.
pub fn socket_udp_max_datagram(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let size = match vm.net_backend() {
        Some(backend) => backend.udp_max_datagram(handle),
        None => 65_536,
    };
    Ok(Some(Value::Int32(i32::try_from(size).unwrap_or(i32::MAX))))
}

/// `Socket.CloseSocket(int handle)`: closes a socket or listener and releases its handle. Any
/// timeouts installed for the handle are dropped with it, in every direction, so a recycled
/// handle starts with the infinite default.
pub fn socket_close(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    vm.forget_socket_timeouts(handle);
    if let Some(backend) = vm.net_backend() {
        backend.close(handle);
    }
    Ok(None)
}

/// `Socket.SetRecvTimeout(int handle, int millis)`: installs the socket's receive timeout (the
/// `Socket.ReceiveTimeout` / SO_RCVTIMEO shape; 0 = infinite, the default). The runtime bounds a
/// `Read`-interest park by the deadline so a silent peer cannot park the thread forever; the woken
/// receive op re-polls, still sees WouldBlock, and the MANAGED receive loop owns the expiry
/// decision (its `SocketException`).
pub fn socket_set_recv_timeout(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Int32(millis)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    vm.set_recv_timeout(handle, millis.max(0) as u32);
    Ok(None)
}

/// `Socket.UdpBind(byte[] addr, int port)`: opens a UDP socket bound to `addr:port`. Returns the
/// handle (>= 0) or `SOCK_ERROR`.
pub fn socket_udp_bind(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(addr_array)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(port)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let addr = read_addr_bytes(vm, addr_array);
    let result = match vm.net_backend() {
        Some(backend) => backend.udp_bind(&addr, port as u16),
        None => return Ok(Some(Value::Int32(SOCK_ERROR))),
    };
    Ok(Some(Value::Int32(match result {
        NetResult::Ready(handle) => handle as i32,
        _ => SOCK_ERROR,
    })))
}

/// `Socket.UdpSendTo(int handle, byte[] buffer, int offset, int count, byte[] addr, int port)`: sends
/// one datagram. Returns bytes sent (>= 0), `WOULD_BLOCK`, or `SOCK_ERROR`.
pub fn socket_udp_send_to(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(offset)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(count)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(addr_array)) = args.get(4) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(port)) = args.get(5) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let addr = read_addr_bytes(vm, addr_array);
    let result = {
        let (heap, backend) = vm.heap_and_net();
        let Some(backend) = backend else {
            return Ok(Some(Value::Int32(SOCK_ERROR)));
        };
        match heap.array_u8_slice(array, offset, count) {
            Some(segment) => backend.udp_send_to(handle, segment, &addr, port as u16),
            None => {
                let mut buf = alloc::vec![0u8; count];
                for (i, slot) in buf.iter_mut().enumerate() {
                    if let Some(Value::Int32(byte)) = heap.array_get(array, offset + i) {
                        *slot = byte as u8;
                    }
                }
                backend.udp_send_to(handle, &buf, &addr, port as u16)
            }
        }
    };
    Ok(Some(Value::Int32(match result {
        NetResult::Ready(n) => n as i32,
        NetResult::WouldBlock => {
            vm.request_block_on_io(handle, Interest::Write);
            WOULD_BLOCK
        }
        NetResult::Error => SOCK_ERROR,
    })))
}

/// `Socket.UdpReceiveFrom(int handle, byte[] buffer, int offset, int count, byte[] senderAddr,
/// int[] senderMeta)`: receives one datagram, writing the sender's address octets into `senderAddr`
/// and `[addrLen, port]` into `senderMeta`. Returns bytes received (>= 0; the datagram is truncated to
/// `count`), `WOULD_BLOCK`, or `SOCK_ERROR`.
pub fn socket_udp_recv_from(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(offset)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(count)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(sender_addr_array)) = args.get(4) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(sender_meta_array)) = args.get(5) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let mut sender = alloc::vec![0u8; 16];
    let result = {
        let (heap, backend) = vm.heap_and_net();
        let Some(backend) = backend else {
            return Ok(Some(Value::Int32(SOCK_ERROR)));
        };
        match heap.array_u8_slice_mut(array, offset, count) {
            Some(segment) => backend.udp_recv_from(handle, segment, &mut sender),
            None => {
                let mut buf = alloc::vec![0u8; count];
                let result = backend.udp_recv_from(handle, &mut buf, &mut sender);
                if let NetResult::Ready((n, _, _)) = result {
                    for i in 0..n {
                        heap.array_set(array, offset + i, Value::Int32(i32::from(buf[i])));
                    }
                }
                result
            }
        }
    };
    match result {
        NetResult::Ready((n, addr_len, port)) => {
            for i in 0..addr_len {
                vm.heap_mut()
                    .array_set(sender_addr_array, i, Value::Int32(i32::from(sender[i])));
            }
            vm.heap_mut()
                .array_set(sender_meta_array, 0, Value::Int32(addr_len as i32));
            vm.heap_mut()
                .array_set(sender_meta_array, 1, Value::Int32(i32::from(port)));
            Ok(Some(Value::Int32(n as i32)))
        }
        NetResult::WouldBlock => {
            vm.request_block_on_io(handle, Interest::Read);
            Ok(Some(Value::Int32(WOULD_BLOCK)))
        }
        NetResult::Error => Ok(Some(Value::Int32(SOCK_ERROR))),
    }
}

/// `Dns.ResolveHost(string host, byte[] buffer, int[] lengths)`: resolves `host` to its IP addresses,
/// writing address `i`'s network-order bytes at `buffer[i*16 ..]` and its byte length (4 = IPv4 /
/// 16 = IPv6) into `lengths[i]`, and returning the address count (>= 1) or -1 on failure.
/// `lengths.Length` caps the count (the managed side sizes both arrays at 16 bytes per slot). The
/// managed `Dns` builds an `IPAddress[]`, so BOTH families and multiple addresses surface.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `host` is not a string or the buffers are not arrays.
pub fn dns_resolve_host(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let host = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let Some(&Value::Object(buffer)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(lengths)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let addresses = match vm.net_backend() {
        Some(backend) => backend.resolve(&host),
        None => alloc::vec::Vec::new(),
    };
    if addresses.is_empty() {
        return Ok(Some(Value::Int32(-1)));
    }
    let capacity = vm.heap_mut().array_len(lengths).unwrap_or(0);
    let count = addresses.len().min(capacity);
    for (i, address) in addresses.iter().take(count).enumerate() {
        for (j, &octet) in address.iter().enumerate() {
            vm.heap_mut()
                .array_set(buffer, i * 16 + j, Value::Int32(i32::from(octet)));
        }
        vm.heap_mut()
            .array_set(lengths, i, Value::Int32(address.len() as i32));
    }
    Ok(Some(Value::Int32(count as i32)))
}


/// Fetches interface `index` (arg 0) from the backend, or `None` (no backend, or `index` out of range).
fn iface_info_arg(vm: &mut Vm, args: &[Value]) -> Option<crate::net::InterfaceInfo> {
    let &Value::Int32(index) = args.first()? else {
        return None;
    };
    let index = u32::try_from(index).ok()?;
    vm.net_backend()?.interface_info(index)
}

/// `NetworkInterface.NetworkAvailable()` -> `1` if any interface has a usable connection, else `0`.
pub fn net_is_available(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let available = match vm.net_backend() {
        Some(backend) => backend.network_available(),
        None => false,
    };
    Ok(Some(Value::Int32(i32::from(available))))
}

/// `NetworkInterface.InterfaceCount()` -> the number of interfaces the backend exposes.
pub fn net_iface_count(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let count = match vm.net_backend() {
        Some(backend) => backend.interface_count(),
        None => 0,
    };
    Ok(Some(Value::Int32(count as i32)))
}

/// `NetworkInterface.OperStatus(int index)` -> the .NET `OperationalStatus` integer (`Unknown` if gone).
pub fn net_iface_oper_status(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let status = iface_info_arg(vm, args)
        .map_or(crate::net::OperStatus::Unknown as i32, |info| info.oper_status as i32);
    Ok(Some(Value::Int32(status)))
}

/// `NetworkInterface.IfaceType(int index)` -> the .NET `NetworkInterfaceType` (IANA ifType) integer.
pub fn net_iface_type(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let kind = iface_info_arg(vm, args)
        .map_or(crate::net::IfaceKind::Unknown as i32, |info| info.kind as i32);
    Ok(Some(Value::Int32(kind)))
}

/// `NetworkInterface.IPv4(int index)` -> the address's four big-endian octets packed (`0` = none).
pub fn net_iface_ipv4(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let packed = iface_info_arg(vm, args).map_or(0, |info| i32::from_be_bytes(info.ipv4));
    Ok(Some(Value::Int32(packed)))
}

/// `NetworkInterface.Ipv4Mask(int index)` -> the subnet mask's four big-endian octets packed.
pub fn net_iface_subnet(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let packed = iface_info_arg(vm, args).map_or(0, |info| i32::from_be_bytes(info.subnet));
    Ok(Some(Value::Int32(packed)))
}

/// `NetworkInterface.Ipv4Gateway(int index)` -> the default gateway's four big-endian octets packed.
pub fn net_iface_gateway(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let packed = iface_info_arg(vm, args).map_or(0, |info| i32::from_be_bytes(info.gateway));
    Ok(Some(Value::Int32(packed)))
}

/// `NetworkInterface.ChangeCount(int which)` -> how many times availability (`which` 0) or an
/// interface's state or address (`which` 1) has changed since the backend was made; `-1` when the
/// backend does not count, or there is none.
pub fn net_change_count(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(which)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let counts = vm.net_backend().and_then(|backend| backend.change_counts());
    let count = match (counts, which) {
        (Some((availability, _)), 0) => availability as i32 & i32::MAX,
        (Some((_, addressing)), 1) => addressing as i32 & i32::MAX,
        _ => -1,
    };
    Ok(Some(Value::Int32(count)))
}

/// `NetworkInterface.IfaceFlags(int index)` -> a bitfield: bit 0 = the address is DHCP-configured.
pub fn net_iface_flags(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let flags = iface_info_arg(vm, args).map_or(0, |info| i32::from(info.dhcp_enabled));
    Ok(Some(Value::Int32(flags)))
}


/// The bytes of a Wi-Fi state report: link, kind in force, source, flags (bit 0 a signal strength,
/// bit 1 a channel, bit 2 an access point, bit 3 a last failure, bit 4 an ended join), the name's
/// length, the channel, the signal (`i16`), the access point (6), the last failure's kind, the join's
/// outcome, the join's number (`u32`), the detail line's length, the name (32), the detail line.
#[cfg(feature = "wifi")]
pub const WIFI_STATE_LEN: usize = 256;
/// The longest detail line a report carries, in bytes of UTF-8.
#[cfg(feature = "wifi")]
pub const WIFI_DETAIL_MAX: usize = WIFI_STATE_LEN - 53;
/// The bytes of a stored-network report: the kinds, the reconnection, the boot setting, the name's
/// length, the name (32).
#[cfg(feature = "wifi")]
pub const WIFI_RECORD_LEN: usize = 36;

/// The bytes of byte-array argument `index`, copied out; empty for a null array.
#[cfg(feature = "wifi")]
fn byte_array_arg(vm: &mut Vm, args: &[Value], index: usize) -> Result<Vec<u8>, Trap> {
    match args.get(index) {
        Some(Value::Null) => Ok(Vec::new()),
        Some(&Value::Object(array)) => {
            let heap = vm.heap_mut();
            let len = heap.array_len(array).unwrap_or(0);
            if let Some(bytes) = heap.array_u8_slice(array, 0, len) {
                return Ok(bytes.to_vec());
            }
            Ok((0..len)
                .map(|i| match heap.array_get(array, i) {
                    Some(Value::Int32(byte)) => byte as u8,
                    _ => 0,
                })
                .collect())
        }
        _ => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// Overwrites a copy of a secret before it is freed.
#[cfg(feature = "wifi")]
fn wipe_bytes(bytes: &mut Vec<u8>) {
    bytes.fill(0);
    core::hint::black_box(&bytes);
}

/// Writes `bytes` into the byte array that argument `index` names, as far as it reaches. Returns the
/// count written.
#[cfg(feature = "wifi")]
fn fill_byte_array(vm: &mut Vm, args: &[Value], index: usize, bytes: &[u8]) -> Result<usize, Trap> {
    let Some(&Value::Object(array)) = args.get(index) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let heap = vm.heap_mut();
    let count = bytes.len().min(heap.array_len(array).unwrap_or(0));
    if let Some(slot) = heap.array_u8_slice_mut(array, 0, count) {
        slot.copy_from_slice(&bytes[..count]);
    } else {
        for (i, &byte) in bytes[..count].iter().enumerate() {
            heap.array_set(array, i, Value::Int32(i32::from(byte)));
        }
    }
    Ok(count)
}

/// Integer argument `index`.
#[cfg(feature = "wifi")]
fn int_arg(args: &[Value], index: usize) -> Result<i32, Trap> {
    match args.get(index) {
        Some(&Value::Int32(value)) => Ok(value),
        _ => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// The radio the backend lends, or `None`.
#[cfg(feature = "wifi")]
fn wifi_of(vm: &mut Vm) -> Option<&mut dyn crate::net::wifi::WifiControl> {
    vm.net_backend()?.wifi()
}

/// `WiFiNative.Radio()` -> bit 0 a radio is present, bit 1 its firmware has said whether it runs
/// WPA3, bit 2 it does; 0 with no radio.
#[cfg(feature = "wifi")]
pub fn wifi_radio(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    let bits = wifi_of(vm).map_or(0, |wifi| {
        let radio = wifi.radio();
        i32::from(radio.present) | radio.wpa3.map_or(0, |wpa3| 2 | (i32::from(wpa3) << 2))
    });
    Ok(Some(Value::Int32(bits)))
}

/// `WiFiNative.JoinStart(byte[] ssid, byte[] secret, int security, int reconnection)` -> the join's
/// number, or 0 with no radio.
#[cfg(feature = "wifi")]
pub fn wifi_join_start(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let ssid = byte_array_arg(vm, args, 0)?;
    let mut secret = byte_array_arg(vm, args, 1)?;
    let security = int_arg(args, 2)?;
    let reconnection = crate::net::wifi::Reconnection::from_code(int_arg(args, 3)?)
        .unwrap_or(crate::net::wifi::Reconnection::Automatic);
    let join = wifi_of(vm).map_or(0, |wifi| {
        wifi.join_start(crate::net::wifi::JoinRequest {
            ssid: &ssid,
            secret: &secret,
            security: security as u8,
            reconnection,
        })
    });
    wipe_bytes(&mut secret);
    Ok(Some(Value::Int32(join as i32)))
}

/// `WiFiNative.JoinStored()` -> the join's number; 0 when no network is stored; -1 with no radio.
#[cfg(feature = "wifi")]
pub fn wifi_join_stored(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    let join = wifi_of(vm).map_or(-1, |wifi| wifi.join_stored().map_or(0, |join| join as i32));
    Ok(Some(Value::Int32(join)))
}

/// `WiFiNative.Disconnect()`.
#[cfg(feature = "wifi")]
pub fn wifi_disconnect(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    if let Some(wifi) = wifi_of(vm) {
        wifi.disconnect();
    }
    Ok(None)
}

/// `WiFiNative.State(byte[] report)` -> the bytes of the report written ([`WIFI_STATE_LEN`]), or 0
/// with no radio.
#[cfg(feature = "wifi")]
pub fn wifi_state(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(state) = wifi_of(vm).map(|wifi| wifi.state()) else {
        return Ok(Some(Value::Int32(0)));
    };
    let mut report = [0u8; WIFI_STATE_LEN];
    report[0] = state.link as u8;
    report[1] = state.security;
    report[2] = state.source as u8;
    let mut flags = 0u8;
    if let Some(rssi) = state.rssi {
        flags |= 1;
        report[6..8].copy_from_slice(&rssi.to_le_bytes());
    }
    if let Some(channel) = state.channel {
        flags |= 2;
        report[5] = channel;
    }
    if let Some(bssid) = state.bssid {
        flags |= 4;
        report[8..14].copy_from_slice(&bssid);
    }
    let mut detail: &[u8] = &[];
    if let Some(failure) = &state.last_failure {
        flags |= 8;
        report[14] = failure.status as u8;
        let mut end = failure.detail.len().min(WIFI_DETAIL_MAX);
        while !failure.detail.is_char_boundary(end) {
            end -= 1;
        }
        detail = &failure.detail.as_bytes()[..end];
    }
    if let Some(outcome) = state.join_outcome {
        flags |= 16;
        report[15] = outcome as u8;
    }
    report[3] = flags;
    let ssid_len = state.ssid.len().min(crate::net::wifi::SSID_MAX);
    report[4] = ssid_len as u8;
    report[16..20].copy_from_slice(&state.join.to_le_bytes());
    report[20] = detail.len() as u8;
    report[21..21 + ssid_len].copy_from_slice(&state.ssid[..ssid_len]);
    report[53..53 + detail.len()].copy_from_slice(detail);
    let written = fill_byte_array(vm, args, 0, &report)?;
    Ok(Some(Value::Int32(written as i32)))
}

/// `WiFiNative.RecordRead(byte[] report)` -> the bytes of the report written ([`WIFI_RECORD_LEN`]),
/// or 0 when no network is stored or there is no radio. Never the secret.
#[cfg(feature = "wifi")]
pub fn wifi_record_read(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(stored) = wifi_of(vm).and_then(|wifi| wifi.record_read()) else {
        return Ok(Some(Value::Int32(0)));
    };
    let mut report = [0u8; WIFI_RECORD_LEN];
    report[0] = stored.security;
    report[1] = stored.reconnection as u8;
    report[2] = stored.boot as u8;
    let ssid_len = stored.ssid.len().min(crate::net::wifi::SSID_MAX);
    report[3] = ssid_len as u8;
    report[4..4 + ssid_len].copy_from_slice(&stored.ssid[..ssid_len]);
    let written = fill_byte_array(vm, args, 0, &report)?;
    Ok(Some(Value::Int32(written as i32)))
}

/// A record write's outcome as the library reads it: 0 failed (and with no radio), 1 written,
/// 2 unchanged, 3 no network stored.
#[cfg(feature = "wifi")]
fn record_write_code(write: crate::net::wifi::RecordWrite) -> i32 {
    match write {
        crate::net::wifi::RecordWrite::Failed => 0,
        crate::net::wifi::RecordWrite::Written => 1,
        crate::net::wifi::RecordWrite::Unchanged => 2,
        crate::net::wifi::RecordWrite::NoRecord => 3,
    }
}

/// `WiFiNative.RecordWrite(byte[] ssid, byte[] secret, int security, int reconnection)` -> the
/// write's outcome code.
#[cfg(feature = "wifi")]
pub fn wifi_record_write(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let ssid = byte_array_arg(vm, args, 0)?;
    let mut secret = byte_array_arg(vm, args, 1)?;
    let security = int_arg(args, 2)?;
    let reconnection = crate::net::wifi::Reconnection::from_code(int_arg(args, 3)?)
        .unwrap_or(crate::net::wifi::Reconnection::Automatic);
    let code = wifi_of(vm).map_or(0, |wifi| {
        record_write_code(wifi.record_write(crate::net::wifi::JoinRequest {
            ssid: &ssid,
            secret: &secret,
            security: security as u8,
            reconnection,
        }))
    });
    wipe_bytes(&mut secret);
    Ok(Some(Value::Int32(code)))
}

/// `WiFiNative.RecordSetBoot(int boot)` -> the write's outcome code.
#[cfg(feature = "wifi")]
pub fn wifi_record_set_boot(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(boot) = crate::net::wifi::BootConnection::from_code(int_arg(args, 0)?) else {
        return Ok(Some(Value::Int32(0)));
    };
    let code = wifi_of(vm).map_or(0, |wifi| record_write_code(wifi.record_set_boot(boot)));
    Ok(Some(Value::Int32(code)))
}

/// `WiFiNative.RecordClear()` -> 1 once the storage holds no network, 0 otherwise.
#[cfg(feature = "wifi")]
pub fn wifi_record_clear(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    let cleared = wifi_of(vm).is_some_and(|wifi| wifi.record_clear());
    Ok(Some(Value::Int32(i32::from(cleared))))
}


/// The `i32` a unit fs result crosses the seam as: `0` for success, the error code otherwise.
fn fs_unit_code(result: crate::fs::FsResult<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(error) => error.code(),
    }
}

/// `NativeFs.Open(string path, int mode, int access)`: opens/creates per the managed
/// `FileMode`/`FileAccess`, returning the handle or a negative error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `path` is not a string or the codes are not ints.
pub fn fs_open(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let path = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let (Some(&Value::Int32(mode)), Some(&Value::Int32(access))) = (args.get(1), args.get(2))
    else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (Some(mode), Some(access)) = (
        crate::fs::FileMode::from_i32(mode),
        crate::fs::FileAccess::from_i32(access),
    ) else {
        return Ok(Some(Value::Int32(crate::fs::FsError::InvalidPath.code())));
    };
    let code = match vm.mounts().open(&path, mode, access) {
        Ok(handle) => handle as i32,
        Err(error) => error.code(),
    };
    Ok(Some(Value::Int32(code)))
}

/// The non-negative `u32` handle of an fs argument.
fn fs_handle_arg(args: &[Value], index: usize) -> Result<u32, Trap> {
    match args.get(index) {
        Some(&Value::Int32(handle)) if handle >= 0 => Ok(handle as u32),
        _ => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// `NativeFs.Read(int handle, byte[] buffer, int offset, int count)`: reads at the file
/// position into the slice, returning the bytes read (`0` = end of file) or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on non-int/array arguments.
pub fn fs_read(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = fs_handle_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (Some(&Value::Int32(offset)), Some(&Value::Int32(count))) = (args.get(2), args.get(3))
    else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let code = {
        let (heap, mounts) = vm.heap_and_mounts();
        match heap.array_u8_slice_mut(array, offset, count) {
            Some(segment) => match mounts.read(handle, segment) {
                Ok(n) => n as i32,
                Err(error) => error.code(),
            },
            None => {
                let mut buf = alloc::vec![0u8; count];
                match mounts.read(handle, &mut buf) {
                    Ok(n) => {
                        for (i, &byte) in buf.iter().take(n).enumerate() {
                            heap.array_set(array, offset + i, Value::Int32(i32::from(byte)));
                        }
                        n as i32
                    }
                    Err(error) => error.code(),
                }
            }
        }
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeFs.Write(int handle, byte[] buffer, int offset, int count)`: writes the slice at
/// the file position, returning the bytes written or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on non-int/array arguments.
pub fn fs_write(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = fs_handle_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (Some(&Value::Int32(offset)), Some(&Value::Int32(count))) = (args.get(2), args.get(3))
    else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let code = {
        let (heap, mounts) = vm.heap_and_mounts();
        match heap.array_u8_slice(array, offset, count) {
            Some(segment) => match mounts.write(handle, segment) {
                Ok(n) => n as i32,
                Err(error) => error.code(),
            },
            None => {
                let mut buf = alloc::vec![0u8; count];
                for (i, slot) in buf.iter_mut().enumerate() {
                    let Some(Value::Int32(byte)) = heap.array_get(array, offset + i) else {
                        return Err(Trap::TypeMismatch(Opcode::Call));
                    };
                    *slot = byte as u8;
                }
                match mounts.write(handle, &buf) {
                    Ok(n) => n as i32,
                    Err(error) => error.code(),
                }
            }
        }
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeFs.Seek(int handle, long offset, int origin)`: moves the position (origin 0 =
/// begin / 1 = current / 2 = end), returning the new absolute position or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on malformed arguments.
pub fn fs_seek(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = fs_handle_arg(args, 0)?;
    let Some(&Value::Int64(offset)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(origin)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let code = match vm.mounts().seek(handle, offset, origin) {
        Ok(position) => position,
        Err(error) => i64::from(error.code()),
    };
    Ok(Some(Value::Int64(code)))
}

/// `NativeFs.Length(int handle)`: the file's byte length, or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on a malformed handle.
pub fn fs_length(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = fs_handle_arg(args, 0)?;
    let code = match vm.mounts().length(handle) {
        Ok(length) => length,
        Err(error) => i64::from(error.code()),
    };
    Ok(Some(Value::Int64(code)))
}

/// `NativeFs.SetLength(int handle, long length)`: truncates or zero-extends; `0` or an
/// error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on malformed arguments.
pub fn fs_set_length(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = fs_handle_arg(args, 0)?;
    let Some(&Value::Int64(length)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let code = fs_unit_code(vm.mounts().set_length(handle, length));
    Ok(Some(Value::Int32(code)))
}

/// `NativeFs.Flush(int handle)`: forces buffered writes out; `0` or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on a malformed handle.
pub fn fs_flush(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = fs_handle_arg(args, 0)?;
    let code = fs_unit_code(vm.mounts().flush(handle));
    Ok(Some(Value::Int32(code)))
}

/// `NativeFs.Close(int handle)`: closes the handle (idempotent, void).
///
/// # Errors
/// [`Trap::TypeMismatch`] on a malformed handle.
pub fn fs_close(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = fs_handle_arg(args, 0)?;
    vm.mounts().close(handle);
    Ok(None)
}

/// `NativeFs.FileExists(string path)` / `NativeFs.DirExists(string path)`: existence tests
/// (a missing backend reports `false` -- the exceptions belong to the mutating operations).
///
/// # Errors
/// [`Trap::TypeMismatch`] if `path` is not a string.
pub fn fs_file_exists(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let path = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let exists = vm.mounts().file_exists(&path);
    Ok(Some(Value::Int32(i32::from(exists))))
}

/// See [`fs_file_exists`].
///
/// # Errors
/// [`Trap::TypeMismatch`] if `path` is not a string.
pub fn fs_dir_exists(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let path = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let exists = vm.mounts().dir_exists(&path);
    Ok(Some(Value::Int32(i32::from(exists))))
}

/// `NativeFs.DeleteFile(string path)`: deletes a file (missing file = success, matching
/// `File.Delete`); `0` or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `path` is not a string.
pub fn fs_delete_file(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let path = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let code = fs_unit_code(vm.mounts().delete_file(&path));
    Ok(Some(Value::Int32(code)))
}

/// `NativeFs.CreateDir(string path)`: creates the directory + missing parents; `0` or an
/// error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `path` is not a string.
pub fn fs_create_dir(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let path = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let code = fs_unit_code(vm.mounts().create_dir(&path));
    Ok(Some(Value::Int32(code)))
}

/// `NativeFs.DeleteDir(string path, bool recursive)`: deletes a directory (empty-only
/// unless recursive); `0` or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on malformed arguments.
pub fn fs_delete_dir(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let path = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let Some(&Value::Int32(recursive)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let code = fs_unit_code(vm.mounts().delete_dir(&path, recursive != 0));
    Ok(Some(Value::Int32(code)))
}

/// `NativeFs.Move(string from, string to)`: renames/moves a file or directory; `0` or an
/// error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] if either path is not a string.
pub fn fs_move(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let from = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let to = string_value(vm, args.get(1)).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let code = fs_unit_code(vm.mounts().move_entry(&from, &to));
    Ok(Some(Value::Int32(code)))
}

/// `NativeFs.List(string path, bool dirsOnly)`: the directory's entry NAMES (files or
/// subdirectories per the filter) as a `string[]`, or `null` on failure -- the managed
/// `Directory.GetFiles`/`GetDirectories` maps null to the right exception (probing
/// `DirExists` for the type) and joins the names onto the query path itself.
///
/// # Errors
/// [`Trap::TypeMismatch`] on malformed arguments.
pub fn fs_list(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let path = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let Some(&Value::Int32(dirs_only)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let entries = match vm.mounts().list_dir(&path) {
        Ok(entries) => entries,
        Err(_) => return Ok(Some(Value::Null)),
    };
    let mut names: Vec<Value> = Vec::new();
    for entry in entries {
        if entry.is_dir == (dirs_only != 0) {
            let name = text_ref(vm, &entry.name)?;
            names.push(Value::Object(name));
        }
    }
    let array = vm.heap_mut().try_alloc_array(names).ok_or(Trap::OutOfMemory)?;
    Ok(Some(Value::Object(array)))
}

/// Allocates a managed `string[]` from owned Rust strings -- the shape `DriveInfo.GetDrives` /
/// `GetFileSystems` return across the seam.
///
/// # Errors
/// [`Trap::OutOfMemory`] when the heap cannot hold a string or the array, as [`alloc_str`] answers.
fn alloc_string_array(vm: &mut Vm, names: Vec<String>) -> Result<Value, Trap> {
    let mut values: Vec<Value> = Vec::new();
    values.try_reserve_exact(names.len()).map_err(|_| Trap::OutOfMemory)?;
    for name in names {
        let handle = text_ref(vm, &name)?;
        values.push(Value::Object(handle));
    }
    vm.heap_mut().try_alloc_array(values).map(Value::Object).ok_or(Trap::OutOfMemory)
}

/// The managed `System.IO.DriveInfo` (nanoFramework tier, in the compat assembly) drives these
/// [RuntimeProvided] `NativeDrive` statics over the mount table ([`crate::mount::MountTable`]) -- the
/// SAME table the file family routes through, so a drive IS a mount and its name IS its prefix. Same
/// sentinel discipline: a byte count / handle is `>= 0`, a failure is a negative [`crate::fs::FsError`]
/// the managed layer maps to its exception.
///
/// `NativeDrive.Names()`: the verbatim name of every mounted drive, for `DriveInfo.GetDrives`.
pub fn drive_names(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    let names = vm.mounts().drive_names();
    alloc_string_array(vm, names).map(Some)
}

/// `NativeDrive.Kind(string name)`: the [`crate::mount::DriveType`] code of the mount, or `Unknown`
/// (0) if there is none -- `DriveInfo.DriveType`.
pub fn drive_kind(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let name = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let code = vm
        .mounts()
        .drive_type_of(&name)
        .unwrap_or(crate::mount::DriveType::Unknown)
        .code();
    Ok(Some(Value::Int32(code)))
}

/// `NativeDrive.TotalSize(string name)`: the mount's capacity in bytes, or `0` if it is unmounted or
/// its backend cannot report -- `DriveInfo.TotalSize` (nano shows 0, it does not throw here).
pub fn drive_total_size(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let name = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let size = vm.mounts().total_size_of(&name).unwrap_or(0);
    Ok(Some(Value::Int64(i64::try_from(size).unwrap_or(i64::MAX))))
}

/// `NativeDrive.Format(string name, string fileSystem, uint parameter)`: reformats the mount;
/// `0`, or a negative sentinel (Unsupported -> NotSupportedException, InvalidPath -> ArgumentException,
/// Io -> IOException) -- `DriveInfo.Format`.
pub fn drive_format(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let name = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let file_system = string_value(vm, args.get(1)).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let Some(&Value::Int32(parameter)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let code = fs_unit_code(vm.mounts().reformat(&name, &file_system, parameter as u32));
    Ok(Some(Value::Int32(code)))
}

/// `NativeDrive.FileSystems()`: the format names this build can create -- `DriveInfo.GetFileSystems`.
pub fn drive_filesystems(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let names: Vec<String> = vm.filesystems().iter().cloned().collect();
    alloc_string_array(vm, names).map(Some)
}

/// `NativeDrive.MountRemovableVolumes()`: triggers the BSP auto-mount pass -- `DriveInfo.Mount-
/// RemovableVolumes`. A no-op returning `0` until the auto-mount knob lands, so a nano app compiles
/// and runs unmodified today.
pub fn drive_mount_removable(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let _ = vm;
    Ok(None)
}

/// `NativeStorage.MountRam(string mountPoint, int sizeBytes)`: mounts a fresh RAM-backed volume; `0`
/// or a negative sentinel (Unsupported -> NotSupportedException if no provider, InvalidPath, Io).
pub fn storage_mount_ram(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let prefix = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let Some(&Value::Int32(size)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let code = fs_unit_code(vm.mount_ram(&prefix, size.max(0) as u64));
    Ok(Some(Value::Int32(code)))
}

/// `NativeStorage.MountSdOverSpi(string mountPoint, int busIdentity, int chipSelect)`: brings up the
/// SD card on the named bus and mounts its FAT volume; `0` or a negative sentinel (Unsupported ->
/// NotSupportedException when no provider, no SD-over-SPI support, or no bus by that identity).
///
/// `busIdentity` crosses as an `i32` because the managed tier has no unsigned argument at this rung;
/// it is REINTERPRETED, not converted, so a register base with the top bit set (an address at or
/// above 2 GiB, which several chips use) survives the crossing intact rather than clamping.
pub fn storage_mount_sd_over_spi(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let prefix = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let Some(&Value::Int32(bus_identity)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(chip_select)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let code = fs_unit_code(vm.mount_sd_over_spi(&prefix, bus_identity as u32, chip_select));
    Ok(Some(Value::Int32(code)))
}

/// `NativeSdCard.MountSdOverSpiBus(string mountPoint, int spiBus, int chipSelect)`: the
/// nanoFramework-shaped mount, whose bus is named by NUMBER. Same sentinels as its register-base
/// sibling; the two namespaces stay apart down to the provider.
pub fn storage_mount_sd_over_spi_bus(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let prefix = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let Some(&Value::Int32(bus_number)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(chip_select)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let code = fs_unit_code(vm.mount_sd_over_spi_bus(&prefix, bus_number as u32, chip_select));
    Ok(Some(Value::Int32(code)))
}

/// `NativeStorage.Unmount(string mountPoint)`: removes the mount; `1` if one was removed, else `0`
/// (a stale handle on it then reports Io).
pub fn storage_unmount(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let prefix = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let removed = vm.unmount(&prefix).unwrap_or(false);
    Ok(Some(Value::Int32(i32::from(removed))))
}

/// `NativeStorage.IsMounted(string mountPoint)`: whether a mount exists at that exact prefix.
pub fn storage_is_mounted(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let prefix = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let mounted = vm.mounts().drive_type_of(&prefix).is_some();
    Ok(Some(Value::Int32(i32::from(mounted))))
}


/// The `i32` a unit serial result crosses the seam as: `0` for success, the error code otherwise.
fn serial_unit_code(result: crate::serial::SerialResult<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(error) => error.code(),
    }
}

/// The non-negative `u32` handle of a serial argument.
fn serial_handle_arg(args: &[Value], index: usize) -> Result<u32, Trap> {
    match args.get(index) {
        Some(&Value::Int32(handle)) if handle >= 0 => Ok(handle as u32),
        _ => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// `NativeSerial.Open(string portName, int baudRate, int parity, int dataBits, int stopBits,
/// int handshake)`: opens the port with the frozen line configuration, returning the handle or a
/// negative error code. The five config ints decode to a [`crate::serial::SerialConfig`]; any out
/// of range reports [`crate::serial::SerialError::Io`] rather than guessing a line setting.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `portName` is not a string or a config code is not an int.
pub fn serial_open(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let port_name = string_value(vm, args.first()).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let (
        Some(&Value::Int32(baud)),
        Some(&Value::Int32(parity)),
        Some(&Value::Int32(data_bits)),
        Some(&Value::Int32(stop_bits)),
        Some(&Value::Int32(handshake)),
    ) = (args.get(1), args.get(2), args.get(3), args.get(4), args.get(5))
    else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(config) = crate::serial::config_from_i32(baud, parity, data_bits, stop_bits, handshake)
    else {
        return Ok(Some(Value::Int32(crate::serial::SerialError::Io.code())));
    };
    let code = match vm.serial_backend() {
        Some(backend) => match backend.open(&port_name, &config) {
            Ok(handle) => handle as i32,
            Err(error) => error.code(),
        },
        None => crate::serial::SerialError::Io.code(),
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeSerial.Read(int handle, byte[] buffer, int offset, int count, int timeoutMs)`: reads the
/// available bytes into the slice (waiting up to `timeoutMs` for the first), returning the count
/// read (`0` = timed out with nothing) or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on non-int/array arguments.
pub fn serial_read(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = serial_handle_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (Some(&Value::Int32(offset)), Some(&Value::Int32(count)), Some(&Value::Int32(timeout))) =
        (args.get(2), args.get(3), args.get(4))
    else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let code = {
        let (heap, backend) = vm.heap_and_serial();
        let Some(backend) = backend else {
            return Ok(Some(Value::Int32(crate::serial::SerialError::Io.code())));
        };
        match heap.array_u8_slice_mut(array, offset, count) {
            Some(segment) => match backend.read(handle, segment, timeout) {
                Ok(n) => n as i32,
                Err(error) => error.code(),
            },
            None => {
                let mut buf = alloc::vec![0u8; count];
                match backend.read(handle, &mut buf, timeout) {
                    Ok(n) => {
                        for (i, &byte) in buf.iter().take(n).enumerate() {
                            heap.array_set(array, offset + i, Value::Int32(i32::from(byte)));
                        }
                        n as i32
                    }
                    Err(error) => error.code(),
                }
            }
        }
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeSerial.Write(int handle, byte[] buffer, int offset, int count, int timeoutMs)`: writes
/// the slice (waiting up to `timeoutMs` for room), returning the bytes accepted or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on non-int/array arguments.
pub fn serial_write(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = serial_handle_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (Some(&Value::Int32(offset)), Some(&Value::Int32(count)), Some(&Value::Int32(timeout))) =
        (args.get(2), args.get(3), args.get(4))
    else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let code = {
        let (heap, backend) = vm.heap_and_serial();
        let Some(backend) = backend else {
            return Ok(Some(Value::Int32(crate::serial::SerialError::Io.code())));
        };
        match heap.array_u8_slice(array, offset, count) {
            Some(segment) => match backend.write(handle, segment, timeout) {
                Ok(n) => n as i32,
                Err(error) => error.code(),
            },
            None => {
                let mut buf = alloc::vec![0u8; count];
                for (i, slot) in buf.iter_mut().enumerate() {
                    let Some(Value::Int32(byte)) = heap.array_get(array, offset + i) else {
                        return Err(Trap::TypeMismatch(Opcode::Call));
                    };
                    *slot = byte as u8;
                }
                match backend.write(handle, &buf, timeout) {
                    Ok(n) => n as i32,
                    Err(error) => error.code(),
                }
            }
        }
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeSerial.BytesToRead(int handle)`: bytes waiting in the receive buffer, or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on a malformed handle.
pub fn serial_bytes_to_read(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = serial_handle_arg(args, 0)?;
    let code = match vm.serial_backend() {
        Some(backend) => match backend.bytes_to_read(handle) {
            Ok(n) => n as i32,
            Err(error) => error.code(),
        },
        None => crate::serial::SerialError::Io.code(),
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeSerial.BytesToWrite(int handle)`: bytes still queued for transmission, or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on a malformed handle.
pub fn serial_bytes_to_write(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = serial_handle_arg(args, 0)?;
    let code = match vm.serial_backend() {
        Some(backend) => match backend.bytes_to_write(handle) {
            Ok(n) => n as i32,
            Err(error) => error.code(),
        },
        None => crate::serial::SerialError::Io.code(),
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeSerial.Flush(int handle)`: blocks until the transmit buffer drains; `0` or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on a malformed handle.
pub fn serial_flush(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = serial_handle_arg(args, 0)?;
    let code = match vm.serial_backend() {
        Some(backend) => serial_unit_code(backend.flush(handle)),
        None => crate::serial::SerialError::Io.code(),
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeSerial.DiscardIn(int handle)`: discards the unread receive buffer; `0` or an error code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on a malformed handle.
pub fn serial_discard_in(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = serial_handle_arg(args, 0)?;
    let code = match vm.serial_backend() {
        Some(backend) => serial_unit_code(backend.discard_in(handle)),
        None => crate::serial::SerialError::Io.code(),
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeSerial.DiscardOut(int handle)`: discards the untransmitted send buffer; `0` or an error
/// code.
///
/// # Errors
/// [`Trap::TypeMismatch`] on a malformed handle.
pub fn serial_discard_out(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = serial_handle_arg(args, 0)?;
    let code = match vm.serial_backend() {
        Some(backend) => serial_unit_code(backend.discard_out(handle)),
        None => crate::serial::SerialError::Io.code(),
    };
    Ok(Some(Value::Int32(code)))
}

/// `NativeSerial.Close(int handle)`: closes the port (idempotent, void).
///
/// # Errors
/// [`Trap::TypeMismatch`] on a malformed handle.
pub fn serial_close(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = serial_handle_arg(args, 0)?;
    if let Some(backend) = vm.serial_backend() {
        backend.close(handle);
    }
    Ok(None)
}


/// Returned by a TLS intrinsic when the operation failed or no backend is installed.
const TLS_ERROR: i32 = -1;
/// Returned by `tls_read_plain` when the peer has closed (no more plaintext).
const TLS_CLOSED: i32 = -2;
/// Returned by `tls_client_config_identity` when the engine cannot present a client certificate.
const TLS_IDENTITY_UNSUPPORTED: i32 = -2;
/// Returned by `tls_server_config` when the backend supports clients only.
const TLS_SERVER_UNSUPPORTED: i32 = -2;
/// Returned by the two identity intrinsics when the certificate chain could not be read.
const TLS_IDENTITY_CERTIFICATE: i32 = -3;
/// Returned by the two identity intrinsics when the private key could not be read.
const TLS_IDENTITY_KEY: i32 = -4;
/// Returned by the two identity intrinsics when the private key is not the leaf certificate's.
const TLS_IDENTITY_MISMATCH: i32 = -5;
/// Returned by the two identity intrinsics when the engine does not sign with an RSA client key.
const TLS_IDENTITY_RSA_KEY_REFUSED: i32 = -6;

/// The managed code for an identity a backend could not use. [`IdentityError::Configuration`] is
/// the plain [`TLS_ERROR`]: the identity was fine, and the configuration failed as `ClientConfig`
/// does.
fn identity_error_code(error: IdentityError) -> i32 {
    match error {
        IdentityError::Unsupported => TLS_IDENTITY_UNSUPPORTED,
        IdentityError::Certificate => TLS_IDENTITY_CERTIFICATE,
        IdentityError::Key => TLS_IDENTITY_KEY,
        IdentityError::Mismatch => TLS_IDENTITY_MISMATCH,
        IdentityError::RsaKeyRefused => TLS_IDENTITY_RSA_KEY_REFUSED,
        IdentityError::Configuration => TLS_ERROR,
    }
}

/// Overwrites a private key's copy before its memory goes back to the allocator. `fill` alone may
/// be dropped as a write nothing reads; the fence keeps it.
fn erase_key(key: &mut [u8]) {
    key.fill(0);
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Reads an entire managed `byte[]` into a Rust vector for the seam.
fn read_whole_array(vm: &mut Vm, array: ObjectRef) -> alloc::vec::Vec<u8> {
    let len = vm.heap_mut().array_len(array).unwrap_or(0);
    read_byte_segment(vm, array, 0, len)
}

/// Reads a managed `byte[]` segment `[offset, offset+count)` into a Rust vector for the seam.
fn read_byte_segment(
    vm: &mut Vm,
    array: ObjectRef,
    offset: usize,
    count: usize,
) -> alloc::vec::Vec<u8> {
    if let Some(view) = vm.heap().array_u8_slice(array, offset, count) {
        return view.to_vec();
    }
    let mut buf = alloc::vec![0u8; count];
    for (i, slot) in buf.iter_mut().enumerate() {
        if let Some(Value::Int32(byte)) = vm.heap_mut().array_get(array, offset + i) {
            *slot = byte as u8;
        }
    }
    buf
}

/// Writes `bytes` into a managed `byte[]` starting at `offset`.
fn write_byte_segment(vm: &mut Vm, array: ObjectRef, offset: usize, bytes: &[u8]) {
    if let Some(view) = vm.heap_mut().array_u8_slice_mut(array, offset, bytes.len()) {
        view.copy_from_slice(bytes);
        return;
    }
    for (i, &byte) in bytes.iter().enumerate() {
        vm.heap_mut()
            .array_set(array, offset + i, Value::Int32(i32::from(byte)));
    }
}

/// The protocol versions a client configuration's arguments ask for, and the index of its
/// `rootsPem` argument. A list `old_len` long has no protocol mask: its roots follow the verify
/// mode, and the client takes the default range. In the full list the mask is the third argument,
/// and `None` means that mask enables no version this runtime supports.
fn client_options(args: &[Value], old_len: usize) -> Result<Option<(TlsVersionRange, usize)>, Trap> {
    if args.len() == old_len {
        return Ok(Some((TlsVersionRange::default(), 2)));
    }
    let Some(&Value::Int32(protocols)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    Ok(TlsVersionRange::from_ssl_protocols(protocols).map(|range| (range, 3)))
}

/// `TlsNative.ClientConfig(int stack, int verifyMode, int protocols, byte[] rootsPem)`: builds a client config
/// (engine + trust policy; `rootsPem` may be null). Returns the config handle (>= 0) or `TLS_ERROR`.
pub fn tls_client_config(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(stack)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(verify)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some((versions, root_index)) = client_options(args, 3)? else {
        return Ok(Some(Value::Int32(TLS_ERROR)));
    };
    let roots = match args.get(root_index) {
        Some(&Value::Object(array)) => Some(read_whole_array(vm, array)),
        _ => None,
    };
    let result = match vm.tls_backend() {
        Some(backend) => backend.client_config_with_versions(
            TlsStack::from_i32(stack),
            VerifyMode::from_i32(verify),
            roots.as_deref(),
            None,
            versions,
        ),
        None => return Ok(Some(Value::Int32(TLS_ERROR))),
    };
    Ok(Some(Value::Int32(result.map_or(TLS_ERROR, |h| h as i32))))
}

/// `TlsNative.ClientConfigIdentity(int stack, int verifyMode, int protocols, byte[] rootsPem, byte[] chain,
/// byte[] key)`: a client config, as `ClientConfig` builds one, that also presents `chain` and its
/// leaf's `key` when the server asks for a certificate. Returns the config handle (>= 0), or why
/// not: `TLS_ERROR` (the configuration failed, or no backend), `-2` (the engine cannot present a
/// client certificate), `-3` (the chain could not be read), `-4` (the key could not be read), `-5`
/// (the key is not the leaf's), `-6` (the engine does not sign with an RSA client key).
pub fn tls_client_config_identity(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(stack)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(verify)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some((versions, root_index)) = client_options(args, 5)? else {
        return Ok(Some(Value::Int32(TLS_ERROR)));
    };
    let roots = match args.get(root_index) {
        Some(&Value::Object(array)) => Some(read_whole_array(vm, array)),
        _ => None,
    };
    let Some(&Value::Object(chain_array)) = args.get(root_index + 1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(key_array)) = args.get(root_index + 2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let chain = read_whole_array(vm, chain_array);
    let mut key = read_whole_array(vm, key_array);
    let result = match vm.tls_backend() {
        Some(backend) => backend.client_config_with_versions(
            TlsStack::from_i32(stack),
            VerifyMode::from_i32(verify),
            roots.as_deref(),
            Some(ClientIdentity { chain: &chain, key: &key }),
            versions,
        ),
        None => Err(IdentityError::Configuration),
    };
    erase_key(&mut key);
    Ok(Some(Value::Int32(match result {
        Ok(handle) => handle as i32,
        Err(error) => identity_error_code(error),
    })))
}

/// `TlsNative.CheckIdentity(byte[] chain, byte[] key)`: whether the engine could present `chain`
/// with `key` -- both read, and the key is the leaf's. Nothing is stored. Returns `1` (checked and
/// usable), `0` (not checked: no backend, or one that cannot say), or `-3` to `-6` as
/// `ClientConfigIdentity` names them.
pub fn tls_check_identity(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(chain_array)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(key_array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let chain = read_whole_array(vm, chain_array);
    let mut key = read_whole_array(vm, key_array);
    let result = match vm.tls_backend() {
        Some(backend) => backend.check_identity(ClientIdentity { chain: &chain, key: &key }),
        None => Err(IdentityError::Unsupported),
    };
    erase_key(&mut key);
    let code = match result {
        Ok(()) => 1,
        Err(IdentityError::Unsupported | IdentityError::Configuration) => 0,
        Err(error) => identity_error_code(error),
    };
    Ok(Some(Value::Int32(code)))
}

/// `TlsNative.PeerAlert(int tls)`: the description byte of the fatal alert the peer sent that ended
/// the session (`48` unknown_ca, `116` certificate_required, ...), or `-1` when it sent none.
pub fn tls_peer_alert(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let alert = match vm.tls_backend() {
        Some(backend) => backend.peer_alert(handle).map_or(-1, i32::from),
        None => -1,
    };
    Ok(Some(Value::Int32(alert)))
}

/// `TlsNative.ServerConfig(int stack, byte[] pfx, string password)`: builds a server config from a
/// PKCS#12 identity. Returns a handle, `TLS_SERVER_UNSUPPORTED` or `TLS_ERROR`.
pub fn tls_server_config(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(stack)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(pfx_array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let password = string_value(vm, args.get(2)).unwrap_or_default();
    let pfx = read_whole_array(vm, pfx_array);
    let result = match vm.tls_backend() {
        Some(backend) if backend.client_only() => return Ok(Some(Value::Int32(TLS_SERVER_UNSUPPORTED))),
        Some(backend) => backend.server_config(TlsStack::from_i32(stack), &pfx, &password),
        None => return Ok(Some(Value::Int32(TLS_ERROR))),
    };
    Ok(Some(Value::Int32(result.map_or(TLS_ERROR, |h| h as i32))))
}

/// `TlsNative.ClientNew(int config, string hostname)`: starts a client session (SNI = hostname).
/// Returns the session handle (>= 0) or `TLS_ERROR`.
pub fn tls_client_new(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(config)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let hostname = string_value(vm, args.get(1)).unwrap_or_default();
    let result = match vm.tls_backend() {
        Some(backend) => backend.client_new(config as u32, &hostname),
        None => return Ok(Some(Value::Int32(TLS_ERROR))),
    };
    Ok(Some(Value::Int32(result.map_or(TLS_ERROR, |h| h as i32))))
}

/// `TlsNative.ServerNew(int config)`: starts a server session. Returns the handle (>= 0) or `TLS_ERROR`.
pub fn tls_server_new(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(config)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let result = match vm.tls_backend() {
        Some(backend) => backend.server_new(config as u32),
        None => return Ok(Some(Value::Int32(TLS_ERROR))),
    };
    Ok(Some(Value::Int32(result.map_or(TLS_ERROR, |h| h as i32))))
}

/// `TlsNative.Process(int tls)`: advances the session state machine. Returns the state
/// (`0` handshaking, `1` established, `2` closed, `3` error), or `TLS_ERROR` with no backend.
pub fn tls_process(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let state = match vm.tls_backend() {
        Some(backend) => backend.process(handle).as_i32(),
        None => TLS_ERROR,
    };
    Ok(Some(Value::Int32(state)))
}

/// `TlsNative.WantsWrite(int tls)`: `1` if outgoing ciphertext is queued, else `0`.
pub fn tls_wants_write(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let wants = match vm.tls_backend() {
        Some(backend) => backend.wants_write(handle),
        None => false,
    };
    Ok(Some(Value::Int32(i32::from(wants))))
}

/// `TlsNative.WriteTls(int tls, byte[] buf, int offset, int count)`: drains up to `count` bytes of
/// outgoing ciphertext into `buf` at `offset`. Returns the byte count written.
pub fn tls_write_tls(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(offset)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(count)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let mut out = alloc::vec![0u8; count];
    let n = match vm.tls_backend() {
        Some(backend) => backend.write_tls(handle, &mut out),
        None => return Ok(Some(Value::Int32(0))),
    };
    write_byte_segment(vm, array, offset, &out[..n]);
    Ok(Some(Value::Int32(n as i32)))
}

/// `TlsNative.ReadTls(int tls, byte[] buf, int offset, int count)`: feeds `count` bytes of received
/// ciphertext from `buf` at `offset`. Returns how many bytes the engine consumed.
pub fn tls_read_tls(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(offset)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(count)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let input = read_byte_segment(vm, array, offset, count);
    let n = match vm.tls_backend() {
        Some(backend) => backend.read_tls(handle, &input),
        None => return Ok(Some(Value::Int32(0))),
    };
    Ok(Some(Value::Int32(n as i32)))
}

/// `TlsNative.ReadPlain(int tls, byte[] buf, int offset, int count)`: reads up to `count` bytes of
/// decrypted application data into `buf` at `offset`. Returns the byte count (`0` = none yet),
/// `TLS_CLOSED` when the peer closed, or `TLS_ERROR` with no backend.
pub fn tls_read_plain(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(offset)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(count)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let mut out = alloc::vec![0u8; count];
    let result = match vm.tls_backend() {
        Some(backend) => backend.read_plain(handle, &mut out),
        None => return Ok(Some(Value::Int32(TLS_ERROR))),
    };
    match result {
        crate::tls::PlainRead::Data(n) => {
            write_byte_segment(vm, array, offset, &out[..n]);
            Ok(Some(Value::Int32(n as i32)))
        }
        crate::tls::PlainRead::Closed => Ok(Some(Value::Int32(TLS_CLOSED))),
        crate::tls::PlainRead::Failed => Ok(Some(Value::Int32(TLS_ERROR))),
    }
}

/// `TlsNative.WritePlain(int tls, byte[] buf, int offset, int count)`: queues `count` bytes of
/// application data to encrypt. Returns how many bytes were accepted, or `TLS_ERROR` when the session
/// has failed.
pub fn tls_write_plain(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(offset)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(count)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let (offset, count) = (offset.max(0) as usize, count.max(0) as usize);
    let input = read_byte_segment(vm, array, offset, count);
    let n = match vm.tls_backend() {
        Some(backend) => backend.write_plain(handle, &input),
        None => return Ok(Some(Value::Int32(0))),
    };
    Ok(Some(Value::Int32(n.map_or(TLS_ERROR, |n| n as i32))))
}

/// `TlsNative.PeerCert(int tls, byte[] buf)`: writes the peer's end-entity certificate (DER) into
/// `buf` when it fits, returning its full DER length (`0` = none). A caller probes with a large
/// buffer; if the return exceeds it, re-call with a bigger one (the engine wrote nothing).
pub fn tls_peer_cert(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let Some(&Value::Object(array)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let cap = vm.heap_mut().array_len(array).unwrap_or(0);
    let mut out = alloc::vec![0u8; cap];
    let der_len = match vm.tls_backend() {
        Some(backend) => backend.peer_cert(handle, &mut out),
        None => return Ok(Some(Value::Int32(0))),
    };
    if der_len > 0 && der_len <= cap {
        write_byte_segment(vm, array, 0, &out[..der_len]);
    }
    Ok(Some(Value::Int32(der_len as i32)))
}

/// `TlsNative.SessionFlags(int tls)`: the post-handshake session-flag bits (trust caveats the
/// engine tolerated under a capability knob -- e.g. a skipped validity window). `0` = clean.
pub fn tls_session_flags(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let flags = match vm.tls_backend() {
        Some(backend) => backend.session_flags(handle),
        None => 0,
    };
    Ok(Some(Value::Int32(flags)))
}

/// `TlsNative.CloseNotify(int tls)`: queues close-notify for the peer without releasing the session,
/// so the managed side sends it before `CloseTls`.
pub fn tls_close_notify(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    if let Some(backend) = vm.tls_backend() {
        backend.close_notify(handle);
    }
    Ok(None)
}

/// `TlsNative.CloseTls(int tls)`: closes the session and releases its handle.
pub fn tls_close(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    if let Some(backend) = vm.tls_backend() {
        backend.close(handle);
    }
    Ok(None)
}

/// `TlsNative.DefaultStack()` returns `0` for host rustls, `1` for Mbed TLS
/// or `2` for device rustls. Without a backend it returns `0`.
pub fn tls_default_stack(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let stack = match vm.tls_backend() {
        Some(backend) => backend.default_stack(),
        None => 0,
    };
    Ok(Some(Value::Int32(stack)))
}

/// `TlsNative.ClientConfigAlpn(int stack, int verifyMode, byte[] rootsPem, string alpn)`: like
/// `ClientConfig` but the configuration OFFERS the comma-separated `alpn` protocol list (RFC 8915
/// NTS-KE offers exactly `"ntske/1"`). Returns the config handle, or `TLS_ERROR` -- including on
/// a backend that cannot offer ALPN, so an ALPN-requiring protocol fails loudly at configuration.
pub fn tls_client_config_alpn(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(stack)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(verify)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let roots = match args.get(2) {
        Some(&Value::Object(array)) => Some(read_whole_array(vm, array)),
        _ => None,
    };
    let alpn_list = string_value(vm, args.get(3)).unwrap_or_default();
    let protocols: Vec<Vec<u8>> = alpn_list
        .split(',')
        .filter(|proto| !proto.is_empty())
        .map(|proto| proto.as_bytes().to_vec())
        .collect();
    let protocol_refs: Vec<&[u8]> = protocols.iter().map(Vec::as_slice).collect();
    let result = match vm.tls_backend() {
        Some(backend) => backend.client_config_alpn(
            TlsStack::from_i32(stack),
            VerifyMode::from_i32(verify),
            roots.as_deref(),
            &protocol_refs,
        ),
        None => return Ok(Some(Value::Int32(TLS_ERROR))),
    };
    Ok(Some(Value::Int32(result.map_or(TLS_ERROR, |h| h as i32))))
}

/// `TlsNative.AlpnIs(int tls, string protocol)`: `1` when the established session negotiated
/// exactly `protocol` via ALPN, else `0` -- the RFC 8915 "the client MUST verify ntske/1 was
/// selected" check.
pub fn tls_alpn_is(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let protocol = string_value(vm, args.get(1)).unwrap_or_default();
    let matched = match vm.tls_backend() {
        Some(backend) => backend.alpn_is(handle, protocol.as_bytes()),
        None => false,
    };
    Ok(Some(Value::Int32(i32::from(matched))))
}

/// `TlsNative.ExporterKey(int tls, string label, byte[] context, int length)`: RFC 5705/8446
/// keying-material export from the established session, returned as a NATIVE KEY HANDLE -- the
/// bytes go straight into the runtime's key store ([`Vm::insert_native_key`]) and never appear
/// in a managed value. `context` may be null (exporter with no context). Returns the handle, or
/// `TLS_ERROR` when the session cannot export (not established, backend without an exporter).
pub fn tls_exporter_key(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = socket_arg(args, 0)?;
    let label = string_value(vm, args.get(1)).unwrap_or_default();
    let context = match args.get(2) {
        Some(&Value::Object(array)) => Some(read_whole_array(vm, array)),
        _ => None,
    };
    let Some(&Value::Int32(length)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Ok(length) = usize::try_from(length) else {
        return Ok(Some(Value::Int32(TLS_ERROR)));
    };
    let mut key = alloc::vec![0u8; length];
    let exported = match vm.tls_backend() {
        Some(backend) => backend.export_keying_material(
            handle,
            &mut key,
            label.as_bytes(),
            context.as_deref(),
        ),
        None => false,
    };
    if !exported {
        return Ok(Some(Value::Int32(TLS_ERROR)));
    }
    Ok(Some(Value::Int32(vm.insert_native_key(key))))
}

/// `TlsNative.DropKey(int key)`: releases a native key handle, zeroizing its material. A bad or
/// already-released handle is a no-op.
pub fn tls_drop_key(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    vm.drop_native_key(handle);
    Ok(None)
}

/// `NtsNative.SivEncrypt(int key, byte[] ad, byte[] nonce, byte[] plaintext, byte[] output)`:
/// RFC 5297 AES-SIV seal through the AEAD seam, S2V components `[ad, nonce]` (the RFC 8915
/// shape; `ad` may be null for none). `output` receives `V(16) || C` and must be exactly
/// `plaintext.Length + 16`. Returns the sealed length, or `-1` (bad key handle / shapes / no
/// backend). The key is a NATIVE HANDLE -- material never crosses into managed.
pub fn aead_siv_encrypt(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(key_handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let ad = match args.get(1) {
        Some(&Value::Object(array)) => read_whole_array(vm, array),
        _ => alloc::vec::Vec::new(),
    };
    let Some(&Value::Object(nonce_array)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(plaintext_array)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(output_array)) = args.get(4) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let nonce = read_whole_array(vm, nonce_array);
    let plaintext = read_whole_array(vm, plaintext_array);
    let output_len = vm.heap_mut().array_len(output_array).unwrap_or(0);
    let mut sealed = alloc::vec![0u8; plaintext.len() + 16];
    if output_len != sealed.len() {
        return Ok(Some(Value::Int32(-1)));
    }
    let Some(key) = vm.native_key(key_handle).map(<[u8]>::to_vec) else {
        return Ok(Some(Value::Int32(-1)));
    };
    let sealed_ok = match vm.aead_backend() {
        Some(backend) => {
            backend.siv_encrypt(&key, &[&ad, &nonce], &plaintext, &mut sealed)
        }
        None => false,
    };
    if !sealed_ok {
        return Ok(Some(Value::Int32(-1)));
    }
    write_byte_segment(vm, output_array, 0, &sealed);
    Ok(Some(Value::Int32(sealed.len() as i32)))
}

/// `NtsNative.SivDecrypt(int key, byte[] ad, byte[] nonce, byte[] sealed, byte[] output)`:
/// RFC 5297 AES-SIV open + AUTHENTICATE. `output` must be exactly `sealed.Length - 16`.
/// Returns the plaintext length, or `-1` on authentication failure (nothing is written) /
/// bad shapes / no backend.
pub fn aead_siv_decrypt(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(key_handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let ad = match args.get(1) {
        Some(&Value::Object(array)) => read_whole_array(vm, array),
        _ => alloc::vec::Vec::new(),
    };
    let Some(&Value::Object(nonce_array)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(sealed_array)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(output_array)) = args.get(4) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let nonce = read_whole_array(vm, nonce_array);
    let sealed = read_whole_array(vm, sealed_array);
    let output_len = vm.heap_mut().array_len(output_array).unwrap_or(0);
    if sealed.len() < 16 || output_len != sealed.len() - 16 {
        return Ok(Some(Value::Int32(-1)));
    }
    let Some(key) = vm.native_key(key_handle).map(<[u8]>::to_vec) else {
        return Ok(Some(Value::Int32(-1)));
    };
    let mut plaintext = alloc::vec![0u8; sealed.len() - 16];
    let opened = match vm.aead_backend() {
        Some(backend) => backend.siv_decrypt(&key, &[&ad, &nonce], &sealed, &mut plaintext),
        None => false,
    };
    if !opened {
        return Ok(Some(Value::Int32(-1)));
    }
    write_byte_segment(vm, output_array, 0, &plaintext);
    Ok(Some(Value::Int32(plaintext.len() as i32)))
}

/// `NtsNative.ImportKey(byte[] key)`: stores caller-supplied key bytes in the native key
/// store, returning the handle. The INJECTION direction only -- managed already holds these
/// bytes, so nothing leaks; the deterministic AEAD checks (RFC 5297 vectors through the whole
/// managed -> intrinsic -> backend chain) key themselves with it. Protocol keys (NTS) come
/// from the TLS exporter and never take this path.
pub fn aead_import_key(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(key_array)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let key = read_whole_array(vm, key_array);
    Ok(Some(Value::Int32(vm.insert_native_key(key))))
}

/// Resolves both managed reference representations to a heap-backed monitor identity.
/// Reflection handles use the same canonical identity as `Object.ReferenceEquals`.
/// A constructed type handle requires a resolved type identity.
fn monitor_object(vm: &mut Vm, module: &Module, value: Option<&Value>) -> Result<ObjectRef, Trap> {
    match value {
        Some(Value::Object(object)) => Ok(*object),
        Some(Value::NativeInt(handle)) => {
            let identity = canonical_reflect_handle(module, *handle)
                .ok_or(Trap::TypeMismatch(Opcode::Call))?;
            Ok(vm.reflection_monitor(identity))
        }
        _ => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// `System.Threading.Monitor.EnterLock(object)`: acquires the per-object lock for the running
/// thread. If the object is free or already owned by this thread (a recursive `lock`) the thread
/// holds it and proceeds into the critical section. On contention the thread is queued in the lock's
/// waiters and asked to BLOCK ([`Vm::request_block_on_lock`]); it resumes here -- already holding the
/// lock -- only once the owner releases and hands it over, so it never re-tries.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an object reference.
pub fn monitor_enter(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let obj = monitor_object(vm, module, args.first())?;
    let thread = vm.current_thread_id();
    vm.reserve_for_lock(obj.0)?;
    if !vm.lock_acquire(obj.0, thread) {
        vm.request_block_on_lock(None);
    }
    Ok(None)
}

/// `System.Threading.Monitor.ExitLock(object)`: releases one level of the running thread's lock on
/// the object. When the outermost level is released and a thread is queued, the lock is handed to
/// the first waiter, which is woken ([`Vm::request_wake`]).
///
/// Releasing a lock this thread does not own is `SynchronizationLockException`, as it is for
/// `Wait` / `Pulse` / `PulseAll`.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an object reference; [`Trap::SynchronizationLock`]
/// if the running thread does not own the lock.
pub fn monitor_exit(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let obj = monitor_object(vm, module, args.first())?;
    let thread = vm.current_thread_id();
    if !vm.lock_is_owner(obj.0, thread) {
        return Err(Trap::SynchronizationLock);
    }
    if let Some(woken) = vm.lock_release(obj.0, thread) {
        vm.request_wake(woken);
    }
    Ok(None)
}

/// `System.Threading.Monitor.TryEnterLock(object)`: tries to acquire the per-object lock WITHOUT
/// blocking, returning `true` (an `int32` 1) if it is now held by this thread (the object was free
/// or already owned by it) or `false` (0) if another thread owns it. Backs `Monitor.TryEnter`.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an object reference.
pub fn monitor_try_enter(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let obj = monitor_object(vm, module, args.first())?;
    let thread = vm.current_thread_id();
    vm.reserve_for_lock(obj.0)?;
    Ok(Some(Value::Int32(i32::from(vm.lock_try(obj.0, thread)))))
}

/// `System.Threading.Monitor.IsEnteredLock(object)` (behind `Monitor.IsEntered`): whether the running
/// thread owns the object's lock, at any recursion depth -- `true` (an `int32` 1) from its `Enter` to
/// the `Exit` that releases the outermost level, `false` (0) for a lock that is free or another
/// thread's.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an object reference.
pub fn monitor_is_entered(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let obj = monitor_object(vm, module, args.first())?;
    let thread = vm.current_thread_id();
    Ok(Some(Value::Int32(i32::from(vm.lock_is_owner(obj.0, thread)))))
}

/// `System.Threading.Monitor.WaitLock(object)`: the running thread (which MUST own the lock)
/// FULLY releases it, parks in the object's condition wait-set, and blocks until a `Pulse`/`PulseAll`
/// moves it to the acquire-queue and a later release hands it the lock -- at which point it resumes
/// here holding the lock again at its original recursion depth. Backs `Monitor.Wait`. If the release
/// handed the lock to a contender, that thread is woken in the same step.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not an object reference; [`Trap::SynchronizationLock`]
/// if the running thread does not own the lock (the `SynchronizationLockException` site).
pub fn monitor_wait(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let obj = monitor_object(vm, module, args.first())?;
    let thread = vm.current_thread_id();
    if !vm.lock_is_owner(obj.0, thread) {
        return Err(Trap::SynchronizationLock);
    }
    vm.reserve_for_wait(obj.0)?;
    let woken = vm.lock_wait(obj.0, thread);
    vm.request_block_on_lock(woken);
    Ok(None)
}

/// `System.Threading.Monitor.TryEnterLockTimeout(object, int)`: the BLOCKING half of
/// `Monitor.TryEnter(object, int)` -- queue for the lock and park until it is handed over or the
/// timeout passes.
///
/// The managed side has already tried and failed to take the lock, so this only queues. Like the
/// timed wait it returns nothing and the verdict is read afterwards through
/// [`monitor_wait_timed_out`], because the answer does not exist until the wake.
///
/// UNLIKE a timed wait, a timeout here LEAVES THE QUEUE: `TryEnter` returning false means the caller
/// does not hold the lock and is not going to, so staying queued would hand it a lock nobody is
/// waiting to receive.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the arguments are not `(object, int)`.
pub fn monitor_try_enter_timeout(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let obj = monitor_object(vm, module, args.first())?;
    let Some(&Value::Int32(millis)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let thread = vm.current_thread_id();
    vm.reserve_for_lock(obj.0)?;
    if !vm.lock_queue_timed_acquire(obj.0, thread) {
        return Ok(None);
    }
    let deadline = vm.now_millis().map_or(0, |now| now.saturating_add(millis.max(0) as u64));
    vm.request_block_on_lock_until(None, deadline);
    Ok(None)
}

/// `System.Threading.Monitor.WaitLockTimeout(object, int)`: [`monitor_wait`] with a DEADLINE. The
/// thread parks in the wait-set exactly as an untimed wait does, and is additionally woken once
/// `millisecondsTimeout` has passed -- reacquiring the lock either way, per .NET's contract that
/// `Wait` returns holding the lock whichever way it ended.
///
/// It returns nothing, because the answer does not exist yet: this call returns BEFORE the thread
/// parks, and whether the wait ends by pulse or by deadline is decided at WAKE time. The managed
/// `Wait(object, int)` therefore reads [`monitor_wait_timed_out`] once it resumes -- the same
/// two-step a socket op uses when it re-polls after its park.
///
/// A non-positive timeout still parks and is simply already due, so it behaves as the immediate
/// poll .NET specifies for 0 rather than becoming an untimed wait -- which is the one degradation
/// that would silently reintroduce the defect this exists to fix.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the arguments are not `(object, int)`; [`Trap::SynchronizationLock`]
/// if the running thread does not own the lock.
pub fn monitor_wait_timeout(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let obj = monitor_object(vm, module, args.first())?;
    let Some(&Value::Int32(millis)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let thread = vm.current_thread_id();
    if !vm.lock_is_owner(obj.0, thread) {
        return Err(Trap::SynchronizationLock);
    }
    let deadline = vm.now_millis().map_or(0, |now| now.saturating_add(millis.max(0) as u64));
    vm.reserve_for_wait(obj.0)?;
    let woken = vm.lock_wait(obj.0, thread);
    vm.request_block_on_lock_until(woken, deadline);
    Ok(None)
}

/// `System.Threading.Monitor.WaitTimedOut()`: whether THIS thread's most recent timed
/// `Monitor.Wait` ended by its deadline rather than by a pulse -- the bool that
/// `Wait(object, int)` returns, inverted (`true` here means `Wait` returns `false`).
///
/// Reading it CONSUMES it, so a later wait cannot inherit an earlier verdict.
///
/// # Errors
/// None; a thread with no recorded timeout reports `false`.
pub fn monitor_wait_timed_out(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    let timed_out = vm.take_wait_timed_out();
    Ok(Some(Value::Int32(i32::from(timed_out))))
}

/// `System.Threading.Monitor.PulseLock(object)`: moves ONE thread blocked in `Monitor.Wait` on the
/// object into the lock's acquire-queue (it is handed the lock when the running thread later
/// releases it). The running thread must own the lock; a no-op if none are waiting. Backs
/// `Monitor.Pulse`.
///
/// # Errors
/// [`Trap::TypeMismatch`] for a non-object argument; [`Trap::SynchronizationLock`] if the running
/// thread does not own the lock.
pub fn monitor_pulse(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let obj = monitor_object(vm, module, args.first())?;
    let thread = vm.current_thread_id();
    if !vm.lock_is_owner(obj.0, thread) {
        return Err(Trap::SynchronizationLock);
    }
    vm.lock_pulse(obj.0, true);
    Ok(None)
}

/// `System.Threading.Monitor.PulseAllLock(object)`: like [`monitor_pulse`] but moves ALL threads
/// blocked in `Monitor.Wait` on the object into the acquire-queue. Backs `Monitor.PulseAll`.
///
/// # Errors
/// [`Trap::TypeMismatch`] for a non-object argument; [`Trap::SynchronizationLock`] if the running
/// thread does not own the lock.
pub fn monitor_pulse_all(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let obj = monitor_object(vm, module, args.first())?;
    let thread = vm.current_thread_id();
    if !vm.lock_is_owner(obj.0, thread) {
        return Err(Trap::SynchronizationLock);
    }
    vm.lock_pulse(obj.0, false);
    Ok(None)
}

/// `System.GC.WaitForPendingFinalizers()` waits until the finalizer drains the queue.
///
/// # Errors
/// Never errors.
#[cfg(feature = "finalizers")]
pub fn wait_for_pending_finalizers(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    vm.wait_for_finalizers();
    Ok(None)
}

/// `System.Type.GetTypeFromHandle(RuntimeTypeHandle)`: a Type reference is a representative
/// metadata handle. Equal resolved types share that handle even when named by different rows
/// or assemblies, so an object-reference comparison also observes the same Type.
///
/// # Errors
/// Never errors.
pub fn type_from_handle(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    if let Some(&Value::NativeInt(handle)) = args.first() {
        return Ok(Some(type_reference(vm, module, handle as u64)));
    }
    Ok(Some(args.first().cloned().unwrap_or(Value::Null)))
}

/// Produces one reference per resolved type, regardless of the token that supplied it.
/// Metadata tokens stay unchanged: their consumers still check a direct record before a
/// canonical fallback. Only the Type value handed to managed code is interned here.
fn type_reference(vm: &mut Vm, module: &Module, handle: u64) -> Value {
    let handle = handle as i64;
    let representative = match canonical_reflect_handle(module, handle) {
        Some(CastElem::Named(canonical)) => canonical as i64,
        Some(identity) => vm.reflection_type_handle(identity, handle),
        None => handle,
    };
    Value::NativeInt(representative)
}

/// The handle of an array's own type. A vector records the token of its element type. A rectangular array
/// records the token of its constructor, whose signature has the element type and the rank. `None` for
/// any other object, and for an array that was made without a record of its element type.
fn array_type_handle(vm: &Vm, reference: ObjectRef) -> Option<u64> {
    let recorded = |handle: u64| (handle != 0).then_some(handle);
    match vm.heap().array_element_type(reference) {
        Some(element) => recorded(element).and_then(vector_type),
        None => vm.heap().md_array_type(reference).and_then(|(_, constructor)| recorded(constructor)),
    }
}

/// `System.Object.GetType()`: the receiver's runtime `Type`, modeled (like `typeof`) as the
/// type's asm-folded token so a following `.Name` resolves through the same path. csc lowers
/// `i.GetType()` on a value type by `box`-ing the receiver first, so the `this` here is a
/// boxed value whose tag already carries the value type's token (Int32, Boolean, ...); a
/// heap string yields `System.String`'s handle, and a reference instance its own type's.
///
/// A RUNTIME-RAISED exception is the one receiver whose type is not on the heap at all: the VES
/// mints it with a type external to the loaded module, so its handle comes from the record made
/// when it was raised rather than from its instance.
///
/// # Errors
/// [`Trap::NullReference`] on a null receiver; [`Trap::TypeMismatch`] if the receiver is not
/// an object or its type has no recorded handle.
pub fn object_get_type(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let reference = match args.first() {
        Some(Value::Object(reference)) => *reference,
        Some(Value::Null) => return Err(Trap::NullReference),
        Some(&Value::NativeInt(handle)) => {
            let class = crate::interp::runtime_type_class_handle(module, handle as u64)
                .or_else(|| crate::interp::assembly_class_handle(module, handle as u64))
                .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
            return Ok(Some(type_reference(vm, module, class)));
        }
        _ => return Err(Trap::TypeMismatch(Opcode::Callvirt)),
    };
    let handle = vm
        .heap()
        .boxed_type_token(reference)
        .or_else(|| {
            vm.heap()
                .type_of(reference)
                .and_then(|type_id| module.type_handle_of(type_id))
        })
        .or_else(|| {
            vm.heap()
                .delegate_type_id(reference)
                .and_then(|id| module.type_handle_of(id))
        })
        .or_else(|| array_type_handle(vm, reference))
        .or_else(|| {
            vm.heap()
                .structural_type(reference)
                .filter(|which| which.is_exact())
                .and_then(|which| module.intrinsic_type_id(which))
                .and_then(|id| module.type_handle_of(id))
        })
        .or_else(|| {
            #[cfg(feature = "exceptions")]
            {
                vm.exception_type_handle(reference)
            }
            #[cfg(not(feature = "exceptions"))]
            {
                None
            }
        })
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    Ok(Some(type_reference(vm, module, handle)))
}

/// `System.Enum.Parse(Type, string)`: the value that the string stands for in the enum, boxed ([`enum_value_read`]).
///
/// # Errors
/// [`Trap::InvalidArgument`] if it stands for none, and [`Trap::Overflow`] for a number that the enum's underlying type does not hold.
pub fn enum_parse(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let token = type_handle_token(args.first());
    let ignore_case = matches!(args.get(2), Some(&Value::Int32(flag)) if flag != 0);
    let text = string_value(vm, args.get(1)).ok_or(Trap::InvalidArgument)?;
    let value = enum_value_read(module, token, text.trim(), ignore_case)?;
    let boxed_value = if module.enum_is_wide_by_handle(token) {
        Value::Int64(value)
    } else {
        Value::Int32(value as i32)
    };
    let boxed = vm.heap_mut().alloc_boxed(token, boxed_value);
    Ok(Some(Value::Object(boxed)))
}

/// The value that `text` stands for in the enum that `token` names: a name's, a number, or all the bits of several names with commas
/// between them. White space around a name does not count.
///
/// # Errors
/// As [`enum_parse`].
fn enum_value_read(module: &Module, token: u64, text: &str, ignore_case: bool) -> Result<i64, Trap> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit()) {
        let held = match module.enum_underlying_prim_by_handle(token) {
            Some(CastPrim::U8) => text.parse::<u64>().ok().map(|number| number as i64),
            Some(CastPrim::I8) => text.parse().ok(),
            _ => text.parse().ok().filter(|&number| module.enum_value_declared(token, number) == number),
        };
        return held.ok_or(Trap::Overflow);
    }
    let bits_of = |name: &str| module.enum_value_by_name_handle(token, name.trim(), ignore_case);
    let bits = text.split(',').try_fold(0, |bits, name| Some(bits | bits_of(name)?));
    bits.ok_or(Trap::InvalidArgument)
}

/// `System.Enum.ToObjectCore(Type, long)`, the boxing behind `Enum.ToObject`: a value of the
/// enum type the handle names whose underlying value is `value`, keeping only the bits that fit
/// the enum's underlying type, as a cast keeps them.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the value is not an `int64` or the handle names no enum. The managed
/// `ToObject` refuses a null type and a type that is not an enum before it calls this.
pub fn enum_to_object_core(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let token = type_handle_token(args.first());
    let Some(&Value::Int64(value)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let boxed_value = match module.enum_underlying_prim_by_handle(token) {
        Some(CastPrim::I1) => Value::Int32(i32::from(value as i8)),
        Some(CastPrim::U1) => Value::Int32(i32::from(value as u8)),
        Some(CastPrim::I2) => Value::Int32(i32::from(value as i16)),
        Some(CastPrim::U2) => Value::Int32(i32::from(value as u16)),
        Some(CastPrim::I8 | CastPrim::U8) => Value::Int64(value),
        Some(_) => Value::Int32(value as i32),
        None => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let boxed = vm.heap_mut().alloc_boxed(token, boxed_value);
    Ok(Some(Value::Object(boxed)))
}

/// `System.Enum.IsDefined(Type, object)`: whether `object` (a constant name, or an
/// underlying value) is defined in the enum.
///
/// # Errors
/// Never errors.
pub fn enum_is_defined(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let token = type_handle_token(args.first());
    let defined = match args.get(1) {
        Some(Value::Object(reference)) => match vm.heap().get(*reference) {
            Some(Object::Str(chars)) => module
                .enum_value_by_name_handle(
                    token,
                    &String::from_utf16_lossy(&decode_string(chars)),
                    false,
                )
                .is_some(),
            Some(Object::Boxed { value, .. }) => enum_underlying(value).is_some_and(|n| {
                module.enum_value_name_resolved(token, module.enum_value_declared(token, n)).is_some()
            }),
            _ => false,
        },
        Some(other) => enum_underlying(other).is_some_and(|n| {
            module.enum_value_name_resolved(token, module.enum_value_declared(token, n)).is_some()
        }),
        None => false,
    };
    Ok(Some(Value::Int32(i32::from(defined))))
}

/// The underlying integer carried by an `Enum` argument -- a boxed enum value (the common
/// `(object)value` / value passed where an `object` is expected) or a bare numeric value.
fn enum_arg_value(vm: &Vm, arg: Option<&Value>) -> Option<i64> {
    match arg {
        Some(Value::Object(reference)) => match vm.heap().get(*reference) {
            Some(Object::Boxed { value, .. }) => enum_underlying(value),
            _ => None,
        },
        other => enum_underlying(other?),
    }
}

/// `System.Enum.GetName(Type, object)`: the name of the member whose underlying value equals
/// `object`, or null. Not flags-aware -- only an exactly-named member yields a name (matching
/// .NET's `GetName`, which never decomposes).
///
/// # Errors
/// Never errors (an unrecognized value or type yields null).
pub fn enum_get_name(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let token = type_handle_token(args.first());
    let name = enum_arg_value(vm, args.get(1))
        .and_then(|value| module.enum_value_name_resolved(token, module.enum_value_declared(token, value)));
    match name {
        Some(name) => {
            Ok(Some(Value::Object(text_ref(vm, name)?)))
        }
        None => Ok(Some(Value::Null)),
    }
}

/// `System.Enum.GetNames(Type)`: a `string[]` of the member names, in the order .NET reports: by
/// each member's binary value read as unsigned, so a negative member comes last.
///
/// # Errors
/// Never errors (an unknown type yields an empty array).
pub fn enum_get_names(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let token = type_handle_token(args.first());
    let members = module.enum_members_by_handle(token).unwrap_or_default();
    let mut elements: Vec<Value> = Vec::with_capacity(members.len());
    for (_, name) in members {
        elements.push(Value::Object(text_ref(vm, &name)?));
    }
    let array = vm.heap_mut().try_alloc_array(elements).ok_or(Trap::OutOfMemory)?;
    Ok(Some(Value::Object(array)))
}

/// `System.Enum.GetValues(Type)`: an array of the enum's underlying values, in the order .NET
/// reports: by each binary value read as unsigned, so a negative value comes last. Each element is
/// a boxed enum value tagged with the enum's type, so an `Enum.GetValues(t)` element unboxes to its
/// declared enum type (and casts to its underlying integer) -- matching the `Array` of the enum
/// type .NET returns.
///
/// # Errors
/// Never errors (an unknown type yields an empty array).
pub fn enum_get_values(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let token = type_handle_token(args.first());
    let wide = module.enum_is_wide_by_handle(token);
    let members = module.enum_members_by_handle(token).unwrap_or_default();
    let mut elements: Vec<Value> = Vec::with_capacity(members.len());
    for (value, _) in members {
        let boxed_value = if wide {
            Value::Int64(value)
        } else {
            Value::Int32(value as i32)
        };
        let boxed = vm.heap_mut().alloc_boxed(token, boxed_value);
        elements.push(Value::Object(boxed));
    }
    let array = vm.heap_mut().try_alloc_array(elements).ok_or(Trap::OutOfMemory)?;
    Ok(Some(Value::Object(array)))
}

/// `System.Enum.Format(Type, object, string)`: renders the enum value per the format string
/// ("G"/"D"/"X"/"F"), matching .NET byte-for-byte. "G" = the member name (flags-decomposed for a
/// `[Flags]` enum) or the decimal number; "D" = the decimal underlying value; "X" = the
/// underlying value in UPPERCASE hex, zero-padded to the underlying width; "F" = flags-style
/// decomposition regardless of `[Flags]`, else the number.
///
/// # Errors
/// Never errors (an unrecognized format renders as "G"; an unknown value falls back to the number).
pub fn enum_format(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let token = type_handle_token(args.first());
    let value = module.enum_value_declared(token, enum_arg_value(vm, args.get(1)).unwrap_or(0));
    let format = string_value(vm, args.get(2)).unwrap_or_default();
    let text = format_enum(module, token, value, &format);
    Ok(Some(Value::Object(text_ref(vm, &text)?)))
}

/// `System.Enum.HasFlag(Enum flag)`: whether every bit set in `flag` is also set in the receiver --
/// `(this & flag) == flag` over the underlying values (so `HasFlag(0)` is always true, matching
/// .NET). Both operands arrive BOXED: csc `box`es an enum passed where the reference type
/// `System.Enum` is expected (the receiver of this instance call, and the `flag` argument).
///
/// # Errors
/// Never errors (a non-enum operand reads as 0). .NET throws `ArgumentException` when the two enum
/// types differ; the corpus never mixes types, and the bit test is exact for a same-type call.
pub fn enum_has_flag(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let this = enum_arg_value(vm, args.first()).unwrap_or(0);
    let flag = enum_arg_value(vm, args.get(1)).unwrap_or(0);
    Ok(Some(Value::Int32(i32::from((this & flag) == flag))))
}

/// `System.Enum.ToString(string format)`: the boxed receiver rendered per the format specifier
/// ("G"/"D"/"X"/"F", case-insensitive; empty/unrecognized = "G"), sharing `format_enum` with
/// `Enum.Format`. Unlike `Enum.Format` (which takes the `Type` and value separately), the boxed
/// receiver here carries BOTH the enum's type token and the underlying value.
///
/// # Errors
/// Never errors.
pub fn enum_to_string_format(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let token = match args.first() {
        Some(Value::Object(reference)) => vm.heap().boxed_type_token(*reference).unwrap_or(0),
        _ => 0,
    };
    let value = module.enum_value_declared(token, enum_arg_value(vm, args.first()).unwrap_or(0));
    let format = string_value(vm, args.get(1)).unwrap_or_default();
    let text = format_enum(module, token, value, &format);
    Ok(Some(Value::Object(text_ref(vm, &text)?)))
}

/// Renders `value` of the enum named by `token` per a single-letter `format` ("G"/"D"/"X"/"F",
/// case-insensitive), defaulting to "G" for anything else -- the shared engine behind
/// `Enum.Format` and `Enum.ToString(string)`.
fn format_enum(module: &Module, token: u64, value: i64, format: &str) -> String {
    let kind = format.chars().next().unwrap_or('G').to_ascii_uppercase();
    match kind {
        'D' => module.enum_value_text(token, value),
        'X' => format_enum_hex(module.enum_width_by_handle(token), value),
        'F' => module
            .enum_name_or_flags(token, value, true)
            .unwrap_or_else(|| module.enum_value_text(token, value)),
        _ => module
            .enum_name_or_flags(token, value, false)
            .unwrap_or_else(|| module.enum_value_text(token, value)),
    }
}

/// The "X" enum format: `value`'s low `width` bytes as UPPERCASE hex, zero-padded to `width * 2`
/// digits (.NET pads to the underlying type's width and uppercases even for the lowercase "x").
fn format_enum_hex(width: u8, value: i64) -> String {
    let digits = (width as usize) * 2;
    let mask = if width >= 8 {
        u64::MAX
    } else {
        (1u64 << (width as u32 * 8)) - 1
    };
    let bits = (value as u64) & mask;
    alloc::format!("{bits:0digits$X}")
}

/// The asm-folded type handle a `RuntimeTypeHandle` / `Type` argument carries (it is modeled as
/// a native-int holding the folded token: the assembly in the high 32 bits, the token in the
/// low 32). Read back bit-for-bit as a u64 so the asm id survives.
fn type_handle_token(arg: Option<&Value>) -> u64 {
    match arg {
        Some(Value::NativeInt(handle)) => *handle as u64,
        _ => 0,
    }
}

fn vector_element_handle(vm: &Vm, args: &[Value]) -> Result<u64, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    vm.heap()
        .array_element_type(array)
        .ok_or(Trap::TypeMismatch(Opcode::Call))
}

/// Returns the type recorded when the vector was created, or null for an untyped vector.
///
/// # Errors
/// Returns a trap if the supplied reference does not denote a vector.
pub fn array_element_type(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let element = vector_element_handle(vm, args)?;
    Ok(Some(if element == 0 {
        Value::Null
    } else {
        type_reference(vm, module, element)
    }))
}

/// Checks the declared element type of a vector without taking an element address.
///
/// # Errors
/// Returns a trap if the supplied reference does not denote an array.
pub fn array_can_write_as(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let element = vector_element_handle(vm, args)?;
    let wanted = type_handle_token(args.get(1));
    let writable = crate::interp::array_writable_as(module, element, wanted);
    Ok(Some(Value::Int32(i32::from(writable))))
}

/// `System.Array.Empty<T>()`: a fresh empty array -- what `params T[]` lowers a no-argument
/// call to (a zero-length array literal). The element type is irrelevant for an empty array.
///
/// # Errors
/// Never errors.
pub fn array_empty(vm: &mut Vm, _module: &Module, _args: &[Value]) -> Result<Option<Value>, Trap> {
    let array = vm.heap_mut().alloc_array(Vec::new());
    Ok(Some(Value::Object(array)))
}

/// `Array.Clear(array, index, length)` (via the corlib's null/bounds-checked wrapper): zero the
/// element range to each element's type default -- works for value-type element arrays (a packed
/// buffer or a struct array), not just reference arrays. The managed wrapper has already validated
/// the range, so an out-of-range result here is simply ignored (no partial clear escaped).
pub fn array_clear_range(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(index)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(length)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    if index >= 0 && length >= 0 {
        vm.heap_mut().clear_range(array, index as usize, length as usize);
    }
    Ok(None)
}

/// `Array.CopyCore(source, sourceIndex, destination, destinationIndex, length)`: copy an element
/// RANGE between two arrays under `Array.Copy`'s element rules, answering whether this core made
/// the copy. The managed `Array.Copy` has already checked the arguments and the ranges.
///
/// When both arrays record their element types, the pair is decided here, the way .NET decides it:
/// - the same type, two primitives that differ only in signedness (an enum counting as its
///   underlying type), or a reference type into one it is assignable to: each element moves as
///   stored, and a packed range moves as one contiguous byte range;
/// - a primitive into a wider primitive: each element is widened;
/// - a value type into `object`, `ValueType`, `Enum` (for an enum) or an interface it implements:
///   each element is boxed as the source's element type;
/// - `object`, `ValueType`, `Enum` or an interface into a value type that could be boxed as it:
///   each element must be a box of exactly the destination's type, or null into a `Nullable<T>`;
/// - a reference type into one it is not always assignable to: each element is cast-checked.
///
/// Any other pair raises `ArrayTypeMismatchException` before anything is copied. An element that
/// fails its unbox or cast raises `InvalidCastException`, with the elements before it already copied,
/// as .NET's does.
///
/// A `false` answer means the core declined: one side records no element type (an array the runtime
/// minted untracked, or a multi-dimensional array), and the representations do not allow a verbatim
/// move. The managed `Array.Copy` then runs its untyped element seam instead.
///
/// # Errors
/// Returns [`Trap::TypeMismatch`] unless the arguments are (array, int, array, int, int);
/// [`Trap::Refused`] for an incompatible pair, or for an element that cannot be stored.
pub fn array_copy_range(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(source)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(source_index)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Object(destination)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(destination_index)) = args.get(3) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let Some(&Value::Int32(length)) = args.get(4) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    if source_index < 0 || destination_index < 0 || length < 0 {
        return Ok(Some(Value::Int32(0)));
    }
    let (source_index, destination_index, length) =
        (source_index as usize, destination_index as usize, length as usize);
    let destination_element = vm.heap().array_element_type(destination);
    let plan = match (vm.heap().array_element_type(source), destination_element) {
        (Some(from), Some(to)) if source != destination => copy_plan(module, from, to),
        _ => CopyPlan::Decline,
    };
    match plan {
        CopyPlan::Decline => {}
        CopyPlan::Mismatch => {
            return Err(Trap::Refused(RefusedWith::ArrayTypeMismatch, Cow::Borrowed(COPY_MISMATCH)));
        }
        CopyPlan::Move
            if vm.heap_mut().copy_range(
                source,
                source_index,
                destination,
                destination_index,
                length,
            ) =>
        {
            return Ok(Some(Value::Int32(1)));
        }
        plan => {
            let element = destination_element.unwrap_or(0);
            for offset in 0..length {
                let value = vm
                    .heap()
                    .array_get(source, source_index + offset)
                    .ok_or(Trap::IndexOutOfRange((source_index + offset) as i32))?;
                let stored = copy_element(vm, module, plan, source, element, value)?;
                if !vm.heap_mut().array_set(destination, destination_index + offset, stored) {
                    return Err(Trap::IndexOutOfRange((destination_index + offset) as i32));
                }
            }
            return Ok(Some(Value::Int32(1)));
        }
    }
    let moved = vm.heap_mut().copy_range(
        source,
        source_index,
        destination,
        destination_index,
        length,
    );
    Ok(Some(Value::Int32(i32::from(moved))))
}

/// .NET's message when `Array.Copy` refuses a pair of element types.
const COPY_MISMATCH: &str = "Source array type cannot be assigned to destination array type.";

/// .NET's message when `Array.Copy` cannot store one element of an otherwise compatible pair.
const COPY_CANNOT_CAST: &str =
    "At least one element in the source array could not be cast down to the destination array type.";

/// How `Array.Copy` moves elements between two arrays whose element types are both recorded,
/// decided once for the pair. See [`array_copy_range`] for the rules.
#[derive(Clone, Copy)]
enum CopyPlan {
    /// This core does not decide the pair, and the copy runs as it did before these rules.
    Decline,
    /// The element types are incompatible.
    Mismatch,
    /// Each element moves as it is stored.
    Move,
    /// Each element widens from the first primitive to the second.
    Widen(CastPrim, CastPrim),
    /// Each value-type element is boxed as the source's element type.
    Box,
    /// Each element must be a box of exactly the destination's value type.
    Unbox,
    /// Each reference must pass a cast to the destination's element type.
    Cast,
}

/// Decides [`CopyPlan`] for elements of the type `source` names moving into an array of the type
/// `destination` names (both asm-folded handles, `0` for an untracked array).
fn copy_plan(module: &Module, source: u64, destination: u64) -> CopyPlan {
    if source == 0 || destination == 0 {
        return CopyPlan::Decline;
    }
    if source == destination {
        return CopyPlan::Move;
    }
    let from = module.type_id_by_handle(source);
    let to = module.type_id_by_handle(destination);
    if from.is_some() && from == to {
        return CopyPlan::Move;
    }
    if let (Some(from_prim), Some(to_prim)) = (
        element_prim(module, source, true),
        element_prim(module, destination, true),
    ) {
        return if same_bits(from_prim, to_prim) {
            CopyPlan::Move
        } else if widens(from_prim, to_prim) {
            CopyPlan::Widen(from_prim, to_prim)
        } else {
            CopyPlan::Mismatch
        };
    }
    let (Some(from_value), Some(to_value)) = (
        element_is_value_type(module, source),
        element_is_value_type(module, destination),
    ) else {
        return CopyPlan::Decline;
    };
    let (Some(from), Some(to)) = (from, to) else {
        return match (from_value, to_value) {
            (false, false) if is_object_handle(module, destination) => CopyPlan::Move,
            (false, false) => CopyPlan::Cast,
            _ => CopyPlan::Mismatch,
        };
    };
    let into = |a: TypeId, b: TypeId, b_handle: u64| {
        is_object_handle(module, b_handle)
            || module.is_subtype(a, b)
            || module.implements_interface(a, b)
    };
    match (from_value, to_value) {
        (true, true) => CopyPlan::Mismatch,
        (true, false) if into(from, to, destination) => CopyPlan::Box,
        (false, true) if into(to, from, source) => CopyPlan::Unbox,
        (false, false) if into(from, to, destination) => CopyPlan::Move,
        (false, false)
            if module.is_subtype(to, from)
                || is_interface_handle(module, source)
                || is_interface_handle(module, destination) =>
        {
            CopyPlan::Cast
        }
        _ => CopyPlan::Mismatch,
    }
}

/// Stores one element of a [`CopyPlan`] copy: `value` read from `source_array`, bound for an array
/// whose element type is `destination` (an asm-folded handle).
///
/// # Errors
/// [`Trap::Refused`] with InvalidCastException when the element cannot be stored.
fn copy_element(
    vm: &mut Vm,
    module: &Module,
    plan: CopyPlan,
    source_array: ObjectRef,
    destination: u64,
    value: Value,
) -> Result<Value, Trap> {
    let cannot_cast = || Trap::Refused(RefusedWith::InvalidCast, Cow::Borrowed(COPY_CANNOT_CAST));
    let asm = (destination >> 32) as u8;
    let token = lamella_token::Token(destination as u32);
    Ok(match plan {
        CopyPlan::Widen(from, to) => widen_value(from, to, &value).ok_or_else(cannot_cast)?,
        CopyPlan::Box => {
            let element_type = vm.heap().array_element_type(source_array).unwrap_or(0);
            box_as_declared(vm, module, element_type, value)
        }
        CopyPlan::Unbox => {
            if let Some(underlying) = crate::interp::nullable_underlying_of(module, asm, token) {
                crate::interp::nullable_from_boxed(module, vm, asm, token, underlying, &value)
                    .ok_or_else(cannot_cast)?
            } else {
                let Value::Object(reference) = value else {
                    return Err(cannot_cast());
                };
                vm.heap()
                    .boxed_type_token(reference)
                    .filter(|&tag| crate::interp::boxed_is_underlying(module, tag, destination))
                    .and_then(|_| vm.heap().boxed_value(reference))
                    .ok_or_else(cannot_cast)?
            }
        }
        CopyPlan::Cast => {
            if !matches!(value, Value::Null)
                && !crate::interp::element_takes(module, vm, &value, destination)
            {
                return Err(cannot_cast());
            }
            value
        }
        CopyPlan::Move | CopyPlan::Decline | CopyPlan::Mismatch => value,
    })
}

/// The primitive the element type `handle` names, for the array element rules: its own kind, or
/// an enum's underlying kind when `enum_as_underlying`. `None` for any other type.
fn element_prim(module: &Module, handle: u64, enum_as_underlying: bool) -> Option<CastPrim> {
    if let Some(underlying) = module.enum_underlying_prim_by_handle(handle) {
        return enum_as_underlying.then_some(underlying);
    }
    match module.cast_elem(handle) {
        Some(CastElem::Prim(prim)) => Some(prim),
        _ => None,
    }
}

/// Whether the element type `handle` names is a value type, or `None` when the module cannot say.
fn element_is_value_type(module: &Module, handle: u64) -> Option<bool> {
    match type_shape(module, handle) {
        Some(CastElem::Prim(_) | CastElem::GenericValueType) => return Some(true),
        Some(
            CastElem::String | CastElem::Object | CastElem::Array(_) | CastElem::MdArray { .. }
            | CastElem::VectorInterface(_),
        ) => return Some(false),
        _ => {}
    }
    module
        .type_id_by_handle(handle)
        .map(|type_id| module.type_is_value_type(type_id))
}

/// Whether the asm-folded type handle names `System.Object`.
fn is_object_handle(module: &Module, handle: u64) -> bool {
    !has_no_token(handle) && module.is_object_type_token((handle >> 32) as u8, lamella_token::Token(handle as u32))
}

/// Whether the asm-folded type handle names an interface.
fn is_interface_handle(module: &Module, handle: u64) -> bool {
    module
        .reflect_type(handle)
        .is_some_and(|reflect| reflect.is_interface)
}

/// Whether two primitives are the same except for signedness, so an element moves between them as
/// its bits: `sbyte`/`byte`, `short`/`ushort`, `int`/`uint`, `long`/`ulong`, and the native pair.
/// `bool` and `char` pair with nothing but themselves.
fn same_bits(a: CastPrim, b: CastPrim) -> bool {
    use CastPrim::{I, I1, I2, I4, I8, U, U1, U2, U4, U8};
    a == b
        || matches!(
            (a, b),
            (I1, U1) | (U1, I1) | (I2, U2) | (U2, I2) | (I4, U4) | (U4, I4) | (I8, U8) | (U8, I8)
                | (I, U) | (U, I)
        )
}

/// Whether a value of primitive `from` widens to primitive `to` without loss, the table
/// `Array.SetValue` and `Array.Copy` share, .NET's for every pair of the twelve numeric primitives
/// (`IntPtr` and `UIntPtr` widen to nothing but themselves).
fn widens(from: CastPrim, to: CastPrim) -> bool {
    const WIDENS: [u16; 14] = [
        0b00_0000_0000_0001, // Bool
        0b00_1111_1110_0010, // Char -> U2 I4 U4 I8 U8 F4 F8
        0b00_1101_0101_0100, // I1 -> I2 I4 I8 F4 F8
        0b00_1111_1111_1010, // U1 -> Char I2 U2 I4 U4 I8 U8 F4 F8
        0b00_1101_0101_0000, // I2 -> I4 I8 F4 F8
        0b00_1111_1110_0010, // U2 -> Char I4 U4 I8 U8 F4 F8
        0b00_1101_0100_0000, // I4 -> I8 F4 F8
        0b00_1111_1000_0000, // U4 -> I8 U8 F4 F8
        0b00_1101_0000_0000, // I8 -> F4 F8
        0b00_1110_0000_0000, // U8 -> F4 F8
        0b00_1100_0000_0000, // F4 -> F8
        0b00_1000_0000_0000, // F8
        0b01_0000_0000_0000, // I
        0b10_0000_0000_0000, // U
    ];
    let row = from as usize - CastPrim::Bool as usize;
    let bit = to as usize - CastPrim::Bool as usize;
    WIDENS[row] & (1 << bit) != 0
}

/// `value`, a primitive of kind `from`, as the stack value of the wider kind `to`; `None` when the
/// value does not have `from`'s shape or `to` has no stack value in this build.
fn widen_value(from: CastPrim, to: CastPrim, value: &Value) -> Option<Value> {
    use CastPrim::{Char, I2, I4, I8, U2, U4, U8};
    #[cfg(feature = "float")]
    if from == CastPrim::F4 {
        let Value::Single(single) = value else {
            return None;
        };
        return (to == CastPrim::F8).then(|| Value::Float(f64::from(*single)));
    }
    #[cfg(feature = "float")]
    if from == U8 {
        let Value::Int64(bits) = value else {
            return None;
        };
        let unsigned = *bits as u64;
        return match to {
            CastPrim::F4 => Some(Value::Single(unsigned as f32)),
            CastPrim::F8 => Some(Value::Float(unsigned as f64)),
            _ => None,
        };
    }
    let integer: i64 = match (from, value) {
        (U4, Value::Int32(bits)) => i64::from(*bits as u32),
        (_, Value::Int32(n)) => i64::from(*n),
        (_, Value::Int64(n)) => *n,
        _ => return None,
    };
    match to {
        Char | I2 | U2 | I4 | U4 => Some(Value::Int32(integer as i32)),
        I8 | U8 => Some(Value::Int64(integer)),
        #[cfg(feature = "float")]
        CastPrim::F4 => Some(Value::Single(integer as f32)),
        #[cfg(feature = "float")]
        CastPrim::F8 => Some(Value::Float(integer as f64)),
        _ => None,
    }
}

/// `Environment.get_TickCount()`: the monotonic millisecond count as `int` (the host clock seam),
/// wrapping as .NET's does. Zero without a clock.
///
/// # Errors
/// Never errors.
pub fn environment_tick_count(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(vm.tick_count())))
}

/// The interpreter runs one thread at a time and reports one processor.
///
/// # Errors
/// Never errors.
pub fn environment_processor_count(
    _vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(1)))
}

/// A fresh array of the original strings. A board uses the managed default.
///
/// # Errors
/// The strings and the array must fit in the managed heap.
pub fn environment_get_command_line_args(
    vm: &mut Vm,
    module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    #[cfg(feature = "host-environment")]
    if vm.environment_backend().is_some() {
        let array = vm.command_line_array(module, true)?;
        return Ok(Some(Value::Object(array)));
    }
    #[cfg(not(feature = "host-environment"))]
    let _ = (vm, module);
    Ok(Some(Value::Null))
}

/// The quoted path and arguments, or null for the managed board default.
///
/// # Errors
/// The string must fit in the managed heap.
pub fn environment_get_command_line(
    vm: &mut Vm,
    module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    #[cfg(feature = "host-environment")]
    if vm.environment_backend().is_some() {
        let line = vm.command_line(module);
        return alloc_str(vm, &line).map(Some);
    }
    #[cfg(not(feature = "host-environment"))]
    let _ = (vm, module);
    Ok(Some(Value::Null))
}

/// Ends the managed program without terminating the interpreter's host.
///
/// # Errors
/// The scheduler receives the requested status through [`Trap::ProgramExit`].
pub fn environment_exit(
    _vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Int32(code)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    Err(Trap::ProgramExit(code))
}

/// Whether the desktop uses a single line feed as its line terminator.
///
/// # Errors
/// Never errors.
pub fn environment_uses_line_feed(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let lf = vm.environment_backend().is_some_and(|env| env.uses_line_feed());
    Ok(Some(Value::Int32(i32::from(lf))))
}

/// Supplies PlatformID and four version components. A missing revision is -1.
/// The return value is the service pack name, or null if the host query failed.
///
/// # Errors
/// The caller supplies five integer slots. The service pack must fit in the heap.
pub fn environment_get_os_version(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    use crate::environment::OsVersion;
    let Some(os) = vm.environment_backend().and_then(|env| env.os_version()) else {
        return Ok(Some(Value::Null));
    };
    let Some(&Value::Object(parts)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    // The platform numbers are the values of PlatformID.Win32NT and PlatformID.Unix.
    let (numbers, service_pack) = match os {
        OsVersion::Windows {
            version: [major, minor, build],
            service_pack,
        } => ([2, major, minor, build, 0], service_pack),
        OsVersion::Linux([major, minor, build, revision]) => {
            ([4, major, minor, build, revision], Vec::new())
        }
        OsVersion::MacOS([major, minor, patch]) => ([4, major, minor, patch, -1], Vec::new()),
    };
    for (index, number) in numbers.into_iter().enumerate() {
        if !vm.heap_mut().array_set(parts, index, Value::Int32(number)) {
            return Err(Trap::TypeMismatch(Opcode::Call));
        }
    }
    new_string_of(vm, service_pack).map(Some)
}

/// The managed wrapper validates a null name only on machines with an environment.
///
/// # Errors
/// Never errors.
pub fn environment_has_provider(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from(vm.environment_backend().is_some()))))
}

/// The value of one variable. A machine without a provider always returns null.
///
/// # Errors
/// A non-string argument gives a type mismatch. The result must fit in the
/// managed heap and its string encoding.
pub fn environment_get_variable(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(environment) = vm.environment_backend() else {
        return Ok(Some(Value::Null));
    };
    let value = environment.variable(&string_arg_units(vm, args.first())?);
    Ok(Some(match value {
        Some(units) => new_string_of(vm, units)?,
        None => Value::Null,
    }))
}

/// Pairs of names and values in one string array. The class library builds the dictionary.
///
/// # Errors
/// The strings and array must fit in the managed heap and its string encoding.
pub fn environment_get_entries(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(environment) = vm.environment_backend() else {
        return Ok(Some(Value::Null));
    };
    let entries = environment.variables();
    let count = entries.len().checked_mul(2).ok_or(Trap::OutOfMemory)?;
    let mut values = Vec::new();
    values.try_reserve_exact(count).map_err(|_| Trap::OutOfMemory)?;
    for (name, value) in entries {
        values.push(new_string_of(vm, name)?);
        values.push(new_string_of(vm, value)?);
    }
    let array = vm.heap_mut().try_alloc_array(values).ok_or(Trap::OutOfMemory)?;
    Ok(Some(Value::Object(array)))
}

/// The host's temporary directory. Null selects the board default. An empty
/// string reports a host failure to the managed caller.
///
/// # Errors
/// The result must fit in the managed heap and its string encoding.
pub fn environment_temp_path(
    vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(environment) = vm.environment_backend() else {
        return Ok(Some(Value::Null));
    };
    let path = environment.temp_path().unwrap_or_default();
    new_string_of(vm, path).map(Some)
}

/// The handle (a heap array of prebuilt `TypedReference`s) + cursor index an `ArgIteratorNative`
/// call carries: `args[0]` is the RuntimeArgumentHandle `arglist` produced, `args[1]` the cursor.
#[cfg(feature = "varargs")]
fn arg_iterator_handle(args: &[Value]) -> Result<(crate::object::ObjectRef, i32), Trap> {
    let handle = match args.first() {
        Some(&Value::Object(reference)) => reference,
        Some(Value::Struct(fields)) => match fields.first() {
            Some(&Value::Object(reference)) => reference,
            _ => return Err(Trap::TypeMismatch(Opcode::Call)),
        },
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let index = match args.get(1) {
        Some(&Value::Int32(index)) => index,
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    Ok((handle, index))
}

/// `ArgIteratorNative.Cookie(RuntimeArgumentHandle)`: unwrap the handle `arglist` produced to the
/// VES value ArgIterator stores (the prebuilt TypedReference array) -- identity, since the handle IS
/// that array; the indirection exists only because C# cannot store a RuntimeArgumentHandle in a field.
///
/// # Errors
/// Never errors.
#[cfg(feature = "varargs")]
pub fn arg_iterator_cookie(
    _vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(args.first().cloned().unwrap_or(Value::Null)))
}

/// `ArgIteratorNative.RemainingCount(RuntimeArgumentHandle, int)`: the count of variable arguments
/// not yet consumed -- the handle array's length minus the cursor (never negative).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the handle is not the `arglist` array.
#[cfg(feature = "varargs")]
pub fn arg_iterator_remaining(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (handle, index) = arg_iterator_handle(args)?;
    let len = i32::try_from(vm.heap().array_len(handle).unwrap_or(0)).unwrap_or(i32::MAX);
    Ok(Some(Value::Int32((len - index).max(0))))
}

/// `ArgIteratorNative.GetArg(RuntimeArgumentHandle, int)`: the `index`-th variable argument as the
/// `TypedReference` `arglist` prebuilt (a managed pointer to its frame slot + its type handle).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the handle is not the `arglist` array or the index is out of range.
#[cfg(feature = "varargs")]
pub fn arg_iterator_get(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (handle, index) = arg_iterator_handle(args)?;
    let usize_index = usize::try_from(index).map_err(|_| Trap::TypeMismatch(Opcode::Call))?;
    vm.heap()
        .array_get(handle, usize_index)
        .map(Some)
        .ok_or(Trap::TypeMismatch(Opcode::Call))
}

/// `System.Reflection.MemberInfo.get_Name` (the `Name` property): a type's simple (unqualified) name --
/// "Int32", "String", "Program" -- or a member's. The receiver `this` is the `Type` or the member,
/// modeled as its asm-folded token; the loader recorded the name under that key.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
pub fn type_get_name(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    if let Some(name) = member_name(module, handle as u64) {
        return alloc_str(vm, name).map(Some);
    }
    let name = array_or_pointer_text(module, handle as u64, false).ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    alloc_str(vm, &name).map(Some)
}

/// The name of an array type or a pointer type, or its full name: that of its innermost element type with
/// the signs behind it ([`array_or_pointer`]).
fn array_or_pointer_text(module: &Module, handle: u64, full: bool) -> Option<String> {
    let (element, behind) = array_or_pointer(module, handle)?;
    let name = if full {
        type_handle_text(module, element as i64)?
    } else {
        String::from(module.type_name_by_handle(module.canonical_type_handle(element).unwrap_or(element))?)
    };
    Some(name + &behind)
}

/// An array type or a pointer type, which no row of the metadata declares, as reflection writes it: the
/// handle of its innermost element type, and what stands behind that type's name, such as `[,][]` for a
/// vector of rectangular arrays. `None` for any other type.
fn array_or_pointer(module: &Module, handle: u64) -> Option<(u64, String)> {
    let mut shape = type_shape(module, handle)?;
    let mut behind = String::new();
    loop {
        // The signs of the innermost shape stand first.
        match &shape {
            CastElem::Pointer(_) => behind.insert_str(0, "*"),
            CastElem::Array(_) => behind.insert_str(0, "[]"),
            CastElem::MdArray { rank, .. } => {
                behind.insert_str(0, if *rank == 1 { "*]" } else { "]" });
                for _ in 1..*rank {
                    behind.insert_str(0, ",");
                }
                behind.insert_str(0, "[");
            }
            _ if behind.is_empty() => return None,
            element => return Some((element_handle(module, element)?, behind)),
        }
        shape = element_of(shape)?;
    }
}

/// The reflection record of an array type or a pointer type. Each is a public class. An array type
/// derives from `System.Array` (ECMA-335 6th ed I.8.9.1), and a pointer type from nothing. Its namespace
/// is that of the element type.
fn array_or_pointer_type(module: &Module, handle: u64) -> Option<crate::module::ReflectType> {
    let (element, _) = array_or_pointer(module, handle)?;
    Some(crate::module::ReflectType {
        namespace: module.reflect_type(element)?.namespace,
        full_name: array_or_pointer_text(module, handle, true)?,
        is_enum: false,
        is_value_type: false,
        is_interface: false,
        is_abstract: false,
        is_public: true,
        base_handle: array_base(module, handle).and_then(|base| module.type_handle_of(base)).unwrap_or(0),
        generic_definition: false,
        constructed_generic: false,
    })
}

/// The name of a type or a member: as the loader recorded it for the token or, for a field, which a
/// trimmed module names in the index of its type's fields alone, from there.
fn member_name(module: &Module, handle: u64) -> Option<&str> {
    module.type_name_by_handle(handle).or_else(|| module.member_row_owner(handle).map(|(_, name)| name))
}

/// The reflection metadata the loader recorded for the receiver `Type` (the first argument, a
/// native int holding the type's asm-folded token). Shared by the `System.Type` introspection
/// intrinsics below.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle or names no recorded type.
#[inline(never)]
fn reflect_type_of(
    module: &Module,
    args: &[Value],
) -> Result<crate::module::ReflectType, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    module
        .reflect_type(handle as u64)
        .or_else(|| array_or_pointer_type(module, handle as u64))
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))
}

/// Reads a boolean kind bit from the receiver `Type`'s recorded reflection metadata (a C# `bool`
/// is a 0/1 `int32` on the stack).
#[inline(never)]
fn type_kind_bit(
    module: &Module,
    args: &[Value],
    pick: fn(&crate::module::ReflectType) -> bool,
) -> Result<Option<Value>, Trap> {
    let info = reflect_type_of(module, args)?;
    Ok(Some(Value::Int32(i32::from(pick(&info)))))
}

/// `System.Type.get_FullName` (`Type.FullName`): the type's `namespace.name`.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
pub fn type_get_full_name(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else { return Err(Trap::TypeMismatch(Opcode::Callvirt)) };
    let full = module.reflect_type(handle as u64).map(|info| info.full_name)
        .or_else(|| array_or_pointer_text(module, handle as u64, true))
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    alloc_str(vm, &full).map(Some)
}

/// `System.Type.get_Namespace` (`Type.Namespace`): the type's namespace, or null for a type in
/// the global namespace (matching .NET).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
#[cfg(feature = "reflection")]
pub fn type_get_namespace(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let info = reflect_type_of(module, args)?;
    if info.namespace.is_empty() {
        Ok(Some(Value::Null))
    } else {
        let namespace = info.namespace.clone();
        alloc_str(vm, &namespace).map(Some)
    }
}

/// `System.Type.get_IsEnum` (`Type.IsEnum`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
pub fn type_is_enum(_vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    type_kind_bit(module, args, |info| info.is_enum)
}

/// `System.RuntimeType.get_IsGenericType` (`Type.IsGenericType`): a generic type definition or a
/// type constructed from one.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
pub fn type_is_generic_type(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    type_kind_bit(module, args, |info| info.generic_definition || info.constructed_generic)
}

/// `System.RuntimeType.get_IsGenericTypeDefinition` (`Type.IsGenericTypeDefinition`): a type
/// definition that owns generic parameters, never a type constructed from one.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
pub fn type_is_generic_type_definition(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    type_kind_bit(module, args, |info| info.generic_definition)
}

/// `System.RuntimeType.get_ContainsGenericParameters` (`Type.ContainsGenericParameters`): whether
/// the type names a generic parameter no argument has replaced. A definition names its own; every
/// type this interpreter constructs is closed, so a constructed type names none.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
pub fn type_contains_generic_parameters(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    type_kind_bit(module, args, |info| info.generic_definition)
}

/// `System.Type.get_IsValueType` (`Type.IsValueType`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
pub fn type_is_value_type(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    type_kind_bit(module, args, |info| info.is_value_type)
}

/// `System.Type.get_IsClass` (`Type.IsClass`): neither an interface nor a value type (.NET's rule).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
pub fn type_is_class(_vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    type_kind_bit(module, args, |info| !info.is_interface && !info.is_value_type)
}

/// `System.Type.get_IsInterface` (`Type.IsInterface`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
pub fn type_is_interface(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    type_kind_bit(module, args, |info| info.is_interface)
}

/// `System.Type.get_IsAbstract` (`Type.IsAbstract`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
#[cfg(feature = "reflection")]
pub fn type_is_abstract(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    type_kind_bit(module, args, |info| info.is_abstract)
}

/// `System.Type.get_IsPublic` (`Type.IsPublic`): public top-level visibility.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
#[cfg(feature = "reflection")]
pub fn type_is_public(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    type_kind_bit(module, args, |info| info.is_public)
}

/// `System.Type.get_IsNotPublic` (`Type.IsNotPublic`): the complement of `IsPublic` for a
/// top-level type.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
#[cfg(feature = "reflection")]
pub fn type_is_not_public(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    // A nested type is neither public nor not public. A sign behind the bracket is that of a type argument.
    type_kind_bit(module, args, |info| !info.is_public && !info.full_name.bytes().take_while(|&byte| byte != b'[').any(|byte| byte == b'+'))
}

// An inner signature of a TypeSpec and a vector created at run time need
// no metadata rows of their own. Above the assembly and token, the handle
// counts the layers removed from the signature, then the vectors built
// around the result. The top bit belongs to parameter keys.
const ELEMENT_STEP: u64 = 1 << 40;
const VECTOR_STEP: u64 = 1 << 56;

/// `System.Array` where `handle` names an array type.
fn array_base(module: &Module, handle: u64) -> Option<TypeId> {
    match type_shape(module, handle)? {
        CastElem::Array(_) | CastElem::MdArray { .. } => module.intrinsic_type_id(crate::module::IntrinsicType::Array),
        _ => None,
    }
}

/// Whether `handle` names a type that has no token of its own, only a shape ([`type_shape`]). The low half of
/// such a handle is the token of another type.
pub(crate) fn has_no_token(handle: u64) -> bool {
    handle >= ELEMENT_STEP
}

/// The handle of the type of a vector, an array of one dimension, whose elements are of the type `element`.
/// `None` past the depth that a handle can count.
#[must_use]
pub fn vector_type(element: u64) -> Option<u64> {
    element.checked_add(VECTOR_STEP).filter(|&h| h <= i64::MAX as u64)
}

fn element_of(shape: CastElem) -> Option<CastElem> {
    match shape {
        CastElem::Array(element) | CastElem::MdArray { element, .. } | CastElem::Pointer(element) => Some(*element),
        _ => None,
    }
}

/// Reads the same signature from a loaded module or a frozen image.
pub(crate) fn type_shape(module: &Module, handle: u64) -> Option<CastElem> {
    if handle > i64::MAX as u64 {
        return None;
    }
    let token = handle & (ELEMENT_STEP - 1);
    let vectors = handle / VECTOR_STEP;
    let mut shape = match module.cast_elem(token) {
        Some(CastElem::VectorInterface(_)) if vectors != 0 => CastElem::Named(token),
        None if vectors != 0 => CastElem::Named(module.type_handle_of(module.type_id_by_handle(token)?)?),
        shape => shape?,
    };
    for _ in 0..(handle % VECTOR_STEP) / ELEMENT_STEP {
        shape = element_of(shape)?;
    }
    for _ in 0..vectors {
        shape = CastElem::Array(alloc::boxed::Box::new(shape));
    }
    Some(shape)
}

fn array_type_rank(module: &Module, args: &[Value]) -> Option<u32> {
    let Some(&Value::NativeInt(handle)) = args.first() else { return None };
    match type_shape(module, handle as u64)? {
        CastElem::Array(_) => Some(1),
        CastElem::MdArray { rank, .. } => Some(rank),
        _ => None,
    }
}

/// `System.Type.IsArray` recognizes vectors and rectangular arrays by their outer signature.
///
/// # Errors
/// Never errors.
pub fn type_is_array(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from(array_type_rank(module, args).is_some()))))
}

/// Returns the number of dimensions of the outer array.
///
/// # Errors
/// A non-array raises `ArgumentException` (ECMA-335, sixth edition, IV.5.3, System.Type.GetArrayRank).
pub fn type_get_array_rank(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let rank = array_type_rank(module, args)
        .ok_or_else(|| Trap::Refused(RefusedWith::Argument, "The current Type is not an array.".into()))?;
    Ok(Some(Value::Int32(rank as i32)))
}

/// Whether the outer signature denotes an unmanaged pointer.
///
/// # Errors
/// Never errors.
pub fn type_is_pointer(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let pointer = matches!(args.first(), Some(&Value::NativeInt(handle))
        if matches!(type_shape(module, handle as u64), Some(CastElem::Pointer(_))));
    Ok(Some(Value::Int32(i32::from(pointer))))
}

/// Returns the immediate element of an array or pointer, or null for a type without an element
/// (ECMA-335, sixth edition, IV.5.3, System.Type.GetElementType).
///
/// # Errors
/// Never errors.
pub fn type_get_element_type(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else { return Ok(Some(Value::Null)) };
    let handle = handle as u64;
    let element = if (VECTOR_STEP..=i64::MAX as u64).contains(&handle) {
        Some(handle - VECTOR_STEP)
    } else {
        match type_shape(module, handle).and_then(element_of) {
            Some(CastElem::Array(_) | CastElem::MdArray { .. } | CastElem::Pointer(_)) => Some(handle + ELEMENT_STEP),
            Some(leaf) => element_handle(module, &leaf),
            None => None,
        }
    };
    Ok(Some(element.map_or(Value::Null, |h| type_reference(vm, module, h))))
}

/// The handle of the type a recorded element shape names: a named type's own handle, or the class
/// library's definition of a primitive, `void`, `string` or `object`. `None` for a constructed shape
/// (a pointer, an array), which no handle names.
pub(crate) fn element_handle(module: &Module, element: &CastElem) -> Option<u64> {
    let name = match element {
        CastElem::Named(handle) => return Some(*handle),
        CastElem::Void => "System.Void",
        CastElem::String => "System.String",
        CastElem::Object => "System.Object",
        CastElem::Prim(prim) => match prim {
            CastPrim::Bool => "System.Boolean",
            CastPrim::Char => "System.Char",
            CastPrim::I1 => "System.SByte",
            CastPrim::U1 => "System.Byte",
            CastPrim::I2 => "System.Int16",
            CastPrim::U2 => "System.UInt16",
            CastPrim::I4 => "System.Int32",
            CastPrim::U4 => "System.UInt32",
            CastPrim::I8 => "System.Int64",
            CastPrim::U8 => "System.UInt64",
            CastPrim::F4 => "System.Single",
            CastPrim::F8 => "System.Double",
            CastPrim::I => "System.IntPtr",
            CastPrim::U => "System.UIntPtr",
        },
        _ => return None,
    };
    module.type_handle_by_name(name).or_else(|| {
        // The base library records type names even without the reflection tables.
        let id = (0..module.type_count() as u32).find(|&id| module.type_full_name(id) == Some(name))?;
        module.type_handle_of(id)
    })
}

/// The type that [`element_handle`] finds for an element shape.
#[cfg(feature = "code-in-place")]
pub(crate) fn element_type(module: &Module, element: &CastElem) -> Option<TypeId> {
    module.type_id_by_handle(element_handle(module, element)?)
}

/// `System.Type.IsAssignableFrom(Type)`: whether an instance of the receiver can be assigned from
/// an instance of `c`.
///
/// Partition IV gives three true-cases and one false-case, and this implements exactly those:
/// false when `c` is null; otherwise true if `c` and the receiver are the same type, if the
/// receiver is in `c`'s INHERITANCE HIERARCHY, or if the receiver is an interface and `c` supports
/// it. `Module::is_subtype` covers the first two together (its walk starts at `c` itself, so
/// identity falls out of it) and `Module::implements_interface` covers the third, walking both the
/// base chain and the interface-extends graph.
///
/// THE DIRECTION IS THE THING TO GET RIGHT AND IT READS BACKWARDS: the RECEIVER is the target being
/// assigned TO, and `c` is the source. So the subtype question is "is `c` a subtype of the
/// receiver", not the reverse -- `typeof(object).IsAssignableFrom(typeof(string))` is true and the
/// swap is silently false for every pair that is not identical.
///
/// An unresolvable handle on either side answers FALSE rather than trapping. A `Type` the module
/// cannot resolve is one this program cannot have an instance of, so nothing is assignable from it
/// -- and a predicate that traps where .NET answers a boolean would turn a legal test into a fault.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
pub fn type_is_assignable_from(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(receiver)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let source = match args.get(1) {
        Some(&Value::NativeInt(handle)) => handle as u64,
        Some(&Value::Null) | None => return Ok(Some(Value::Int32(0))),
        Some(_) => return Err(Trap::TypeMismatch(Opcode::Callvirt)),
    };
    // An array type has no `TypeId`. The rule that a cast of such an array follows decides it.
    if let Some(assignable) = crate::interp::array_assignable(module, receiver as u64, source) {
        return Ok(Some(Value::Int32(i32::from(assignable))));
    }
    let (Some(target_id), Some(source_id)) = (
        module.type_id_by_handle(receiver as u64),
        module.type_id_by_handle(source),
    ) else {
        return Ok(Some(Value::Int32(i32::from(receiver as u64 == source))));
    };
    // A boxed value of T is also an instance of Nullable<T>.
    #[cfg(feature = "generics")]
    if module.nullable_underlying(target_id).and_then(|inner| module.type_id_by_handle(inner)) == Some(source_id) {
        return Ok(Some(Value::Int32(1)));
    }
    // An interface has no base class, and an object of any interface type is an `object` all the same.
    let assignable = module.is_subtype(source_id, target_id)
        || module.implements_interface(source_id, target_id)
        || module.type_handle_of(target_id).is_some_and(|target| is_object_handle(module, target));
    Ok(Some(Value::Int32(i32::from(assignable))))
}

/// `System.Type.get_Assembly` (`Type.Assembly`): the declaring assembly, modeled as its id in
/// the high 32 bits (the id the type was folded with) and the Assembly row's token
/// ([`ASSEMBLY_ROW`]) in the low. A pointer or array type belongs to the
/// assembly of its element type, as .NET answers (`typeof(int*).Assembly` and
/// `typeof(int[]).Assembly` are the class library's), whichever assembly's type specification
/// named it; ECMA-335 6th ed IV.5.3's System.Type.Assembly is the assembly in which the type is
/// declared, which it does not define for a pointer or an array.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
#[cfg(feature = "reflection")]
pub fn type_get_assembly(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let assembly_handle = (declaring_type_handle(module, handle as u64) & ASSEMBLY_ID) | ASSEMBLY_ROW;
    Ok(Some(Value::NativeInt(assembly_handle as i64)))
}

/// The handle of the type whose assembly declares the type `handle` names: for a pointer or array
/// type, its innermost element type's defining handle (`int**` and `int*[]` are the class library's,
/// as `int` is, and an element another assembly declares is that assembly's, as .NET answers;
/// ECMA-335 6th ed IV.5.3's System.Type.Assembly, the assembly in which the type is
/// declared, does not define it for a pointer or an array); for any other type, its defining handle;
/// `handle` itself where no handle names the element.
#[cfg(feature = "reflection")]
fn declaring_type_handle(module: &Module, handle: u64) -> u64 {
    let Some(mut shape) = canonical_reflect_handle(module, handle as i64) else {
        return handle;
    };
    loop {
        shape = match shape {
            CastElem::Pointer(element) | CastElem::Array(element) | CastElem::MdArray { element, .. } => *element,
            leaf => return element_handle(module, &leaf).unwrap_or(handle),
        };
    }
}

/// The high half of an asm-folded handle: the assembly id.
#[cfg(feature = "reflection")]
const ASSEMBLY_ID: u64 = 0xFFFF_FFFF_0000_0000;

/// The low half of an `Assembly` value: the token of the Assembly table's one row (ECMA-335 6th
/// ed II.22.2), beside the assembly's id. Never zero, so the class library's assembly, whose id is
/// 0, is not the integer 0, which `brtrue` and `brfalse` read as a null reference (ECMA-335 6th ed
/// III.3.18 and III.3.17).
#[cfg(feature = "reflection")]
const ASSEMBLY_ROW: u64 = 0x2000_0001;

/// The low half of a `Module` value: the token of the Module table's one row (ECMA-335 6th ed
/// II.22.30), beside the id of the assembly the module belongs to.
#[cfg(feature = "reflection")]
const MODULE_ROW: u64 = 0x0000_0001;

/// `System.Type.Module` (`Type.Module`): the module that declares the type -- the one module of
/// the assembly [`type_get_assembly`] answers for it, as that assembly's id with the Module row's
/// token.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
#[cfg(feature = "reflection")]
pub fn type_get_module(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(Value::NativeInt(assembly)) = type_get_assembly(vm, module, args)? else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    Ok(Some(Value::NativeInt((((assembly as u64) & ASSEMBLY_ID) | MODULE_ROW) as i64)))
}

/// `System.Reflection.Module.Assembly`: the assembly the receiver module belongs to, its handle with
/// the Module row's token replaced by the Assembly row's.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a module handle.
#[cfg(feature = "reflection")]
pub fn module_get_assembly(_vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    Ok(Some(Value::NativeInt((((handle as u64) & ASSEMBLY_ID) | ASSEMBLY_ROW) as i64)))
}

/// The `System.Reflection.BindingFlags` a member lookup reads, at the values .NET gives them.
#[cfg(feature = "reflection")]
mod binding {
    /// Compare names without regard to case.
    pub const IGNORE_CASE: i32 = 0x01;
    /// The type's own members alone, none that it inherits.
    pub const DECLARED_ONLY: i32 = 0x02;
    pub const INSTANCE: i32 = 0x04;
    pub const STATIC: i32 = 0x08;
    pub const PUBLIC: i32 = 0x10;
    pub const NON_PUBLIC: i32 = 0x20;
    /// The static members of the base classes as well.
    pub const FLATTEN_HIERARCHY: i32 = 0x40;
    /// What a lookup that takes no flags looks for.
    pub const DEFAULT: i32 = INSTANCE | STATIC | PUBLIC;
}

/// The `BindingFlags` argument of a member lookup: an int-backed enum, passed by value, and the
/// default lookup where the caller passes none.
#[cfg(feature = "reflection")]
fn binding_flags(argument: Option<&Value>) -> i32 {
    match argument {
        Some(&Value::Int32(flags)) => flags,
        _ => binding::DEFAULT,
    }
}

/// Whether `flags` select a member with the given static and public bits. An inherited static member
/// takes `FlattenHierarchy` as well.
#[cfg(feature = "reflection")]
fn binding_flags_match(flags: i32, is_static: bool, is_public: bool, inherited: bool) -> bool {
    let scope = match (is_static, inherited) {
        (false, _) => binding::INSTANCE,
        (true, false) => binding::STATIC,
        (true, true) => binding::STATIC | binding::FLATTEN_HIERARCHY,
    };
    let wanted = scope | if is_public { binding::PUBLIC } else { binding::NON_PUBLIC };
    flags & wanted == wanted
}

/// Whether a lookup for `wanted` under `flags` finds a member of the name `name`; every member,
/// where the lookup names none.
#[cfg(feature = "reflection")]
fn name_matches(wanted: Option<&str>, flags: i32, name: &str) -> bool {
    wanted.is_none_or(|wanted| {
        wanted == name || (flags & binding::IGNORE_CASE != 0 && wanted.eq_ignore_ascii_case(name))
    })
}

/// The base class of the type `handle`, `System.Array` for an array type.
#[cfg(feature = "reflection")]
fn base_class(module: &Module, handle: u64) -> Option<TypeId> {
    match module.type_id_by_handle(handle) {
        Some(type_id) => module.type_base(type_id),
        None => array_base(module, handle),
    }
}

/// The types whose members a lookup on the type `handle` reads under `flags`: the type and, unless
/// `DeclaredOnly` ends the walk there, each of its base classes, nearest first. An interface has no
/// base class, so a lookup on one finds its own members alone, as on .NET.
#[cfg(feature = "reflection")]
fn declaring_types(module: &Module, handle: u64, flags: i32) -> Vec<u64> {
    let mut types = alloc::vec![handle];
    if flags & binding::DECLARED_ONLY != 0 {
        return types;
    }
    let mut walk = base_class(module, handle);
    while let Some(base) = walk {
        types.extend(module.type_handle_of(base));
        walk = module.type_base(base);
    }
    types
}

/// The fields that a lookup on the type `handle` under `flags` finds, of the name `wanted` where it
/// names one: the type's own, in its list's order, then each base class's. A field a base class
/// declares private is not there, and one that a nearer class hides is there beside the one that
/// hides it.
#[cfg(feature = "reflection")]
fn selected_fields(module: &Module, handle: u64, flags: i32, wanted: Option<&str>) -> Vec<u64> {
    let mut selected = Vec::new();
    for (depth, declaring) in declaring_types(module, handle, flags).into_iter().enumerate() {
        for field in module.type_fields(declaring) {
            let inherited = depth > 0;
            if !(inherited && field.is_private)
                && binding_flags_match(flags, field.is_static, field.is_public, inherited)
                && (wanted.is_none() || member_name(module, field.handle).is_some_and(|name| name_matches(wanted, flags, name)))
            {
                selected.push(field.handle);
            }
        }
    }
    selected
}

/// The methods that a lookup on the type `handle` under `flags` finds, of those whose name `wanted`
/// accepts: the type's own, as declared, then each base class's. Constructors are not among them.
///
/// A method a base class declares private is not there, unless it is virtual, as an explicit
/// implementation of an interface's member is. A virtual one is there once, as its nearest override
/// ([`Overrides`]), and one that a nearer class hides is there beside the method that hides it.
#[cfg(feature = "reflection")]
fn selected_methods(module: &Module, handle: u64, flags: i32, wanted: &dyn Fn(&str) -> bool) -> Vec<u64> {
    let mut selected = Vec::new();
    let of = module.type_id_by_handle(handle).or_else(|| base_class(module, handle));
    let mut overrides = Overrides { of, abstract_ones: Vec::new() };
    for (depth, declaring) in declaring_types(module, handle, flags).into_iter().enumerate() {
        let inherited = depth > 0;
        for method in module.type_methods(declaring) {
            if !member_name(module, method.handle).is_some_and(wanted) {
                continue;
            }
            let attributes = module.method_attrs(method.handle).unwrap_or(0);
            let is_virtual = attributes & METHOD_VIRTUAL != 0;
            if is_virtual && overrides.replace(module, method.handle, attributes, inherited) {
                continue;
            }
            let is_private = attributes & METHOD_ACCESS == METHOD_PRIVATE;
            if !(inherited && is_private && !is_virtual)
                && binding_flags_match(flags, method.is_static, method.is_public, inherited)
            {
                selected.push(method.handle);
            }
        }
    }
    selected
}

/// `MethodAttributes.MemberAccessMask` (ECMA-335 6th ed II.23.1.10).
#[cfg(feature = "reflection")]
const METHOD_ACCESS: u32 = 0x0007;

/// `MethodAttributes.Private` (ECMA-335 6th ed II.23.1.10), under [`METHOD_ACCESS`].
#[cfg(feature = "reflection")]
const METHOD_PRIVATE: u32 = 0x0001;

/// `MethodAttributes.Public` (ECMA-335 6th ed II.23.1.10), under [`METHOD_ACCESS`].
#[cfg(feature = "reflection")]
const METHOD_PUBLIC: u32 = 0x0006;

/// `MethodAttributes.Virtual` (ECMA-335 6th ed II.23.1.10).
#[cfg(feature = "reflection")]
const METHOD_VIRTUAL: u32 = 0x0040;

/// Which virtual methods of its base classes the type a lookup reads overrides. A method is
/// overridden when a virtual call of it on an object of that type runs another one, which the rule a
/// `callvirt` dispatches by answers. An override that is itself abstract has no body for a call to
/// run, so the walk keeps the signatures of those it has passed.
#[cfg(feature = "reflection")]
struct Overrides {
    of: Option<TypeId>,
    abstract_ones: Vec<u32>,
}

#[cfg(feature = "reflection")]
impl Overrides {
    /// Whether a class nearer to the type overrides the virtual method `handle`, whose attributes are
    /// `attributes`. The methods are asked for in the order the walk meets them, the type's own first.
    fn replace(&mut self, module: &Module, handle: u64, attributes: u32, inherited: bool) -> bool {
        let token = lamella_token::Token(handle as u32);
        let method = module.resolve_by_handle(handle);
        let signature = module
            .call_target((handle >> 32) as u8, token)
            .map(|(signature, _)| signature)
            .or_else(|| module.abstract_method_sig(handle));
        let runs = |signature: Option<u32>, method, on: TypeId| {
            crate::interp::resolve_callvirt(module, method, signature, Some(on), None)
        };
        let by_abstract = self.abstract_ones.iter().position(|&nearer| match method {
            Some(method) => module.method_type(method).is_some_and(|on| runs(Some(nearer), None, on) == Some(method)),
            None => signature == Some(nearer),
        });
        let starts_its_slot = attributes & METHOD_NEW_SLOT != 0;
        match by_abstract {
            Some(position) if starts_its_slot => {
                self.abstract_ones.remove(position);
            }
            None if method.is_none() && !starts_its_slot => self.abstract_ones.extend(signature),
            _ => {}
        }
        by_abstract.is_some()
            || (inherited
                && self.of.and_then(|on| runs(signature, method, on)).is_some_and(|run| Some(run) != method))
    }
}

/// `System.RuntimeType.GetFields(BindingFlags)`, and behind `GetField` the same with a name: the
/// fields of the type that the flags select ([`selected_fields`]), as a `FieldInfo[]` whose elements are
/// the fields' handles.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
#[cfg(feature = "reflection")]
pub fn type_get_fields(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let wanted = string_value(vm, args.get(2));
    let fields = selected_fields(module, handle as u64, binding_flags(args.get(1)), wanted.as_deref());
    Ok(Some(handle_array(vm, module, "System.Reflection.FieldInfo", fields.into_iter().map(Some))))
}

/// `System.RuntimeType.GetMethods(BindingFlags)`, and behind `GetMethod` the same with a name: the
/// methods of the type that the flags select ([`selected_methods`]), as a `MethodInfo[]` whose elements
/// are the methods' handles.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
#[cfg(feature = "reflection")]
pub fn type_get_methods(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let flags = binding_flags(args.get(1));
    let wanted = string_value(vm, args.get(2));
    let methods =
        selected_methods(module, handle as u64, flags, &|name| name_matches(wanted.as_deref(), flags, name));
    Ok(Some(handle_array(vm, module, "System.Reflection.MethodInfo", methods.into_iter().map(Some))))
}

/// An array of the class library's class `class`, a `FieldInfo[]` for one, that holds the members or types
/// whose handles are given, null for a `None`. A module that holds no such class records no element type.
#[cfg(feature = "reflection")]
fn handle_array(vm: &mut Vm, module: &Module, class: &str, handles: impl Iterator<Item = Option<u64>>) -> Value {
    let elements = handles.map(|handle| handle.map_or(Value::Null, |handle| Value::NativeInt(handle as i64))).collect();
    let element_type = module.type_handle_by_name(class).unwrap_or(0);
    Value::Object(vm.heap_mut().alloc_typed_array(elements, element_type))
}

/// `System.Type.GetAccessorPairs(bool, string)` (corlib-internal): the accessors of the type's public
/// properties, or of its public events, which `GetProperty`, `GetProperties`, `GetEvent` and
/// `GetEvents` build their answers from. Each member is two elements of the array: the getter and the
/// setter of a property, the methods that add and remove an event's handler, null for one the type does
/// not have. With a name, the members of that name alone.
///
/// As on .NET: both accessors are of the type that declares the member; one that a base class declares
/// private is not there, nor is a static member of a base class; a member is public when one of its
/// accessors is; and a member that a nearer class hides is left out -- a property where the nearer one
/// has its name, its type and its index parameters, an event where it has its name.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
#[cfg(feature = "reflection")]
pub fn type_get_accessors(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    struct Member<'m> {
        declaring: u64,
        name: &'m str,
        /// The types of a property's index parameters, then its own.
        signature: Vec<u64>,
        accessors: [Option<u64>; 2],
    }
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let events = matches!(args.get(1), Some(&Value::Int32(value)) if value != 0);
    let wanted = string_value(vm, args.get(2));
    let prefixes: [&str; 2] = if events { ["add_", "remove_"] } else { ["get_", "set_"] };
    fn accessor_of<'n>(prefixes: &[&str; 2], name: &'n str) -> Option<(usize, &'n str)> {
        prefixes.iter().enumerate().find_map(|(which, prefix)| Some((which, name.strip_prefix(prefix)?)))
    }
    let methods = selected_methods(module, handle as u64, binding::DEFAULT | binding::NON_PUBLIC, &|name| {
        accessor_of(&prefixes, name).is_some_and(|(_, member)| name_matches(wanted.as_deref(), 0, member))
    });
    let same = |left: &[u64], right: &[u64]| {
        left.len() == right.len()
            && left.iter().zip(right).all(|(&left, &right)| reflect_handles_equal(module, left as i64, right as i64))
    };
    let mut members: Vec<Member<'_>> = Vec::new();
    for method in methods {
        let Some((which, name)) = member_name(module, method).and_then(|name| accessor_of(&prefixes, name)) else {
            continue;
        };
        let Some(declaring) = member_owner(module, method) else {
            continue;
        };
        let mut signature: Vec<u64> = Vec::new();
        if !events {
            signature.extend(module.method_params(method).iter().map(|parameter| parameter.type_handle));
            if which == 0 {
                signature.push(module.member_type(method).unwrap_or(0));
            }
        }
        let same_member = |member: &&mut Member<'_>| {
            member.declaring == declaring && member.name == name && same(&member.signature, &signature)
        };
        if let Some(member) = members.iter_mut().find(same_member) {
            member.accessors[which] = Some(method);
            continue;
        }
        let mut accessors = [None; 2];
        accessors[which] = Some(method);
        members.push(Member { declaring, name, signature, accessors });
    }
    members.retain(|member| {
        let row = if events {
            module.type_event_handle(member.declaring, member.name)
        } else {
            module.type_property_handle(member.declaring, member.name)
        };
        row.is_some()
    });
    let mut pairs: Vec<Option<u64>> = Vec::new();
    for (position, member) in members.iter().enumerate() {
        let hidden = members[..position]
            .iter()
            .any(|nearer| nearer.name == member.name && (events || same(&nearer.signature, &member.signature)));
        if !hidden && member.accessors.iter().flatten().any(|&method| is_public_method(module, method)) {
            pairs.extend(member.accessors);
        }
    }
    Ok(Some(handle_array(vm, module, "System.Reflection.MethodInfo", pairs.into_iter())))
}

/// The handle of the type that declares the method, constructor or field `member`.
#[cfg(feature = "reflection")]
fn member_owner(module: &Module, member: u64) -> Option<u64> {
    module
        .resolve_by_handle(member)
        .and_then(|method| module.method_type(method))
        .or_else(|| module.field_type((member >> 32) as u8, lamella_token::Token(member as u32)))
        .and_then(|type_id| module.type_handle_of(type_id))
        .or_else(|| module.member_list_owner(member))
}

/// `System.Reflection.MemberInfo.get_DeclaringType`: the type that declares the handle-backed member
/// `this`, as a `Type` handle, or null when it has none the module records.
///
/// Reached by `MethodBase`/`FieldInfo`/`Type`, which ARE their asm-folded tokens. `PropertyInfo` is a
/// managed object and overrides the property instead, so it never arrives here.
///
/// # Errors
/// [`Trap::TypeMismatch`] if `this` is not a member handle.
#[cfg(feature = "reflection")]
pub fn member_declaring_type(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    Ok(Some(match member_owner(module, handle as u64) {
        Some(type_handle) => type_reference(vm, module, type_handle),
        None => Value::Null,
    }))
}

/// `System.Reflection.FieldInfo.get_FieldType` (`FieldInfo.FieldType`) and
/// `System.Reflection.MethodInfo.get_ReturnType` (`MethodInfo.ReturnType`): the member's type as a
/// `Type` (its asm-folded handle), as the loader recorded it at load. The Reflection library
/// specifies both as the member's `System.Type`, `System.Void`'s for a method that returns nothing
/// (ECMA-335 6th ed IV.5.5; the members are specified in its CLILibraryTypes.xml).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a member handle.
#[cfg(feature = "reflection")]
pub fn member_get_type(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    Ok(Some(match module.member_type(handle as u64) {
        Some(type_handle) => type_reference(vm, module, type_handle),
        None => Value::Null,
    }))
}

/// `System.Type.get_BaseType` (`Type.BaseType`): the type's base class as a `Type`, or null for an
/// interface or `System.Object`.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a recorded type handle.
pub fn type_get_base_type(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let info = reflect_type_of(module, args)?;
    Ok(Some(if info.base_handle == 0 {
        Value::Null
    } else {
        type_reference(vm, module, info.base_handle)
    }))
}

/// Reads a `MethodBase.Is*` predicate from the receiver method's recorded `MethodAttributes`.
#[cfg(feature = "reflection")]
fn method_attr_bit(
    module: &Module,
    args: &[Value],
    pick: impl Fn(u32) -> bool,
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let attrs = module.method_attrs(handle as u64).unwrap_or(0);
    Ok(Some(Value::Int32(i32::from(pick(attrs)))))
}

/// `System.Reflection.MethodBase.get_IsPublic` (`MethodAttributes` access == `Public`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle.
#[cfg(feature = "reflection")]
pub fn method_is_public(_vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    method_attr_bit(module, args, |attrs| attrs & 0x0007 == 0x0006)
}

/// `System.Reflection.MethodBase.get_IsStatic` (`MethodAttributes.Static`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle.
#[cfg(feature = "reflection")]
pub fn method_is_static(_vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    method_attr_bit(module, args, |attrs| attrs & 0x0010 != 0)
}

/// `System.Reflection.MethodBase.get_IsFinal` (`MethodAttributes.Final`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle.
#[cfg(feature = "reflection")]
pub fn method_is_final(_vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    method_attr_bit(module, args, |attrs| attrs & 0x0020 != 0)
}

/// `System.Reflection.MethodBase.get_IsVirtual` (`MethodAttributes.Virtual`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle.
#[cfg(feature = "reflection")]
pub fn method_is_virtual(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    method_attr_bit(module, args, |attrs| attrs & 0x0040 != 0)
}

/// In a method's recorded attributes, beside its `MethodAttributes`, which are 16 bits (ECMA-335 6th ed II.22.26): it has a
/// type parameter of its own, and nothing says what the parameter is.
#[cfg(feature = "reflection")]
pub const METHOD_IS_OPEN: u32 = 1 << 16;

/// A method whose signature permits a variable argument list.
#[cfg(feature = "reflection")]
pub const METHOD_IS_VARARG: u32 = 1 << 17;

/// `System.Reflection.MethodBase.get_IsOpen`, the class library's own question: whether the method still has a type
/// parameter, its own ([`METHOD_IS_OPEN`]) or one of the type that declares it, so that nothing can call it.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle.
#[cfg(feature = "reflection")]
pub fn method_is_open(_vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let of_an_open_type = || {
        member_owner(module, handle as u64)
            .and_then(|declaring| module.reflect_type(declaring))
            .is_some_and(|declaring| declaring.generic_definition)
    };
    let is_open = module.method_attrs(handle as u64).is_some_and(|attrs| attrs & METHOD_IS_OPEN != 0);
    Ok(Some(Value::Int32(i32::from(is_open || of_an_open_type()))))
}

/// `System.Reflection.MethodBase.get_IsAbstract` (`MethodAttributes.Abstract`).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle.
#[cfg(feature = "reflection")]
pub fn method_is_abstract(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    method_attr_bit(module, args, |attrs| attrs & 0x0400 != 0)
}

/// `System.Reflection.Assembly.GetType(string)`: the type named `name` (a full `namespace.name`)
/// that the receiver's own assembly declares, as a `Type` handle, or null if it declares none by
/// that name, as the 1st edition declares it ("the System.Type object with the specified name
/// defined in the current assembly") and .NET answers. The receiver `this` handle carries the
/// assembly id in its high 32 bits, as `Assembly.GetTypes()` reads it, and a type's handle carries
/// the id of the assembly that declares it in the same bits ([`crate::asm_key`]).
///
/// # Errors
/// Never errors (a missing type or non-string argument yields null).
#[cfg(feature = "reflection")]
pub fn assembly_get_type(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let asm = (reflect_handle(args.first()) as u64 >> 32) as u8;
    let Some(name) = string_value(vm, args.get(1)) else {
        return Ok(Some(Value::Null));
    };
    let found = module
        .type_handle_by_name(&name)
        .filter(|&handle| (handle >> 32) as u8 == asm)
        .or_else(|| {
            module
                .assembly_types(asm)
                .into_iter()
                .find(|&handle| module.reflect_type(handle).is_some_and(|info| info.full_name == name))
        });
    Ok(Some(match found {
        Some(handle) => type_reference(vm, module, handle),
        None => Value::Null,
    }))
}

/// `Assembly.get_FullName()`: the assembly's display name (the loader recorded it, keyed by the
/// assembly id the receiver `this` handle carries in its high 32 bits).
///
/// # Errors
/// Never errors.
#[cfg(feature = "reflection")]
pub fn assembly_full_name(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let asm = (reflect_handle(args.first()) as u64 >> 32) as u8;
    let name = module.assembly_name(asm).unwrap_or("");
    alloc_str(vm, name).map(Some)
}

/// `Assembly.get_EntryPoint()`: the method the program entered, as a `MethodInfo`, for the assembly
/// that carried it (the receiver `this` handle's assembly id, in its high 32 bits); null for every
/// other assembly -- a class library, whatever methods it declares, has none (ECMA-334 2nd ed 4 and
/// 10.1: an application is an assembly that has an entry point).
///
/// # Errors
/// Never errors.
#[cfg(feature = "reflection")]
pub fn assembly_entry_point(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let asm = (reflect_handle(args.first()) as u64 >> 32) as u8;
    let entry = module
        .entry_method()
        .filter(|_| module.entry_assembly() == Some(asm))
        .and_then(|method| method_handle_of(module, method));
    Ok(Some(entry.map_or(Value::Null, |handle| Value::NativeInt(handle as i64))))
}

/// `System.AppDomain.DomainFriendlyName()`: the ENTRY ASSEMBLY'S SIMPLE NAME, which is what .NET
/// answers for `AppDomain.CurrentDomain.FriendlyName` (measured: a program built as `ad-oracle.dll`
/// reports `ad-oracle`).
///
/// The loader records assembly names in their `Assembly.FullName` form -- `name, Version=...,
/// Culture=..., PublicKeyToken=...` -- so the simple name is the head of that, up to the first
/// comma. Trimmed rather than re-derived, because the loader's spelling is the one `Assembly`
/// itself answers and a second derivation could disagree with it.
///
/// Empty when nothing entered an assembly (a library loaded for inspection, or a session driven at
/// a method the caller chose): .NET always has an entry assembly and this runtime need not.
///
/// # Errors
/// Never errors.
pub fn app_domain_friendly_name(
    vm: &mut Vm,
    module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let full = module
        .entry_assembly()
        .and_then(|asm| module.assembly_name(asm))
        .unwrap_or("");
    let simple = match full.find(',') {
        Some(comma) => &full[..comma],
        None => full,
    };
    alloc_str(vm, simple).map(Some)
}

/// `System.AppDomain.DomainAssemblies()`: every loaded assembly as an `Assembly[]` of handles, in
/// load order (corlib, then each deployed library, then the program -- which is ascending assembly
/// id).
///
/// An `Assembly` handle is its assembly id in the high 32 bits with the Assembly row's token
/// ([`ASSEMBLY_ROW`]), the same shape `Type.get_Assembly` produces from a type handle -- so a
/// handle from here and one reached through `typeof(T).Assembly` compare equal for the same
/// assembly.
///
/// # Errors
/// Never errors.
#[cfg(feature = "reflection")]
pub fn app_domain_assemblies(
    vm: &mut Vm,
    module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    let assemblies = module.assembly_ids().into_iter().map(|asm| Some((u64::from(asm) << 32) | ASSEMBLY_ROW));
    Ok(Some(handle_array(vm, module, "System.Reflection.Assembly", assemblies)))
}

/// `Assembly.GetTypes()`: the assembly's declared types as a `Type[]` of their handles (the loader
/// recorded them, the `<Module>` pseudo-type excluded). Empty if none recorded.
///
/// # Errors
/// Never errors.
#[cfg(feature = "reflection")]
pub fn assembly_get_types(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let asm = (reflect_handle(args.first()) as u64 >> 32) as u8;
    let types = module.assembly_types(asm).into_iter().map(|handle| Some(module.canonical_type_handle(handle).unwrap_or(handle)));
    Ok(Some(handle_array(vm, module, "System.Type", types)))
}

/// A raw native pointer argument (the managed `Marshal` methods pass `IntPtr.ToInt64()`, a `long`).
fn marshal_ptr(args: &[Value], index: usize) -> u64 {
    match args.get(index) {
        Some(&Value::Int64(value)) => value as u64,
        Some(&Value::Int32(value)) => value as u64,
        Some(&Value::NativeInt(value)) => value as u64,
        _ => 0,
    }
}

/// An integer value argument (a byte / short / int / long to write), read from its slot.
fn marshal_int(args: &[Value], index: usize) -> i64 {
    match args.get(index) {
        Some(&Value::Int64(value)) => value,
        Some(&Value::Int32(value)) => i64::from(value),
        _ => 0,
    }
}

/// `Marshal.AllocHGlobal(long)`: allocate `size` zeroed off-heap bytes through the memory seam,
/// returning the `IntPtr`-encoded base as a `long` (0 == `IntPtr.Zero`: failure or no backend).
///
/// # Errors
/// Never errors (a missing backend yields 0).
pub fn marshal_alloc_hglobal(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let size = marshal_int(args, 0).max(0) as u64;
    let ptr = vm.memory_backend().map_or(0, |mem| mem.alloc(size));
    Ok(Some(Value::Int64(ptr as i64)))
}

/// `Marshal.FreeHGlobal(long)`: free a block previously returned by [`marshal_alloc_hglobal`].
///
/// # Errors
/// Never errors.
pub fn marshal_free_hglobal(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let ptr = marshal_ptr(args, 0);
    if let Some(mem) = vm.memory_backend() {
        mem.free(ptr);
    }
    Ok(None)
}

/// Reads `N` little-endian bytes at the pointer argument through the memory seam, zero-filling on an
/// out-of-bounds / missing-backend read. Shared by the `Marshal.Read*` intrinsics.
fn marshal_read<const N: usize>(vm: &mut Vm, args: &[Value]) -> [u8; N] {
    let ptr = marshal_ptr(args, 0);
    let mut buf = [0u8; N];
    if let Some(mem) = vm.memory_backend() {
        mem.read(ptr, &mut buf);
    }
    buf
}

/// Writes the little-endian `bytes` at the pointer argument through the memory seam (a no-op out of
/// bounds / with no backend). Shared by the `Marshal.Write*` intrinsics.
fn marshal_write(vm: &mut Vm, args: &[Value], bytes: &[u8]) {
    let ptr = marshal_ptr(args, 0);
    if let Some(mem) = vm.memory_backend() {
        mem.write(ptr, bytes);
    }
}

/// `Marshal.ReadByte(long)` -> the byte at `ptr` (an `Int32` slot).
///
/// # Errors
/// Never errors.
pub fn marshal_read_byte(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from(marshal_read::<1>(vm, args)[0]))))
}

/// `Marshal.ReadInt16(long)` -> the 16-bit value at `ptr` (an `Int32` slot).
///
/// # Errors
/// Never errors.
pub fn marshal_read_int16(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from(i16::from_le_bytes(marshal_read::<2>(vm, args))))))
}

/// `Marshal.ReadInt32(long)` -> the 32-bit value at `ptr`.
///
/// # Errors
/// Never errors.
pub fn marshal_read_int32(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from_le_bytes(marshal_read::<4>(vm, args)))))
}

/// `Marshal.ReadInt64(long)` -> the 64-bit value at `ptr` (also backs `ReadIntPtr`).
///
/// # Errors
/// Never errors.
pub fn marshal_read_int64(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int64(i64::from_le_bytes(marshal_read::<8>(vm, args)))))
}

/// `Marshal.WriteByte(long, byte)`: write the low byte of the value at `ptr`.
///
/// # Errors
/// Never errors.
pub fn marshal_write_byte(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    marshal_write(vm, args, &[marshal_int(args, 1) as u8]);
    Ok(None)
}

/// `Marshal.WriteInt16(long, short)`: write the 16-bit value (little-endian) at `ptr`.
///
/// # Errors
/// Never errors.
pub fn marshal_write_int16(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    marshal_write(vm, args, &(marshal_int(args, 1) as i16).to_le_bytes());
    Ok(None)
}

/// `Marshal.WriteInt32(long, int)`: write the 32-bit value (little-endian) at `ptr`.
///
/// # Errors
/// Never errors.
pub fn marshal_write_int32(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    marshal_write(vm, args, &(marshal_int(args, 1) as i32).to_le_bytes());
    Ok(None)
}

/// `Marshal.WriteInt64(long, long)`: write the 64-bit value (little-endian) at `ptr` (also backs
/// `WriteIntPtr`).
///
/// # Errors
/// Never errors.
pub fn marshal_write_int64(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    marshal_write(vm, args, &marshal_int(args, 1).to_le_bytes());
    Ok(None)
}

/// A 32-bit unsigned intrinsic argument. A C# `uint` is an ECMA I4 slot, so it arrives as an
/// `Int32` (a wider `Int64`/`IntPtr` slot is also accepted); its bit pattern is the address/value.
fn mmio_u32(args: &[Value], index: usize) -> u32 {
    match args.get(index) {
        Some(&Value::Int32(value)) => value as u32,
        Some(&Value::Int64(value)) => value as u32,
        _ => 0,
    }
}

/// `Lamella.Hardware.Mmio.Write32(uint address, uint value)`: a VOLATILE 32-bit store to a
/// memory-mapped hardware register -- the register-access seam a C# peripheral driver (e.g.
/// `System.Device.Gpio`) crosses. The core stays unsafe-free: [`Vm::mmio_write`] routes to the
/// embedder's volatile-store seam on a device, or the host simulated register file for testing.
///
/// # Errors
/// Never errors.
pub fn mmio_write32(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    vm.mmio_write(mmio_u32(args, 0), mmio_u32(args, 1));
    Ok(None)
}

/// `Lamella.Hardware.Mmio.Read32(uint address) -> uint`: a VOLATILE 32-bit load from a
/// memory-mapped hardware register (the read counterpart of [`mmio_write32`]).
///
/// # Errors
/// Never errors.
pub fn mmio_read32(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(vm.mmio_read(mmio_u32(args, 0)) as i32)))
}

/// `Lamella.Hardware.Mmio.Write8(uint address, byte value)`: a VOLATILE 8-bit store to a
/// memory-mapped register -- the narrow-register seam a driver crosses where a 32-bit access is
/// impossible (Cortex-M0+ faults on an unaligned word; byte-addressed registers like SAMD pinmux).
///
/// # Errors
/// Never errors.
pub fn mmio_write8(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    vm.mmio_write8(mmio_u32(args, 0), mmio_u32(args, 1) as u8);
    Ok(None)
}

/// `Lamella.Hardware.Mmio.Read8(uint address) -> byte`: a VOLATILE 8-bit load (the read counterpart
/// of [`mmio_write8`]).
///
/// # Errors
/// Never errors.
pub fn mmio_read8(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from(vm.mmio_read8(mmio_u32(args, 0))))))
}

/// `Lamella.Hardware.Mmio.Write16(uint address, ushort value)`: a VOLATILE 16-bit store to a
/// memory-mapped register (the halfword counterpart of [`mmio_write32`]).
///
/// # Errors
/// Never errors.
pub fn mmio_write16(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    vm.mmio_write16(mmio_u32(args, 0), mmio_u32(args, 1) as u16);
    Ok(None)
}

/// `Lamella.Hardware.Mmio.Read16(uint address) -> ushort`: a VOLATILE 16-bit load (the read
/// counterpart of [`mmio_write16`]).
///
/// # Errors
/// Never errors.
pub fn mmio_read16(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(i32::from(vm.mmio_read16(mmio_u32(args, 0))))))
}

/// `Lamella.Hardware.BoardBuses.Length(int kind, int bus) -> int`: how many descriptor words bus
/// `bus` of `kind` has in the bus table of the board the image was built for -- -1 when the image
/// carries no table, 0 when the board has no such bus. `System.Device`'s factories find bus N
/// through it. See [`Module::board_bus_length`].
///
/// # Errors
/// [`Trap::TypeMismatch`] when an argument is not an `int`.
#[cfg(feature = "board-buses")]
pub fn board_buses_length(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (Some(&Value::Int32(kind)), Some(&Value::Int32(bus))) = (args.first(), args.get(1)) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    Ok(Some(Value::Int32(module.board_bus_length(kind, bus))))
}

/// `Lamella.Hardware.BoardBuses.Word(int kind, int bus, int index) -> uint`: word `index` of the
/// descriptor of bus `bus` of `kind` -- the binding its family's driver is constructed from -- and
/// 0 outside it. See [`Module::board_bus_word`].
///
/// # Errors
/// [`Trap::TypeMismatch`] when an argument is not an `int`.
#[cfg(feature = "board-buses")]
pub fn board_buses_word(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (Some(&Value::Int32(kind)), Some(&Value::Int32(bus)), Some(&Value::Int32(index))) =
        (args.first(), args.get(1), args.get(2))
    else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    Ok(Some(Value::Int32(module.board_bus_word(kind, bus, index) as i32)))
}

/// `Marshal.SizeOf(Type)`: the unmanaged size in bytes of a primitive type (`int` -> 4, `long` -> 8,
/// ...). 0 for a type whose unmanaged size is not modeled here.
///
/// # Errors
/// Never errors.
pub fn marshal_size_of(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = match args.first() {
        Some(&Value::NativeInt(handle)) => handle as u64,
        _ => return Ok(Some(Value::Int32(0))),
    };
    let size = module
        .type_id_by_handle(handle)
        .and_then(|type_id| module.type_full_name(type_id))
        .map_or(0, primitive_marshal_size);
    Ok(Some(Value::Int32(size)))
}

/// The unmanaged (marshaled) size of a primitive type by its full name, or 0 if not a modeled
/// primitive. `IntPtr`/`UIntPtr` are the ACTIVE tier's pointer width rather than a fixed 8 -- the
/// same source `System.IntPtr.Size` and the loader's value-type layout now read, because a runtime
/// that marshals a pointer at one width and lays it out at another is wrong at one of them. The
/// corpus avoids the .NET default-marshaling quirks (e.g. `bool` as a 4-byte `BOOL`).
fn primitive_marshal_size(full_name: &str) -> i32 {
    match full_name {
        "System.Boolean" | "System.Byte" | "System.SByte" => 1,
        "System.Char" | "System.Int16" | "System.UInt16" => 2,
        "System.Int32" | "System.UInt32" | "System.Single" => 4,
        "System.Int64" | "System.UInt64" | "System.Double" => 8,
        "System.IntPtr" | "System.UIntPtr" => crate::native_pointer_size() as i32,
        _ => 0,
    }
}

/// `System.IntPtr.Size` / `System.UIntPtr.Size`: the byte width of a native pointer on the tier
/// this interpreter is executing on.
///
/// **It reads [`crate::native_pointer_size`], which is the point.** The loader measures a struct
/// holding an `IntPtr` at that same width, so the two halves of one fact agree. A managed constant
/// 8 answered here beside a 4-byte pointer would make a program striding an array by `IntPtr.Size`
/// walk off by a factor of two -- silently, on the runtime's own heap.
///
/// # Errors
/// Never errors.
pub fn intptr_size(
    _vm: &mut Vm,
    _module: &Module,
    _args: &[Value],
) -> Result<Option<Value>, Trap> {
    Ok(Some(Value::Int32(crate::native_pointer_size() as i32)))
}

/// `System.IntPtr.FromRawValue(long)`: the raw value as a native int. `IntPtr` is field-less and the
/// VES carries its value as a [`Value::NativeInt`], so this just rewraps the integer. Backs
/// `IntPtr.Zero` and Marshal's pointer wrapping.
///
/// # Errors
/// Never errors.
pub fn intptr_from_raw_value(
    _vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(&Value::Int64(v)) => v,
        Some(&Value::Int32(v)) => i64::from(v),
        Some(&Value::NativeInt(v)) => v,
        _ => 0,
    };
    Ok(Some(Value::NativeInt(value)))
}

/// `System.IntPtr.ToRawValue(IntPtr)`: the native int's 64-bit value (a default / field-less `IntPtr`
/// reads as 0). Backs `IntPtr.ToInt32`/`ToInt64` and Marshal's pointer unwrapping.
///
/// # Errors
/// Never errors.
pub fn intptr_to_raw_value(
    _vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(&Value::NativeInt(v)) | Some(&Value::Int64(v)) => v,
        Some(&Value::Int32(v)) => i64::from(v),
        _ => 0,
    };
    Ok(Some(Value::Int64(value)))
}

/// `MethodBase.GetParameterCount()`: the number of parameters of the method handle `this` (the
/// loader recorded them from the method signature).
///
/// # Errors
/// Never errors.
#[cfg(feature = "reflection")]
pub fn method_parameter_count(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = reflect_handle(args.first());
    let count = i32::try_from(module.method_params(handle as u64).len()).unwrap_or(i32::MAX);
    Ok(Some(Value::Int32(count)))
}

/// `MethodBase.GetParameterType(int)`: the `index`-th parameter's type, as a `Type` handle; null if
/// out of range, or where the loader recorded no type for it. Backs `ParameterInfo.ParameterType`.
///
/// # Errors
/// Never errors.
#[cfg(feature = "reflection")]
pub fn method_parameter_type(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = reflect_handle(args.first());
    let index = match args.get(1) {
        Some(&Value::Int32(index)) if index >= 0 => index as usize,
        _ => return Ok(Some(Value::Null)),
    };
    Ok(Some(match module.method_params(handle as u64).get(index) {
        Some(parameter) if parameter.type_handle != 0 => type_reference(vm, module, parameter.type_handle),
        _ => Value::Null,
    }))
}

/// `MethodBase.GetParameterName(int)`: the `index`-th parameter's declared name, as a string (empty
/// if out of range or unnamed). Backs `ParameterInfo.Name`.
///
/// # Errors
/// Never errors.
#[cfg(feature = "reflection")]
pub fn method_parameter_name(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let handle = reflect_handle(args.first());
    let index = match args.get(1) {
        Some(&Value::Int32(index)) if index >= 0 => index as usize,
        _ => return alloc_str(vm, "").map(Some),
    };
    let params = module.method_params(handle as u64);
    let name = params.get(index).map_or("", |param| param.name.as_str());
    alloc_str(vm, name).map(Some)
}

/// The asm-folded handle a `Type` / `Assembly` reference argument carries (a native int), or 0 for
/// null. Reflection references are token-only handles, so reference identity is handle equality.
#[cfg(feature = "reflection")]
fn reflect_handle(arg: Option<&Value>) -> i64 {
    match arg {
        Some(&Value::NativeInt(handle)) => handle,
        _ => 0,
    }
}

/// One operand of a reflection `==`/`!=`, by representation: most reflection references are
/// token-only HANDLES (a native int), but a composed member (the managed `PropertyInfo` /
/// `EventInfo`) is a heap INSTANCE -- so `info != null` must see the reference, not a handle.
enum ReflectOperand {
    Handle(i64),
    Reference(ObjectRef),
    Null,
}

fn reflect_operand(arg: Option<&Value>) -> ReflectOperand {
    match arg {
        Some(&Value::NativeInt(handle)) => ReflectOperand::Handle(handle),
        Some(&Value::Object(reference)) => ReflectOperand::Reference(reference),
        _ => ReflectOperand::Null,
    }
}

/// Reflection reference equality across both representations: handles compare canonicalized
/// (a `TypeRef` and its defining `TypeDef` are the same type), instances compare by reference,
/// and a null equals only null. Mixed shapes are never equal.
fn reflect_operands_equal(module: &Module, left: Option<&Value>, right: Option<&Value>) -> bool {
    match (reflect_operand(left), reflect_operand(right)) {
        (ReflectOperand::Handle(left), ReflectOperand::Handle(right)) => {
            reflect_handles_equal(module, left, right)
        }
        (ReflectOperand::Reference(left), ReflectOperand::Reference(right)) => left == right,
        (ReflectOperand::Null, ReflectOperand::Null) => true,
        _ => false,
    }
}

/// The shared identity of reflection equality and monitors. Declared types use their defining
/// handle; arrays and pointers use their exact shape with canonical named elements. An unmodeled
/// constructed type has no proven identity. Member and assembly handles keep their own tokens.
fn canonical_reflect_handle(module: &Module, handle: i64) -> Option<CastElem> {
    let handle = handle as u64;
    // A rectangular array can be named by its constructor and a generic
    // method can supply a synthetic token for an array or pointer.
    if handle >> 63 == 0 && module.type_id_by_handle(handle).is_none() {
        let shape = type_shape(module, handle);
        if lamella_token::Token(handle as u32).table() == 0x1b
            || matches!(shape, Some(CastElem::Array(_) | CastElem::MdArray { .. } | CastElem::Pointer(_)))
        {
            return canonical_reflect_shape(module, shape?);
        }
    }
    Some(CastElem::Named(module.canonical_type_handle(handle).unwrap_or(handle)))
}

fn reflect_handles_equal(module: &Module, left: i64, right: i64) -> bool {
    left == right || canonical_reflect_handle(module, left)
        .zip(canonical_reflect_handle(module, right))
        .is_some_and(|(left, right)| left == right)
}

fn canonical_reflect_shape(module: &Module, shape: CastElem) -> Option<CastElem> {
    use alloc::boxed::Box;
    Some(match shape {
        CastElem::Prim(_) | CastElem::String | CastElem::Object | CastElem::Void => shape,
        CastElem::Named(handle) => {
            match module.cast_elem(handle) {
                Some(leaf @ (CastElem::Prim(_) | CastElem::String | CastElem::Object | CastElem::Void)) => leaf,
                // A closed generic type named only by an attribute has a reflection
                // token even when no instruction needs an executable instance of it.
                #[cfg(feature = "reflection")]
                Some(CastElem::Named(leaf))
                    if leaf == handle
                        && lamella_token::Token(handle as u32).table() == crate::module::ATTRIBUTE_TYPE =>
                {
                    CastElem::Named(module.canonical_type_handle(handle).unwrap_or(handle))
                }
                _ => {
                    module.type_id_by_handle(handle)?;
                    CastElem::Named(module.canonical_type_handle(handle).unwrap_or(handle))
                }
            }
        }
        CastElem::Array(element) => CastElem::Array(Box::new(canonical_reflect_shape(module, *element)?)),
        CastElem::Pointer(element) => CastElem::Pointer(Box::new(canonical_reflect_shape(module, *element)?)),
        CastElem::MdArray { element, rank } => CastElem::MdArray {
            element: Box::new(canonical_reflect_shape(module, *element)?), rank,
        },
        CastElem::Lenient | CastElem::GenericValueType | CastElem::VectorInterface(_) => return None,
    })
}

/// `System.Type.op_Equality` / `System.Reflection.{MemberInfo,FieldInfo,MethodInfo,Assembly}
/// .op_Equality` (.NET overloads `==`/`!=` on all of them): reference identity over the canonical
/// handle.
///
/// # Errors
/// Never errors.
pub fn reflect_handle_equals(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let equal = reflect_operands_equal(module, args.first(), args.get(1));
    Ok(Some(Value::Int32(i32::from(equal))))
}

/// `op_Inequality` for the reflection references (the complement of [`reflect_handle_equals`]).
///
/// # Errors
/// Never errors.
pub fn reflect_handle_not_equals(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let equal = reflect_operands_equal(module, args.first(), args.get(1));
    Ok(Some(Value::Int32(i32::from(!equal))))
}

/// `System.Reflection.FieldInfo.GetValue(object obj)`: the value of this field on `obj`, a box of a struct
/// among them, or the static's, or the constant's, ignoring `obj`, as an `object`: a reference as it is, and a
/// value-type field's value boxed as the field's declared type.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a field handle; [`Trap::NullReference`] for a
/// null target on an instance field.
#[cfg(feature = "reflection")]
pub fn field_get_value(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let handle = handle as u64;
    let value = if let Some(slot) = module.field_slot_by_handle(handle) {
        let Some(&Value::Object(target)) = args.get(1) else {
            return Err(Trap::NullReference);
        };
        vm.heap()
            .instance_field(target, slot)
            .or_else(|| boxed_field(vm, target, slot))
            .ok_or(Trap::InvalidArgument)?
    } else if let Some(slot) = module.static_field_slot_by_handle(handle) {
        initialize_static(vm, module, slot)?;
        vm.static_field(slot)
            .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?
    } else {
        constant_value(vm, module, handle)?
    };
    Ok(Some(box_as_declared(vm, module, module.member_type(handle).unwrap_or(0), value)))
}

/// Runs the static constructor of the type that owns the static storage slot `slot`, where it has not run
/// yet, as `ldsfld` and `stsfld` do before they reach the field. Where another thread runs it, this one does not
/// wait, as those do, and finds the field as it is.
#[cfg(feature = "reflection")]
fn initialize_static(vm: &mut Vm, module: &Module, slot: usize) -> Result<(), Trap> {
    let Some(type_id) = module.type_of_static_slot(slot) else {
        return Ok(());
    };
    match vm.take_pending_cctor(module, type_id).or_fault()? {
        PendingCctor::Run(constructor) => run_nested(vm, module, constructor, Vec::new()).map(|_| ()),
        _ => Ok(()),
    }
}

/// The field in the instance slot `slot` of the value that the box `target` holds. An enum's one field is
/// the value itself.
#[cfg(feature = "reflection")]
fn boxed_field(vm: &Vm, target: ObjectRef, slot: u32) -> Option<Value> {
    match vm.heap().boxed_value(target)? {
        Value::Struct(fields) => fields.get(slot as usize).cloned(),
        value => (slot == 0).then_some(value),
    }
}

/// `System.Reflection.FieldInfo.SetValue(object obj, object value)`: stores `value` into this field
/// on `obj`, a box of a struct among them, or into the static's slot, as the field's declared type takes it
/// ([`bind_declared`]). Returns void.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a field handle, or a constant's; [`Trap::NullReference`]
/// for a null target on an instance field; [`Trap::Refused`] with `ArgumentException` and .NET's message for
/// a value the field's type does not take.
#[cfg(feature = "reflection")]
pub fn field_set_value(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let handle = handle as u64;
    let given = args.get(2).cloned().unwrap_or(Value::Null);
    let declared = module.member_type(handle).unwrap_or(0);
    let Some(incoming) = bind_declared(vm, module, declared, given.clone()) else {
        return Err(Trap::Refused(RefusedWith::Argument, Cow::Owned(cannot_convert(vm, module, &given, declared))));
    };
    if let Some(slot) = module.field_slot_by_handle(handle) {
        let Some(&Value::Object(target)) = args.get(1) else {
            return Err(Trap::NullReference);
        };
        let stored = match vm.heap().boxed_value(target) {
            Some(Value::Struct(mut fields)) => {
                let Some(field) = fields.get_mut(slot as usize) else {
                    return Err(Trap::InvalidArgument);
                };
                *field = incoming;
                vm.heap_mut().set_boxed_value(target, Value::Struct(fields))
            }
            Some(_) if slot == 0 => vm.heap_mut().set_boxed_value(target, incoming),
            _ => vm.heap_mut().set_instance_field(target, slot, incoming),
        };
        if !stored {
            return Err(Trap::InvalidArgument);
        }
    } else if let Some(slot) = module.static_field_slot_by_handle(handle) {
        initialize_static(vm, module, slot)?;
        vm.set_static_field(slot, incoming);
    } else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    }
    Ok(None)
}

/// `System.Reflection.FieldInfo.get_IsLiteral`: whether the field is a `const`
/// (`FieldAttributes.Literal`), from the loader-recorded flags.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a field handle with recorded flags.
#[cfg(feature = "reflection")]
pub fn field_is_literal(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let (is_literal, _) = module
        .field_meta(handle as u64)
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    Ok(Some(Value::Int32(i32::from(is_literal))))
}

/// `System.Reflection.FieldInfo.get_IsStatic`: whether the field is static, from the
/// loader-recorded flags. (A `const` reports static too, as in .NET -- `literal` implies it.)
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a field handle with recorded flags.
#[cfg(feature = "reflection")]
pub fn field_is_static(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let (is_literal, is_static) = module
        .field_meta(handle as u64)
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    Ok(Some(Value::Int32(i32::from(is_static || is_literal))))
}

/// `System.Reflection.FieldInfo.GetRawConstantValue()`: the `const` field's Constant-row
/// value (II.22.9), boxed with its DECLARED kind -- a `bool` constant comes back as a
/// Boolean box (so `(bool)raw` casts), a `char` as a Char box, exactly .NET's contract.
/// The Boolean/Char box tokens resolve through the loaded corlib's own TypeDefs.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a field handle, or the field records no
/// constant (a non-`const` field -- .NET throws InvalidOperationException; the corpus only
/// asks consts).
#[cfg(feature = "reflection")]
pub fn field_get_raw_constant(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    constant_value(vm, module, handle as u64).map(Some)
}

/// The value of the constant `field`, as [`field_get_raw_constant`] answers it.
#[cfg(feature = "reflection")]
fn constant_value(vm: &mut Vm, module: &Module, field: u64) -> Result<Value, Trap> {
    use crate::module::FieldConstant;
    let constant = module
        .field_constant(field)
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?
        .clone();
    let named_box = |vm: &mut Vm, name: &str, value: Value| {
        module
            .type_handle_by_name(name)
            .map(|token| Value::Object(vm.heap_mut().alloc_boxed(token, value)))
    };
    let raw = match constant {
        FieldConstant::Bool(value) => {
            named_box(vm, "System.Boolean", Value::Int32(i32::from(value)))
                .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?
        }
        FieldConstant::Char(value) => {
            named_box(vm, "System.Char", Value::Int32(i32::from(value)))
                .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?
        }
        FieldConstant::Int { value, wide } => {
            let primitive = if wide {
                Value::Int64(value)
            } else {
                Value::Int32(value as i32)
            };
            match module.primitive_type_token(&primitive) {
                Some(token) => Value::Object(vm.heap_mut().alloc_boxed(token, primitive)),
                None => primitive,
            }
        }
        #[cfg(feature = "float")]
        FieldConstant::R4(value) => {
            let primitive = Value::Single(value);
            match module.primitive_type_token(&primitive) {
                Some(token) => Value::Object(vm.heap_mut().alloc_boxed(token, primitive)),
                None => primitive,
            }
        }
        #[cfg(feature = "float")]
        FieldConstant::R8(value) => {
            let primitive = Value::Float(value);
            match module.primitive_type_token(&primitive) {
                Some(token) => Value::Object(vm.heap_mut().alloc_boxed(token, primitive)),
                None => primitive,
            }
        }
        FieldConstant::Str(units) => Value::Object(string_ref(vm, &units)?),
        FieldConstant::Null => Value::Null,
    };
    Ok(raw)
}

/// `value`, an `object` that reflection hands to a field or a parameter, as a place of the type `declared`
/// holds it: a box is taken out at a value type and kept at `object` or an interface, a primitive widened as
/// .NET's default binder widens it, and null is a value type's zero. `None` where the type does not take the
/// value; with no type recorded (`0`), whatever the box holds.
#[cfg(feature = "reflection")]
fn bind_declared(vm: &mut Vm, module: &Module, declared: u64, value: Value) -> Option<Value> {
    if declared == 0 {
        return Some(match value {
            Value::Object(reference) => vm.heap().boxed_value(reference).unwrap_or(Value::Object(reference)),
            other => other,
        });
    }
    let zero = crate::interp::zero_of_type(module, module.type_id_by_handle(declared), declared);
    store_value(vm, module, declared, &zero, value).ok()
}

/// .NET's message for a `value` that the type `declared` does not take.
#[cfg(feature = "reflection")]
fn cannot_convert(vm: &Vm, module: &Module, value: &Value, declared: u64) -> String {
    let given = match value {
        Value::Object(reference) => vm
            .heap()
            .boxed_type_token(*reference)
            .and_then(|token| module.type_id_by_handle(token))
            .or_else(|| crate::interp::receiver_type_id(module, vm, *reference)),
        Value::NativeInt(handle) => crate::interp::reflection_class_of(module, *handle as u64),
        _ => None,
    };
    let given = given.and_then(|type_id| module.type_full_name(type_id)).unwrap_or("<unknown>");
    let array = match value {
        Value::Object(reference) => array_type_handle(vm, *reference).and_then(|handle| type_handle_text(module, handle as i64)),
        _ => None,
    };
    alloc::format!(
        "Object of type '{}' cannot be converted to type '{}'.",
        array.as_deref().unwrap_or(given),
        type_handle_text(module, declared as i64).as_deref().unwrap_or("<unknown>"),
    )
}

/// The arguments of a reflective call: each element of the `object[]` `argument` (null for none), as the
/// parameter at its position of the method or constructor `member` takes it ([`bind_declared`]). `Err` gives
/// the position of the first one its parameter does not take.
#[cfg(feature = "reflection")]
fn bound_arguments(vm: &mut Vm, module: &Module, member: u64, argument: Option<&Value>) -> Result<Vec<Value>, usize> {
    let Some(&Value::Object(array)) = argument else {
        return Ok(Vec::new());
    };
    let parameters = module.method_params(member);
    (0..vm.heap().array_len(array).unwrap_or(0))
        .map(|index| {
            let element = vm.heap().array_get(array, index).unwrap_or(Value::Null);
            let declared = parameters.get(index).map_or(0, |parameter| parameter.type_handle);
            bind_declared(vm, module, declared, element).ok_or(index)
        })
        .collect()
}

/// `System.Reflection.MethodBase.FirstMisfit(object[])` (corlib-internal): the position of the first
/// argument that its parameter does not take, or -1, which `Invoke` refuses before the call begins.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle.
#[cfg(feature = "reflection")]
pub fn method_first_misfit(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let misfit = bound_arguments(vm, module, handle as u64, args.get(1)).err();
    Ok(Some(Value::Int32(misfit.map_or(-1, |position| position as i32))))
}


/// `System.Reflection.MethodBase.Invoke(object obj, object[] parameters)`: invokes the method on
/// `obj` (null for a static method) with the boxed `parameters`, returning the result boxed to
/// `object` (null for a void method). Instance vs static is inferred from the method's arg count
/// (an instance method's count includes `this`). Each argument is bound to its parameter's declared type
/// ([`bind_declared`]), and the result boxed as the method's ([`box_as_declared`]).
///
/// A virtual method dispatches on `obj`'s runtime type, as a `callvirt` naming it would: the
/// `MethodInfo` of a base method runs a derived override, and that of an interface or abstract
/// method runs the implementation `obj`'s type provides.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle, or names a method with no body
/// that `obj`'s type does not implement; propagates any [`Trap`] from running the invoked method.
#[cfg(feature = "reflection")]
pub fn method_invoke(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let target = args.get(1).cloned().unwrap_or(Value::Null);
    let Some(method_id) = reflected_dispatch(vm, module, handle as u64, &target) else {
        return invoke_delegate(vm, module, handle as u64, &target, args.get(2));
    };
    let arg_count = module
        .method_arg_count(method_id)
        .map(|count| count as usize)
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    let params = bound_arguments(vm, module, handle as u64, args.get(2)).map_err(|_| Trap::InvalidArgument)?;
    let mut full_args = Vec::with_capacity(arg_count);
    if arg_count == params.len() + 1 {
        full_args.push(target);
    }
    full_args.extend(params);
    crate::interp::value_type_receiver(module, vm, method_id, &mut full_args);
    let result = run_nested(vm, module, method_id, full_args)?;
    let returned = module.member_type(handle as u64).unwrap_or(0);
    Ok(Some(result.map_or(Value::Null, |value| box_as_declared(vm, module, returned, value))))
}

/// `MethodInfo.Invoke` of a delegate type's own `Invoke`, whose handle is `handle`, on the delegate `target`: the
/// runtime supplies that method (ECMA-335 6th ed II.14.6), so it has no body. Each method the delegate holds is called
/// in turn with the arguments in the `object[]` `arguments`, and what the last returns is the answer (I.8.9.3).
#[cfg(feature = "reflection")]
fn invoke_delegate(
    vm: &mut Vm,
    module: &Module,
    handle: u64,
    target: &Value,
    arguments: Option<&Value>,
) -> Result<Option<Value>, Trap> {
    let held = match *target {
        Value::Object(delegate) if module.type_name_by_handle(handle) == Some("Invoke") => {
            vm.heap().delegate_invocations(delegate).map_err(|_| Trap::OutOfMemory)?
        }
        _ => None,
    };
    let held = held.filter(|held| !held.is_empty()).ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    let params = bound_arguments(vm, module, handle, arguments).map_err(|_| Trap::InvalidArgument)?;
    #[cfg(feature = "gc")]
    vm.suspend_collection();
    let mut outcome = Ok(None);
    for (receiver, method) in &held {
        let args = crate::interp::delegate_receiver_args(module, vm, *method, receiver, &params);
        outcome = run_nested(vm, module, *method, args);
        if outcome.is_err() {
            break;
        }
    }
    #[cfg(feature = "gc")]
    vm.resume_collection();
    let returned = module.member_type(handle).unwrap_or(0);
    Ok(Some(outcome?.map_or(Value::Null, |value| box_as_declared(vm, module, returned, value))))
}

/// The method `MethodInfo.Invoke` runs for the method whose handle is `handle` on `target`: for a
/// VIRTUAL method, the one a `callvirt` naming it dispatches to on `target`'s runtime type
/// (ECMA-335 III.4.2) -- an override, an interface implementation, an explicit implementation;
/// for a static or non-virtual method, or a null target, the method itself. `None` when there is
/// no body to run.
///
/// The handle IS the method's asm-folded `MethodDef` token, so it asks the same three questions
/// the `callvirt` arm asks of its operand, through the same resolver.
#[cfg(feature = "reflection")]
fn reflected_dispatch(
    vm: &Vm,
    module: &Module,
    handle: u64,
    target: &Value,
) -> Option<crate::module::MethodId> {
    let method = module.resolve_by_handle(handle);
    let is_virtual = module.method_attrs(handle).is_some_and(|attrs| attrs & 0x0040 != 0);
    if !is_virtual {
        return method;
    }
    let runtime_type = match *target {
        Value::Object(this) => crate::interp::receiver_type_id(module, vm, this),
        Value::NativeInt(value) => crate::interp::reflection_class_of(module, value as u64),
        _ => return method,
    };
    let asm = (handle >> 32) as u8;
    let token = lamella_token::Token(handle as u32);
    let explicit_override =
        runtime_type.and_then(|type_id| module.explicit_override(asm, type_id, token));
    let sig_key = module
        .call_target(asm, token)
        .map(|(key, _)| key)
        .or_else(|| module.abstract_method_sig(handle));
    crate::interp::resolve_callvirt(module, method, sig_key, runtime_type, explicit_override)
}

/// `System.Activator.CreateInstance(Type type)`: allocates an instance of `type` (fields
/// zero-initialized) and runs its public parameterless constructor, returning the new object -- the
/// reflection analogue of `newobj` of a default constructor. A value type needs no constructor, so
/// its answer is the box of its zero. Collection is suspended across the allocation + constructor
/// run so the fresh instance (held only in a Rust local) is not relocated.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the argument is not a type handle with a recorded layout;
/// [`Trap::Refused`] with `MissingMethodException` and .NET's message, before any constructor runs,
/// for an interface, an abstract class, and a class with no public parameterless constructor;
/// propagates a [`Trap`] from running the constructor.
#[cfg(feature = "reflection")]
pub fn activator_create_instance(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let handle = handle as u64;
    let type_id = module
        .type_id_by_handle(handle)
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    // The box of a nullable type without a value is a null reference.
    if module.nullable_underlying(type_id).is_some() {
        return Ok(Some(Value::Null));
    }
    if module.type_is_value_type(type_id) {
        let zero = crate::interp::zero_of_type(module, Some(type_id), handle);
        return Ok(Some(Value::Object(vm.heap_mut().alloc_boxed(handle, zero))));
    }
    let is_abstract = module.reflect_type(handle).is_some_and(|kind| kind.is_abstract);
    let Some(ctor) = module.type_ctor(handle).filter(|_| !is_abstract) else {
        return Err(activator_refusal(module, type_id, handle));
    };
    let defaults = module
        .type_field_defaults(type_id)
        .unwrap_or_default();
    #[cfg(feature = "gc")]
    vm.suspend_collection();
    let instance = vm.heap_mut().alloc_instance(type_id, defaults);
    let outcome = run_nested(vm, module, ctor, alloc::vec![Value::Object(instance)]);
    #[cfg(feature = "gc")]
    vm.resume_collection();
    outcome.map(|_| Some(Value::Object(instance)))
}

/// Why `Activator.CreateInstance` cannot construct the class `type_id`, as .NET says it: an
/// interface, an abstract class, `System.String` (a string cannot be made without its characters),
/// a class whose parameterless constructor is not public, or one with none at all.
///
#[cfg(feature = "reflection")]
fn activator_refusal(module: &Module, type_id: TypeId, handle: u64) -> Trap {
    let name = module.type_full_name(type_id).unwrap_or("<unknown>");
    let kind = module.reflect_type(handle);
    let reason = if kind.as_ref().is_some_and(|kind| kind.is_interface) {
        "Cannot create an instance of an interface."
    } else if kind.as_ref().is_some_and(|kind| kind.is_abstract) {
        "Cannot create an abstract class."
    } else if name == "System.String" {
        "Uninitialized Strings cannot be created."
    } else if module.type_ctors_list(handle).iter().any(|&(_, arity)| arity == 0) {
        return Trap::Refused(
            RefusedWith::MissingMethod,
            Cow::Owned(alloc::format!("No parameterless constructor defined for type '{name}'.")),
        );
    } else {
        "No parameterless constructor defined."
    };
    Trap::Refused(
        RefusedWith::MissingMethod,
        Cow::Owned(alloc::format!(
            "Cannot dynamically create an instance of type '{name}'. Reason: {reason}"
        )),
    )
}

/// `System.Type.GetConstructor(Type[])`: the public instance constructor whose parameters are of exactly
/// the types in the `Type[]` ([`parameters_are`]), as a `ConstructorInfo` handle, or null.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
#[cfg(feature = "reflection")]
pub fn type_get_constructor(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let types = type_array(vm, args.get(1));
    let ctor = module
        .type_ctors_list(handle as u64)
        .into_iter()
        .map(|(ctor, _)| ctor)
        .find(|&ctor| is_public_method(module, ctor) && parameters_are(module, ctor, &types));
    Ok(Some(ctor.map_or(Value::Null, |ctor| Value::NativeInt(ctor as i64))))
}

/// The type handles a `Type[]` argument holds, none for a null array, `0` for a null element.
#[cfg(feature = "reflection")]
fn type_array(vm: &Vm, argument: Option<&Value>) -> Vec<u64> {
    let Some(&Value::Object(array)) = argument else {
        return Vec::new();
    };
    let length = vm.heap().array_len(array).unwrap_or(0);
    (0..length)
        .map(|index| match vm.heap().array_get(array, index) {
            Some(Value::NativeInt(handle)) => handle as u64,
            _ => 0,
        })
        .collect()
}

/// Whether the parameters of the method or constructor `member` are of exactly the types `types`.
#[cfg(feature = "reflection")]
fn parameters_are(module: &Module, member: u64, types: &[u64]) -> bool {
    let parameters = module.method_params(member);
    parameters.len() == types.len()
        && parameters.iter().zip(types).all(|(parameter, &wanted)| match parameter.type_handle {
            0 => module.type_id_by_handle(wanted).is_none() && !matches!(type_shape(module, wanted), Some(CastElem::Array(_))),
            handle => reflect_handles_equal(module, handle as i64, wanted as i64),
        })
}

/// `System.Reflection.MethodBase.ParametersAre(Type[])` (corlib-internal): [`parameters_are`] of the
/// receiver, behind `Type.GetMethod(string, Type[])`.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle.
#[cfg(feature = "reflection")]
pub fn method_parameters_are(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let types = type_array(vm, args.get(1));
    Ok(Some(Value::Int32(i32::from(parameters_are(module, handle as u64, &types)))))
}

/// Whether the method or constructor `member` is public.
#[cfg(feature = "reflection")]
fn is_public_method(module: &Module, member: u64) -> bool {
    module.method_attrs(member).is_some_and(|attributes| attributes & METHOD_ACCESS == METHOD_PUBLIC)
}

/// `System.Reflection.ConstructorInfo.Invoke(object[])`: allocates a new instance of the
/// constructor's declaring type and runs the constructor with the (unboxed) parameters, returning
/// the new object. Like `Activator.CreateInstance` but for a specific constructor with arguments.
/// A value type's answer is the box of the value that its constructor, given a managed pointer into
/// the box, has built there (ECMA-335 6th ed III.4.21, newobj, calls a value type's so).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a constructor handle with a recorded layout;
/// propagates a [`Trap`] from running the constructor.
#[cfg(feature = "reflection")]
pub fn constructor_invoke(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let method_id = module
        .resolve_by_handle(handle as u64)
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    let type_id = module
        .method_type(method_id)
        .ok_or(Trap::TypeMismatch(Opcode::Callvirt))?;
    let params = bound_arguments(vm, module, handle as u64, args.get(1)).map_err(|_| Trap::InvalidArgument)?;
    #[cfg(feature = "bcl")]
    if let Some(made) = crate::interp::string_constructed(vm, module, method_id, &params) {
        return made.map(|made| Some(Value::Object(made)));
    }
    #[cfg(feature = "gc")]
    vm.suspend_collection();
    let instance = match module.type_handle_of(type_id).filter(|_| module.type_is_value_type(type_id)) {
        Some(handle) => {
            let zero = crate::interp::zero_of_type(module, Some(type_id), handle);
            vm.heap_mut().alloc_boxed(handle, zero)
        }
        None => {
            let defaults = module.type_field_defaults(type_id).unwrap_or_default();
            vm.heap_mut().alloc_instance(type_id, defaults)
        }
    };
    let mut ctor_args = Vec::with_capacity(params.len() + 1);
    ctor_args.push(Value::Object(instance));
    ctor_args.extend(params);
    crate::interp::value_type_receiver(module, vm, method_id, &mut ctor_args);
    let outcome = run_nested(vm, module, method_id, ctor_args);
    #[cfg(feature = "gc")]
    vm.resume_collection();
    outcome.map(|_| Some(Value::Object(instance)))
}

/// Makes the next value of an attribute's record. A type is the same reference as `typeof` gives. A box or an array has
/// the type that the loader recorded. A build without floating point has null for a floating-point number.
///
/// # Errors
///
/// Propagates the string-storage refusal for a string: an attribute's string comes
/// from metadata the program wrote, so on the well-formed UTF-8 tier it can name a code unit
/// that tier cannot hold, exactly as a literal can.
fn attribute_value(vm: &mut Vm, module: &Module, words: &mut Words<'_>) -> Result<Value, Trap> {
    use crate::module::attribute_value::{ARRAY, BOXED, DOUBLE, INT, LONG, SINGLE, TEXT, TYPE};
    // Only a broken image has a record that ends in a value.
    const BROKEN: Trap = Trap::TypeMismatch(Opcode::Newobj);
    let head = words.word().ok_or(BROKEN)?;
    let (kind, count) = (head & 0xFF, (head >> 8) as usize);
    Ok(match kind {
        INT => Value::Int32(words.word().ok_or(BROKEN)? as i32),
        LONG => Value::Int64(words.long().ok_or(BROKEN)? as i64),
        SINGLE => {
            let _bits = words.word().ok_or(BROKEN)?;
            #[cfg(feature = "float")]
            let value = Value::Single(f32::from_bits(_bits));
            #[cfg(not(feature = "float"))]
            let value = Value::Null;
            value
        }
        DOUBLE => {
            let _bits = words.long().ok_or(BROKEN)?;
            #[cfg(feature = "float")]
            let value = Value::Float(f64::from_bits(_bits));
            #[cfg(not(feature = "float"))]
            let value = Value::Null;
            value
        }
        TEXT => {
            let mut units = Vec::with_capacity(count + 1);
            while units.len() < count {
                let pair = words.word().ok_or(BROKEN)?;
                units.push(pair as u16);
                units.push((pair >> 16) as u16);
            }
            units.truncate(count);
            Value::Object(string_ref(vm, &units)?)
        }
        TYPE => type_reference(vm, module, words.long().ok_or(BROKEN)?),
        BOXED | ARRAY => {
            let shape = words.long().ok_or(BROKEN)?;
            let element = CastElem::from_frozen_record(shape as u32, (shape >> 32) as u32).ok_or(BROKEN)?;
            let element_type = element_handle(module, &element).unwrap_or(0);
            if kind == BOXED {
                let value = attribute_value(vm, module, words)?;
                return Ok(box_as_declared(vm, module, element_type, value));
            }
            let packed = match element {
                CastElem::Prim(prim) => Some(prim),
                CastElem::Named(handle) => module.enum_underlying_prim_by_handle(handle),
                _ => None,
            }
            .and_then(CastPrim::prim_kind)
            .filter(|kind| kind.packable());
            let mut values = Vec::with_capacity(count);
            for _ in 0..count {
                values.push(attribute_value(vm, module, words)?);
            }
            Value::Object(match packed {
                Some(kind) => {
                    let array = vm.heap_mut().alloc_packed_array(kind, count, element_type);
                    for (index, value) in values.into_iter().enumerate() {
                        // The element type decides how wide a number is, not the record.
                        let value = match value {
                            Value::Int32(value) if kind == crate::object::PrimKind::I8 => Value::Int64(value.into()),
                            Value::Int64(value) if kind != crate::object::PrimKind::I8 => Value::Int32(value as i32),
                            value => value,
                        };
                        vm.heap_mut().array_set(array, index, value);
                    }
                    array
                }
                None => vm.heap_mut().alloc_typed_array(values, element_type),
            })
        }
        _ => Value::Null,
    })
}

/// Instantiates one custom attribute: allocates the attribute type's instance, runs its
/// constructor with the decoded positional arguments (a nested interpreter run, so a non-trivial
/// ctor body executes exactly as it would normally), then assigns each decoded named field. The
/// resulting object reference is what `GetCustomAttributes` returns to the array. Collection is
/// assumed suspended by the caller for the lifetime of the returned reference.
fn instantiate_attribute(
    vm: &mut Vm,
    module: &Module,
    attribute: AttributeRecord<'_>,
) -> Result<ObjectRef, Trap> {
    let defaults = module
        .type_field_defaults(attribute.type_id)
        .ok_or(Trap::NoSuchMethod(attribute.ctor))?;
    let instance = vm.heap_mut().alloc_instance(attribute.type_id, defaults);
    let mut arguments = attribute.arguments;
    let positional = arguments.word().unwrap_or(0);
    let mut ctor_args = Vec::with_capacity(positional as usize + 1);
    ctor_args.push(Value::Object(instance));
    for _ in 0..positional {
        ctor_args.push(attribute_value(vm, module, &mut arguments)?);
    }
    run_nested(vm, module, attribute.ctor, ctor_args)?;
    while let Some(member) = arguments.word() {
        let value = attribute_value(vm, module, &mut arguments)?;
        match member & 1 {
            0 => {
                vm.heap_mut().set_instance_field(instance, member >> 1, value);
            }
            _ => {
                run_nested(vm, module, member >> 1, alloc::vec![Value::Object(instance), value])?;
            }
        }
    }
    Ok(instance)
}

/// Runs `method` to completion on a session of its own, for an intrinsic that calls a method, and
/// answers what it returned. The static constructor of the method's type runs first where it has not run yet,
/// as before any other first call. An exception that the method raises and does not catch reaches the
/// intrinsic's caller as itself: it is held on the `Vm` and returned as [`Trap::RaisedInNestedRun`], which the
/// handler search answers with that exception.
fn run_nested(
    vm: &mut Vm,
    module: &Module,
    method: crate::module::MethodId,
    args: Vec<Value>,
) -> Result<Option<Value>, Trap> {
    match Session::of_call(module, vm, method, args).and_then(|mut session| session.run(module, vm)) {
        #[cfg(feature = "exceptions")]
        Err(Trap::UnhandledException(_)) if vm.hold_raised_in_nested_run() => Err(Trap::RaisedInNestedRun),
        outcome => outcome,
    }
}

/// `Type.GetPropertyCustomAttributes(string, bool)`: the custom attributes of the type's named
/// property. The MANAGED `PropertyInfo` (built from the property's accessors, so it carries no
/// Property token of its own) routes its `GetCustomAttributes` here; this resolves the loader-recorded
/// `Property` token and reuses [`get_custom_attributes`]. An empty array if the property does not
/// exist or has no attributes.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle; propagates an attribute ctor trap.
pub fn type_property_custom_attributes(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(type_handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    match string_value(vm, args.get(1))
        .and_then(|name| module.type_property_handle(type_handle as u64, &name))
    {
        Some(property_token) => {
            get_custom_attributes(vm, module, &[Value::NativeInt(property_token as i64)])
        }
        None => Ok(Some(Value::Object(vm.heap_mut().alloc_array(Vec::new())))),
    }
}

/// `Type.GetEventCustomAttributes(string, bool)`: instantiates the named event's attributes.
/// The managed `EventInfo` supplies the declaring type and event name. As with .NET's
/// `EventInfo.GetCustomAttributes`, the inheritance flag does not traverse overridden events.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle; propagates attribute ctor traps.
#[cfg(feature = "reflection")]
pub fn type_event_custom_attributes(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(type_handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    match string_value(vm, args.get(1))
        .and_then(|name| module.type_event_handle(type_handle as u64, &name))
    {
        Some(event) => get_custom_attributes(vm, module, &[Value::NativeInt(event as i64)]),
        None => Ok(Some(Value::Object(vm.heap_mut().alloc_array(Vec::new())))),
    }
}

/// `MethodBase.GetParameterCustomAttributes(int, bool)` (corlib-internal bridge): the custom
/// attributes recorded on this method's `Param` row for `position` -- `-1` is the return
/// value's sequence-0 row (`[return:]`, `MethodInfo.ReturnParameter`), `N >= 0` the
/// (N+1)-sequence parameter row. The MANAGED `ParameterInfo` (which carries no `Param` token
/// of its own) routes its `GetCustomAttributes` here; the loader recorded each row's
/// attributes under [`param_attr_key`]. The `inherit` flag is accepted and ignored
/// (parameters do not inherit attributes).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle or the position is not an
/// `Int32`; propagates an attribute ctor trap.
#[cfg(feature = "reflection")]
pub fn method_parameter_custom_attributes(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(method_handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let Some(&Value::Int32(position)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let sequence = position.saturating_add(1).max(0) as u16;
    let key = param_attr_key(method_handle as u64, sequence);
    get_custom_attributes(vm, module, &[Value::NativeInt(key as i64)])
}

/// `System.Reflection.MemberInfo.GetCustomAttributes(bool)` (the base method `Type`,
/// `FieldInfo`, `MethodInfo`, and `PropertyInfo` all inherit, which is what csc emits the call
/// against): an `object[]` of the attribute INSTANCES applied to the receiver. The receiver
/// `this` is the asm-folded handle of the target (a `Type`'s `TypeDef` token, or the `Field` /
/// `MethodDef` / `Property` token a `Type.GetField`/`GetMethod`/`GetProperty` returned); the
/// loader decoded each applied attribute's constructor + argument values under that handle. Each
/// attribute is instantiated (its ctor run, its named fields set); the `inherit` flag is accepted
/// and ignored (the attribute surface here is the directly-applied set -- the corpus does not
/// rely on inherited attributes). An array of length 0 when the target has no recorded attributes.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a handle; propagates a [`Trap`] from running an
/// attribute's constructor.
pub fn get_custom_attributes(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Callvirt));
    };
    let attributes = selected_attributes(module, handle as u64, None, inherit_argument(args.get(1)));
    attribute_instances(vm, module, &attributes, object_array_element(module))
}

/// The `inherit` argument of an attribute read: `true` only for a passed nonzero `bool` (a reader
/// called with the receiver alone does not inherit).
fn inherit_argument(argument: Option<&Value>) -> bool {
    matches!(argument, Some(&Value::Int32(value)) if value != 0)
}

/// The element type of an `object[]` result: `System.Object`'s handle, so the array is an `object[]`
/// and not an `Attribute[]` or an `int[]` to a type test, as on .NET (ECMA-335 6th
/// ed IV.5.5's MemberInfo has no attribute readers); `0` (an untyped array) only in a module that
/// records no `System.Object`.
fn object_array_element(module: &Module) -> u64 {
    module.type_handle_by_name("System.Object").unwrap_or(0)
}

/// `MemberInfo.GetCustomAttributesCore(Type, bool)` (corlib-internal, behind
/// `GetCustomAttributes(Type, bool)` and `Attribute.GetCustomAttributes`): the attributes applied to
/// the receiver whose type the filter type is assignable from -- the filter itself, a class derived
/// from it, or a type implementing it -- constructed in application order. Only those are
/// constructed. The array's element type is the filter type, as on .NET (`typeof(T)
/// .GetCustomAttributes(typeof(MarkAttribute), false)` is a `MarkAttribute[]`), except that a
/// value-type filter gives an `object[]`; ECMA-335 6th ed IV.5.5's MemberInfo has no such reader.
/// The receiver is any handle the unfiltered reader takes.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver or the filter is not a handle; propagates a [`Trap`] from
/// running an attribute's constructor.
#[cfg(feature = "reflection")]
pub fn get_custom_attributes_of_type(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (Some(&Value::NativeInt(handle)), Some(&Value::NativeInt(filter))) = (args.first(), args.get(1)) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let filter_type = module.type_id_by_handle(filter as u64);
    let inherit = inherit_argument(args.get(2));
    let attributes = match filter_type {
        Some(filter_type) => selected_attributes(module, handle as u64, Some(filter_type), inherit),
        None => Vec::new(),
    };
    let element_type = match filter_type {
        Some(filter_type) if !module.type_is_value_type(filter_type) => filter as u64,
        _ => object_array_element(module),
    };
    attribute_instances(vm, module, &attributes, element_type)
}

/// `MemberInfo.IsDefinedCore(Type, bool)` (corlib-internal, behind `IsDefined` and
/// `Attribute.IsDefined`): whether the receiver carries an attribute the filtered reader would
/// select. Nothing is constructed: the answer is read from the recorded attributes, so a
/// constructor that throws or has side effects does not run, as on .NET (ECMA-335
/// 6th ed IV.5.5's MemberInfo has no IsDefined).
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver or the filter is not a handle.
#[cfg(feature = "reflection")]
pub fn is_custom_attribute_defined(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (Some(&Value::NativeInt(handle)), Some(&Value::NativeInt(filter))) = (args.first(), args.get(1)) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let inherit = inherit_argument(args.get(2));
    let defined = module.type_id_by_handle(filter as u64).is_some_and(|filter_type| {
        !selected_attributes(module, handle as u64, Some(filter_type), inherit).is_empty()
    });
    Ok(Some(Value::Int32(i32::from(defined))))
}

/// The recorded attributes a read of `handle` selects: those applied to the target itself, in
/// application order, then -- with `inherit` -- those of each target it inherits from, nearest
/// first ([`attribute_ancestors`]), as .NET selects them: an attribute an ancestor
/// carries is left out when its class's `[AttributeUsage]` says `Inherited = false`, or when its class
/// allows one attribute to a target and an attribute of exactly that class was already selected from
/// a nearer target (the two named parameters: ECMA-334 2nd ed 24.1.1; walking an inherited one up
/// the chain: ECMA-335 6th ed IV.5.3, System.AttributeUsageAttribute.Inherited). With a `filter`,
/// only those whose type the filter type is assignable from
/// (`Type.IsAssignableFrom`: the filter itself, a class derived from it, or a type implementing it).
fn selected_attributes(module: &Module, handle: u64, filter: Option<TypeId>, inherit: bool) -> Vec<AttributeRecord<'_>> {
    let mut selected: Vec<_> = module.custom_attributes_of(handle).collect();
    if inherit {
        for ancestor in attribute_ancestors(module, handle) {
            for attribute in module.custom_attributes_of(ancestor) {
                let (inherited, allow_multiple) = module.attribute_usage(attribute.type_id);
                if !inherited
                    || (!allow_multiple && selected.iter().any(|chosen| chosen.type_id == attribute.type_id))
                {
                    continue;
                }
                selected.push(attribute);
            }
        }
    }
    selected.retain(|attribute| {
        filter.is_none_or(|filter| {
            module.is_subtype(attribute.type_id, filter) || module.implements_interface(attribute.type_id, filter)
        })
    });
    selected
}

/// The handles an inheriting attribute read of `handle` also reads, nearest first, as .NET
/// walks them: for a type, each base type up to but not including `System.Object`; for a
/// virtual method, each method it overrides ([`method_ancestors`]; ECMA-335 6th ed II.10.3.1); for a
/// property or an event, the member of the same name declared where each method its accessor
/// overrides is declared; for a parameter, the parameter at the same position of each method its
/// method overrides. Nothing for a field. The managed `PropertyInfo`, `EventInfo` and
/// `ParameterInfo` readers pass no `inherit` here, since on .NET those readers do not walk; the
/// `System.Attribute` statics do.
fn attribute_ancestors(module: &Module, handle: u64) -> Vec<u64> {
    let mut ancestors = Vec::new();
    if handle >> 63 != 0 {
        let method = handle & 0x0000_00FF_FFFF_FFFF;
        let sequence = ((handle >> 40) & 0xFFFF) as u16;
        return attribute_ancestors(module, method)
            .into_iter()
            .map(|parent| crate::module::param_attr_key(parent, sequence))
            .collect();
    }
    let table = crate::module::member_table(lamella_token::Token(handle as u32));
    match table {
        0x06 => {
            ancestors.extend(method_ancestors(module, handle).into_iter().map(|(parent, _)| parent));
        }
        0x17 | 0x14 => {
            let property = table == 0x17;
            let Some((owner, name)) = module.member_row_owner(handle) else {
                return ancestors;
            };
            let prefixes: [&str; 2] = if property { ["get_", "set_"] } else { ["add_", "remove_"] };
            let Some(accessor) = prefixes
                .iter()
                .find_map(|prefix| module.type_method_handle(owner, &alloc::format!("{prefix}{name}")))
            else {
                return ancestors;
            };
            for (_, declaring) in method_ancestors(module, accessor) {
                let row = module.type_handle_of(declaring).and_then(|declaring| {
                    if property {
                        module.type_property_handle(declaring, name)
                    } else {
                        module.type_event_handle(declaring, name)
                    }
                });
                if let Some(row) = row {
                    ancestors.push(row);
                }
            }
        }
        _ => {
            let mut walk = module.type_id_by_handle(handle).and_then(|type_id| module.type_base(type_id));
            while let Some(base) = walk {
                if module.type_full_name(base) == Some("System.Object") {
                    break;
                }
                if let Some(base_handle) = module.type_handle_of(base) {
                    ancestors.push(base_handle);
                }
                walk = module.type_base(base);
            }
        }
    }
    ancestors
}

/// `MethodAttributes.NewSlot` (ECMA-335 6th ed II.23.1.10): the method starts a vtable slot of its
/// own, so it overrides nothing.
const METHOD_NEW_SLOT: u32 = 0x0100;

/// `MethodAttributes.Abstract` (ECMA-335 6th ed II.23.1.10).
const METHOD_ABSTRACT: u32 = 0x0400;

/// The definitions the method whose asm-folded `MethodDef` token is `handle` overrides, nearest
/// first, each with the type that declares it: the walk .NET's inheriting read makes, base type by
/// base type.
/// A definition not marked `newslot` overrides the inherited
/// virtual method of the same name and signature, and one marked `newslot` starts a new one
/// (ECMA-335 6th ed II.10.3.1). An override takes the slot of the method it overrides, so a base's
/// vtable entry at that slot, when that base declares it, is the next definition. An ABSTRACT
/// method has no body and so no vtable entry here (abstract calls dispatch by signature), so an
/// abstract method a base declares is the next definition in its place when its dispatch signature
/// is one the method's own type dispatches to the method -- the name-and-parameter-types key an
/// abstract call is dispatched by, so overloads that differ in a parameter's array or element type
/// stay apart. A `newslot` definition starts its slot, so the walk ends with it; a method with no
/// slot is not virtual and overrides nothing.
fn method_ancestors(module: &Module, handle: u64) -> Vec<(u64, TypeId)> {
    let mut ancestors = Vec::new();
    let Some(method) = module.resolve((handle >> 32) as u8, lamella_token::Token(handle as u32)) else {
        return ancestors;
    };
    let Some(slot) = module.method_slot(method) else {
        return ancestors;
    };
    if starts_its_slot(module, handle) {
        return ancestors;
    }
    let Some(owner) = module.method_type(method) else {
        return ancestors;
    };
    let mut walk = module.type_base(owner);
    while let Some(base) = walk {
        let declared = abstract_declaration(module, base, owner, method)
            .or_else(|| {
                module
                    .vtable_entry(base, slot)
                    .filter(|&parent| module.method_type(parent) == Some(base))
                    .and_then(|parent| method_handle_of(module, parent))
            });
        if let Some(parent) = declared {
            ancestors.push((parent, base));
            if starts_its_slot(module, parent) {
                break;
            }
        }
        walk = module.type_base(base);
    }
    ancestors
}

/// Whether the method whose asm-folded `MethodDef` token is `handle` was declared `newslot`.
fn starts_its_slot(module: &Module, handle: u64) -> bool {
    module.method_attrs(handle).is_some_and(|attributes| attributes & METHOD_NEW_SLOT != 0)
}

/// The asm-folded `MethodDef` token of the abstract method `declaring` declares that `method`, of
/// type `owner`, overrides: the one whose recorded dispatch signature `owner` dispatches to `method`
/// ([`Module::sig_dispatch`]), so the match is by name and signature, as an override's is (ECMA-335
/// 6th ed II.10.3.1); `None` if `declaring` declares no such abstract method.
fn abstract_declaration(
    module: &Module,
    declaring: TypeId,
    owner: TypeId,
    method: crate::module::MethodId,
) -> Option<u64> {
    let declaring = module.type_handle_of(declaring)?;
    module.type_methods(declaring).into_iter().map(|entry| entry.handle).find(|&candidate| {
        module.method_attrs(candidate).is_some_and(|attributes| attributes & METHOD_ABSTRACT != 0)
            && module
                .abstract_method_sig(candidate)
                .is_some_and(|signature| module.sig_dispatch(owner, signature) == Some(method))
    })
}

/// The asm-folded `MethodDef` token `method` was recorded under for reflection: the entry of its
/// declaring type's method list that resolves to it.
fn method_handle_of(module: &Module, method: crate::module::MethodId) -> Option<u64> {
    let declaring = module.type_handle_of(module.method_type(method)?)?;
    module.type_methods(declaring).into_iter().map(|entry| entry.handle).find(|&handle| {
        module.resolve((handle >> 32) as u8, lamella_token::Token(handle as u32)) == Some(method)
    })
}

/// Constructs each of `attributes` in order and returns them in a new array whose element type is
/// `element_type` (`0`: `object`).
fn attribute_instances(
    vm: &mut Vm,
    module: &Module,
    attributes: &[AttributeRecord<'_>],
    element_type: u64,
) -> Result<Option<Value>, Trap> {
    #[cfg(feature = "gc")]
    vm.suspend_collection();
    let mut elements: Vec<Value> = Vec::with_capacity(attributes.len());
    let mut outcome = Ok(());
    for &attribute in attributes {
        match instantiate_attribute(vm, module, attribute) {
            Ok(instance) => elements.push(Value::Object(instance)),
            Err(trap) => {
                outcome = Err(trap);
                break;
            }
        }
    }
    let result = outcome.map(|()| {
        let array = vm.heap_mut().alloc_typed_array(elements, element_type);
        Some(Value::Object(array))
    });
    #[cfg(feature = "gc")]
    vm.resume_collection();
    result
}

/// `Type.GetPropertyRow(string)` (corlib-internal): the asm-folded `Property` token of the type's
/// named property -- the handle the managed `PropertyInfo` reads its attributes through, as a
/// handle-backed member does -- or null if the type records no such property.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
#[cfg(feature = "reflection")]
pub fn type_get_property_row(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(type_handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    Ok(Some(
        string_value(vm, args.get(1))
            .and_then(|name| module.type_property_handle(type_handle as u64, &name))
            .map_or(Value::Null, |row| Value::NativeInt(row as i64)),
    ))
}

/// `Type.GetEventRow(string)` (corlib-internal): the asm-folded `Event` token of the type's named
/// event, which the managed `EventInfo` reads its attributes through, or null if there is none.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
#[cfg(feature = "reflection")]
pub fn type_get_event_row(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::NativeInt(type_handle)) = args.first() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    Ok(Some(
        string_value(vm, args.get(1))
            .and_then(|name| module.type_event_handle(type_handle as u64, &name))
            .map_or(Value::Null, |row| Value::NativeInt(row as i64)),
    ))
}

/// `MethodBase.GetParameterRow(int)` (corlib-internal): the key the loader recorded the attributes
/// of this method's parameter `position` under ([`param_attr_key`]; `-1` is the return value), which
/// the managed `ParameterInfo` reads its attributes through.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a method handle or the position is not an `Int32`.
#[cfg(feature = "reflection")]
pub fn method_get_parameter_row(_vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let (Some(&Value::NativeInt(method_handle)), Some(&Value::Int32(position))) = (args.first(), args.get(1)) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let sequence = position.saturating_add(1).max(0) as u16;
    Ok(Some(Value::NativeInt(param_attr_key(method_handle as u64, sequence) as i64)))
}

/// `System.Type.GetField(string)` and `GetField(string, BindingFlags)` for a program loaded without a
/// class library, whose own `GetField` is managed: the field of that name that the flags ask for, a
/// public one where the call has none, modeled (like `Type`) as the field's asm-folded `Field` token in
/// a native int, or `null` if the type has none.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
pub fn type_get_field(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    #[cfg(feature = "reflection")]
    let flags = binding_flags(args.get(2));
    member_lookup(vm, args, |module, handle, name| {
        #[cfg(feature = "reflection")]
        return selected_fields(module, handle, flags, Some(name)).first().copied();
        #[cfg(not(feature = "reflection"))]
        module.type_field_handle(handle, name)
    })(module)
}

/// `System.Type.GetMethod(string)` and `GetMethod(string, BindingFlags)` for a program loaded without a
/// class library, whose own `GetMethod` is managed: the method of that name that the flags ask for, a
/// public one where the call has none, the nearest of several, modeled as the method's asm-folded
/// `MethodDef` token in a native int, or `null` if the type has none.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
pub fn type_get_method(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    #[cfg(feature = "reflection")]
    let flags = binding_flags(args.get(2));
    member_lookup(vm, args, |module, handle, name| {
        #[cfg(feature = "reflection")]
        return selected_methods(module, handle, flags, &|found| name_matches(Some(name), flags, found)).first().copied();
        #[cfg(not(feature = "reflection"))]
        module.type_method_handle(handle, name)
    })(module)
}

/// `System.Type.GetProperty(string)`: the `PropertyInfo` for the named property, modeled as the
/// property's asm-folded `Property` token in a native int. `null` if the type has no such
/// property.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the receiver is not a type handle.
pub fn type_get_property(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    member_lookup(vm, args, |module, handle, name| {
        module.type_property_handle(handle, name)
    })(module)
}

/// The shared body of `Type.GetField`/`GetMethod`/`GetProperty`: read the type handle (the
/// receiver) and the member-name string argument, then resolve the member through `resolve` to
/// its asm-folded token, returned as a native-int handle (or null if absent). Returns a closure
/// taking the module so each public entry point reads as a one-liner; `vm` and `args` are
/// captured for the string lookup.
fn member_lookup<'a>(
    vm: &'a mut Vm,
    args: &'a [Value],
    resolve: impl Fn(&Module, u64, &str) -> Option<u64> + 'a,
) -> impl FnOnce(&Module) -> Result<Option<Value>, Trap> + 'a {
    move |module| {
        let Some(&Value::NativeInt(handle)) = args.first() else {
            return Err(Trap::TypeMismatch(Opcode::Callvirt));
        };
        let Some(name) = string_value(vm, args.get(1)) else {
            return Ok(Some(Value::Null));
        };
        Ok(Some(match resolve(module, handle as u64, &name) {
            Some(member_handle) => Value::NativeInt(member_handle as i64),
            None => Value::Null,
        }))
    }
}

/// `System.Runtime.CompilerServices.RuntimeHelpers.InitializeArray(Array, RuntimeFieldHandle)`:
/// fills the array's elements from the field's raw little-endian RVA initializer bytes (a
/// constant primitive array literal, `T[] a = {...}`). The field handle is the asm-folded
/// field token; its data blob was recorded at load. Each element is read at its width.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the first argument is not an array; the field-handle / blob
/// being absent is a no-op (the array keeps its zero elements) rather than a fault.
pub fn initialize_array(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let array = match args.first() {
        Some(&Value::Object(reference)) => reference,
        Some(Value::Null) => return Err(Trap::NullReference),
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let handle = type_handle_token(args.get(1));
    let Some(data) = module.field_rva_by_handle(handle) else {
        return Ok(None);
    };
    let Some(length) = vm.heap().array_len(array) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    if length == 0 {
        return Ok(None);
    }
    if vm.heap_mut().packed_init_from_blob(array, data) {
        return Ok(None);
    }
    let width_bytes = data.len() / length;
    for index in 0..length {
        let element = vm.heap().array_get(array, index).unwrap_or(Value::Int32(0));
        let Some(filled) = element_from_bytes(&element, data, index, width_bytes) else {
            break;
        };
        vm.heap_mut().array_set(array, index, filled);
    }
    Ok(None)
}

/// One array element read from the little-endian initializer blob at `index`, taking the
/// width from `width_bytes` (the array's element type width). `None` once the blob is
/// exhausted, so a too-short blob leaves the remaining elements at their zero value.
fn element_from_bytes(zero: &Value, data: &[u8], index: usize, width_bytes: usize) -> Option<Value> {
    let start = index.checked_mul(width_bytes)?;
    let bytes = data.get(start..start.checked_add(width_bytes)?)?;
    Some(match zero {
        Value::Int32(_) => Value::Int32(read_le_int(bytes) as i32),
        Value::Int64(_) => Value::Int64(read_le_int(bytes)),
        Value::NativeInt(_) => Value::NativeInt(read_le_int(bytes)),
        #[cfg(feature = "float")]
        Value::Single(_) => Value::Single(f32::from_le_bytes(bytes.try_into().ok()?)),
        #[cfg(feature = "float")]
        Value::Float(_) => Value::Float(f64::from_le_bytes(bytes.try_into().ok()?)),
        _ => return None,
    })
}

/// A little-endian integer of `bytes.len()` (1, 2, 4, or 8) bytes, sign-extended to i64.
fn read_le_int(bytes: &[u8]) -> i64 {
    let mut buf = [0u8; 8];
    buf[..bytes.len()].copy_from_slice(bytes);
    let unsigned = u64::from_le_bytes(buf);
    let bits = bytes.len() * 8;
    if bits < 64 && unsigned & (1 << (bits - 1)) != 0 {
        (unsigned | (!0u64 << bits)) as i64
    } else {
        unsigned as i64
    }
}

/// The text of a string argument (None if absent or not a string).
fn string_value(vm: &Vm, arg: Option<&Value>) -> Option<String> {
    match arg {
        Some(Value::Object(reference)) => vm
            .heap()
            .as_string(*reference)
            .map(|chars| String::from_utf16_lossy(&chars)),
        _ => None,
    }
}

/// `T[,]::Get(i0, i1, ...)`: the element of a multi-dimensional array at the given indices.
///
/// # Errors
/// [`Trap::NullReference`] for a null array; [`Trap::IndexOutOfRange`] if an index is out of
/// range (or the rank does not match).
pub fn md_array_get(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    let indices = int_indices(&args[1..]);
    vm.heap()
        .md_array_get(array, &indices)
        .map(Some)
        .ok_or_else(|| Trap::IndexOutOfRange(indices.first().copied().unwrap_or(0)))
}

/// `T[,]::Set(i0, i1, ..., value)`: stores `value` at the given indices.
///
/// # Errors
/// [`Trap::NullReference`] for a null array; [`Trap::IndexOutOfRange`] if an index is out of
/// range (or the rank does not match); [`Trap::ArrayTypeMismatch`] for a reference incompatible
/// with the array's recorded element type.
pub fn md_array_set(vm: &mut Vm, module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    let split = args.len().saturating_sub(1);
    let indices = int_indices(&args[1..split]);
    let value = args.get(split).cloned().unwrap_or(Value::Null);
    vm.heap().md_array_flat_index(array, &indices)
        .ok_or_else(|| Trap::IndexOutOfRange(indices.first().copied().unwrap_or(0)))?;
    if let (Value::Object(_) | Value::NativeInt(_), Some((_, array_type))) =
        (&value, vm.heap().md_array_type(array))
    {
        if let Some(CastElem::MdArray { element, .. }) = module.cast_elem(array_type) {
            if !crate::interp::reference_matches_element(module, vm, &value, &element) {
                return Err(Trap::ArrayTypeMismatch);
            }
        }
    }
    if vm.heap_mut().md_array_set(array, &indices, value) {
        Ok(None)
    } else {
        Err(Trap::IndexOutOfRange(indices.first().copied().unwrap_or(0)))
    }
}

/// `T[,]::Address(i0, i1, ...)`: a managed pointer to the element of a multi-dimensional
/// array at the given indices (what C# emits for `ref a[i,j]`). The element lives at the
/// row-major flat index into the array's storage -- computed exactly as `md_array_get`
/// does -- and is addressed by a `Location::Element` carrying that flat index, the same
/// element-pointer form `ldelema` yields for a single-dimensional array.
///
/// # Errors
/// [`Trap::NullReference`] for a null array; [`Trap::IndexOutOfRange`] if an index is out of
/// range (or the rank does not match).
pub fn md_array_address(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    let indices = int_indices(&args[1..]);
    let flat = vm
        .heap()
        .md_array_flat_index(array, &indices)
        .ok_or_else(|| Trap::IndexOutOfRange(indices.first().copied().unwrap_or(0)))?;
    Ok(Some(Value::ByRef(crate::value::Location::Element {
        array,
        index: flat,
        byte_offset: 0,
    })))
}

/// The integer indices of a multi-dimensional array access (int32 / native-int values).
fn int_indices(values: &[Value]) -> Vec<i32> {
    values
        .iter()
        .map(|value| match value {
            Value::Int32(n) => *n,
            Value::Int64(n) | Value::NativeInt(n) => *n as i32,
            _ => 0,
        })
        .collect()
}

/// `Array::get_Length` (the `Length` property): the total number of elements.
///
/// # Errors
/// [`Trap::NullReference`] for a null array.
pub fn md_array_length(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    let length = i32::try_from(vm.heap().array_len(array).unwrap_or(0)).unwrap_or(i32::MAX);
    Ok(Some(Value::Int32(length)))
}

/// `Array::GetLength(dim)`: the length of the given dimension.
///
/// # Errors
/// [`Trap::NullReference`] for a null array.
pub fn md_array_get_length(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    let dim = match args.get(1) {
        Some(Value::Int32(n)) => *n,
        _ => 0,
    };
    Ok(Some(Value::Int32(
        vm.heap().array_dimension(array, dim).unwrap_or(0),
    )))
}

/// `Array::get_Rank` (the `Rank` property): the array's dimension count -- 1 for a
/// single-dimension array, the dimension count for a rectangular one.
///
/// # Errors
/// [`Trap::NullReference`] for a null array.
pub fn array_rank(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    let rank = vm.heap().array_rank(array).unwrap_or(0);
    Ok(Some(Value::Int32(rank)))
}

/// `System.Array.GetValue(int)`: the element at `index` as an `object`. A reference
/// element (or null) is returned as-is; a value-type element is boxed as the array's ELEMENT
/// type (III.4.1), so a `byte[]` element answers `GetType()`, `is` and `Equals` as a `Byte`
/// and a `Nullable<T>` element boxes as its `T`, or is null when it has no value, matching .NET.
///
/// # Errors
/// [`Trap::NullReference`] for a null array; [`Trap::IndexOutOfRange`] if `index` is out
/// of range.
pub fn array_get_value(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    let Some(&Value::Int32(index)) = args.get(1) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let element = usize::try_from(index)
        .ok()
        .and_then(|index| vm.heap().array_get(array, index))
        .ok_or(Trap::IndexOutOfRange(index))?;
    let element_type = vm.heap().array_element_type(array).unwrap_or(0);
    Ok(Some(box_as_declared(vm, module, element_type, element)))
}

/// `value`, which a place of the type `declared` holds, as an `object`: a reference, null and a reflection
/// value are one already, and a value-type value is boxed as `declared`, tagged with that type's canonical
/// handle, so the box has its identity. A `Nullable<T>` boxes as its `T`, or is null when it has no value
/// (ECMA-335 6th ed III.4.1). `declared` is an asm-folded handle, `0` where nothing recorded the place's type.
///
fn box_as_declared(vm: &mut Vm, module: &Module, declared: u64, value: Value) -> Value {
    let type_id = (declared != 0).then(|| module.type_id_by_handle(declared)).flatten();
    match value {
        Value::Object(_) | Value::Null => return value,
        Value::NativeInt(handle)
            if crate::interp::holds_references(module, declared)
                || type_id.is_none() && crate::interp::reflection_class_of(module, handle as u64).is_some() =>
        {
            return value;
        }
        _ => {}
    }
    if let Some(type_id) = type_id {
        let asm = (declared >> 32) as u8;
        let token = lamella_token::Token(declared as u32);
        if let Some(underlying) = crate::interp::nullable_underlying_of(module, asm, token) {
            let underlying = module.canonical_type_handle(underlying).unwrap_or(underlying);
            return match value {
                Value::Struct(fields) if matches!(fields.first(), Some(Value::Int32(0))) => Value::Null,
                Value::Struct(fields) => match fields.get(1) {
                    Some(inner) => Value::Object(vm.heap_mut().alloc_boxed(underlying, inner.clone())),
                    None => Value::Null,
                },
                other => Value::Object(vm.heap_mut().alloc_boxed(underlying, other)),
            };
        }
        let tag = module.type_handle_of(type_id).unwrap_or(declared);
        return Value::Object(vm.heap_mut().alloc_boxed(tag, value));
    }
    let token = module.primitive_type_token(&value).unwrap_or(0);
    Value::Object(vm.heap_mut().alloc_boxed(token, value))
}

/// `System.Array.SetValue(object value, int index)`: stores `value` at `index`, or refuses it the way
/// .NET does. The index is checked first; then the array's ELEMENT type decides:
/// - a reference element takes null, or any reference its type admits;
/// - a `Nullable<T>` element takes null (no value) or a box of exactly `T`;
/// - any other value-type element takes null as its zero, or a box of exactly its own type, and a
///   PRIMITIVE element also takes a primitive -- or an enum, as its underlying type -- that widens
///   to it, converted.
///
/// A primitive that does not widen raises `ArgumentException`; every other refused value raises
/// `InvalidCastException`, each with .NET's message.
///
///
/// # Errors
/// [`Trap::NullReference`] for a null array; [`Trap::IndexOutOfRange`] if `index` is out of
/// range; [`Trap::Refused`] for a value the element type neither is nor converts from.
pub fn array_set_value(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    let value = args.get(1).cloned().unwrap_or(Value::Null);
    let Some(&Value::Int32(index)) = args.get(2) else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let slot = usize::try_from(index).map_err(|_| Trap::IndexOutOfRange(index))?;
    let current = vm
        .heap()
        .array_get(array, slot)
        .ok_or(Trap::IndexOutOfRange(index))?;
    let element = vm.heap().array_element_type(array).unwrap_or(0);
    let to_store = store_value(vm, module, element, &current, value)?;
    if vm.heap_mut().array_set(array, slot, to_store) {
        Ok(None)
    } else {
        Err(Trap::IndexOutOfRange(index))
    }
}

/// .NET's message when `Array.SetValue` refuses a value.
const STORE_CANNOT_CAST: &str = "Object cannot be stored in an array of this type.";

/// .NET's message when `Array.SetValue` refuses a primitive that does not widen to the element.
const STORE_CANNOT_WIDEN: &str = "Cannot widen from source type to target type either because the source type is a not a primitive type or the conversion cannot be accomplished.";

/// The value [`array_set_value`] stores for `value` in an array whose element type is `element`
/// (an asm-folded handle, `0` when the array records none) and whose target slot holds `current`.
///
/// # Errors
/// [`Trap::Refused`] when the element type refuses `value`.
fn store_value(
    vm: &mut Vm,
    module: &Module,
    element: u64,
    current: &Value,
    value: Value,
) -> Result<Value, Trap> {
    let cannot_cast = || Trap::Refused(RefusedWith::InvalidCast, Cow::Borrowed(STORE_CANNOT_CAST));
    let asm = (element >> 32) as u8;
    let token = lamella_token::Token(element as u32);
    if matches!(current, Value::Object(_) | Value::Null) || crate::interp::holds_references(module, element) {
        return match value {
            Value::Null => Ok(Value::Null),
            value
                if element == 0 || crate::interp::element_takes(module, vm, &value, element) =>
            {
                Ok(value)
            }
            _ => Err(cannot_cast()),
        };
    }
    if value == Value::Null {
        if element != 0 {
            if let Some(underlying) = crate::interp::nullable_underlying_of(module, asm, token) {
                return crate::interp::nullable_from_boxed(module, vm, asm, token, underlying, &value)
                    .ok_or_else(cannot_cast);
            }
        }
        return Ok(crate::object::zeroed_value(current));
    }
    let Value::Object(reference) = value else {
        return Err(cannot_cast());
    };
    let Some(tag) = vm.heap().boxed_type_token(reference) else {
        return Err(cannot_cast());
    };
    if element == 0 {
        return vm.heap().boxed_value(reference).ok_or_else(cannot_cast);
    }
    if let Some(underlying) = crate::interp::nullable_underlying_of(module, asm, token) {
        return crate::interp::nullable_from_boxed(module, vm, asm, token, underlying, &value)
            .ok_or_else(cannot_cast);
    }
    if crate::interp::boxed_is_underlying(module, tag, element) {
        return vm.heap().boxed_value(reference).ok_or_else(cannot_cast);
    }
    if let (Some(to), Some(from)) = (
        element_prim(module, element, false),
        element_prim(module, tag, true),
    ) {
        let boxed = vm.heap().boxed_value(reference).ok_or_else(cannot_cast)?;
        return if from == to {
            Ok(boxed)
        } else if widens(from, to) {
            widen_value(from, to, &boxed).ok_or_else(cannot_cast)
        } else {
            Err(Trap::Refused(RefusedWith::Argument, Cow::Borrowed(STORE_CANNOT_WIDEN)))
        };
    }
    Err(cannot_cast())
}

/// `System.Array.Clone()` (the `ICloneable.Clone` implementation): a SHALLOW copy -- a new
/// array of the same shape whose elements are the same values. Reference elements are
/// shared, value-type elements copied, matching .NET. The element-type/dimension info is
/// carried by the heap array itself, so the managed `Array` base (which cannot name its
/// element type) crosses to this runtime primitive, the same way `GetValue`/`SetValue` do.
///
/// # Errors
/// [`Trap::NullReference`] if `this` is null or not an array.
pub fn array_clone(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let Some(&Value::Object(array)) = args.first() else {
        return Err(Trap::NullReference);
    };
    match vm.heap_mut().try_clone_array(array) {
        Ok(Some(clone)) => Ok(Some(Value::Object(clone))),
        Ok(None) => Err(Trap::NullReference),
        Err(Refused) => Err(Trap::OutOfMemory),
    }
}

/// `System.Array.CloneRange(Array, int, int)`, the core of `RuntimeHelpers.GetSubArray`: a new array of the
/// given number of elements from an index on, of the element type the given array has, each element copied
/// as [`array_clone`] copies it. The managed caller has checked that the elements are all in the array.
///
/// # Errors
/// [`Trap::NullReference`] if the first argument is null, not a one-dimensional array, or the elements asked
/// for are not all in it.
pub fn array_clone_range(vm: &mut Vm, _module: &Module, args: &[Value]) -> Result<Option<Value>, Trap> {
    let [Value::Object(array), Value::Int32(start), Value::Int32(count), ..] = args else {
        return Err(Trap::NullReference);
    };
    let (Ok(start), Ok(count)) = (usize::try_from(*start), usize::try_from(*count)) else {
        return Err(Trap::NullReference);
    };
    match vm.heap_mut().try_clone_array_range(*array, start, count) {
        Ok(Some(part)) => Ok(Some(Value::Object(part))),
        Ok(None) => Err(Trap::NullReference),
        Err(Refused) => Err(Trap::OutOfMemory),
    }
}

/// `System.Array.CreateInstance(Type, int)`'s runtime core: a new zero-initialized array of
/// `length` elements whose element type is the one the `Type` names.
///
/// A `System.Type` on this runtime IS the asm-folded type handle (`typeof(T)` lowers to
/// `ldtoken`/`GetTypeFromHandle`, which answers the token rather than a heap object), so unfolding
/// it recovers exactly the `(assembly, token)` pair a `newarr` written at the same element type
/// would carry -- and the allocation below is `newarr`'s own, shared rather than reimplemented.
/// That is what makes `CreateInstance(typeof(T), n)` and `new T[n]` produce the same array: the
/// same packing decision and the same element zero, including a struct element's field-zeroed
/// instance rather than a null.
///
/// The managed wrapper has already rejected a null element type and a negative length, so the
/// arguments arriving here are a handle and a non-negative count.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the arguments are not a type handle and an `int`, or if the count is
/// negative (which the wrapper should have refused); [`Trap::OutOfMemory`] at the object budget, and
/// when the memory for the array cannot be had.
pub fn array_create_instance(
    vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (Some(&Value::NativeInt(handle)), Some(&Value::Int32(length))) = (args.first(), args.get(1))
    else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let length = usize::try_from(length).map_err(|_| Trap::TypeMismatch(Opcode::Call))?;
    crate::interp::check_alloc_budget(vm)?;
    let handle = handle as u64;
    // An array or a pointer type can have no token of its own. An element of an array type starts as null, and one
    // of a pointer type as the null pointer.
    let zero = match type_shape(module, handle) {
        Some(CastElem::Array(_) | CastElem::MdArray { .. }) => Some(Value::Null),
        Some(CastElem::Pointer(_)) => Some(Value::NativeInt(0)),
        _ => None,
    };
    if let Some(zero) = zero {
        vector_type(handle).ok_or(Trap::OutOfMemory)?;
        let object = vm.heap_mut().try_alloc_array_of(&zero, length, handle, None)
            .ok_or(Trap::OutOfMemory)?;
        return Ok(Some(Value::Object(object)));
    }
    let asm = (handle >> 32) as u8;
    let token = lamella_token::Token(handle as u32);
    let Some(object) = crate::interp::alloc_array_of_element(vm, module, asm, token, length) else {
        return Err(Trap::OutOfMemory);
    };
    Ok(Some(Value::Object(object)))
}

/// `System.Buffer.ByteLength(Array)`: the array's total byte length (element count times the
/// element type's byte width). Returns `-1` -- the sentinel the managed `Buffer.ByteLength`
/// wrapper turns into `ArgumentException` -- for an array whose element type is NOT a primitive
/// (a reference / value-type array), which `System.Buffer` does not accept. A null receiver is
/// rejected by the managed wrapper before this is reached.
///
/// # Errors
/// [`Trap::NullReference`] if the argument is null; [`Trap::TypeMismatch`] if it is not an object.
pub fn buffer_byte_length(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let array = match args.first() {
        Some(&Value::Object(reference)) => reference,
        Some(Value::Null) => return Err(Trap::NullReference),
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    let length = match vm.heap().buffer_byte_length(array) {
        Some(bytes) => i32::try_from(bytes).unwrap_or(i32::MAX),
        None => -1,
    };
    Ok(Some(Value::Int32(length)))
}

/// `System.Buffer.BlockCopy(Array src, int srcOffset, Array dst, int dstOffset, int count)`:
/// copies `count` bytes from `src`'s flat little-endian byte image (at byte `srcOffset`) into
/// `dst`'s (at byte `dstOffset`). The managed wrapper has already validated the arguments (null,
/// negative offset/count, non-primitive arrays, and ranges within `ByteLength`), so a `false`
/// result from the heap here is a logic error rather than a user-facing exception.
///
/// # Errors
/// [`Trap::NullReference`] if `src` or `dst` is null; [`Trap::TypeMismatch`] for a non-object
/// reference or non-`int` offset/count; [`Trap::InvalidArgument`] if the (pre-validated) copy is
/// somehow out of range or over a non-primitive array.
pub fn buffer_block_copy(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let src = buffer_array_arg(args.first())?;
    let src_offset = buffer_count_arg(args.get(1))?;
    let dst = buffer_array_arg(args.get(2))?;
    let dst_offset = buffer_count_arg(args.get(3))?;
    let count = buffer_count_arg(args.get(4))?;
    if vm
        .heap_mut()
        .buffer_block_copy(src, src_offset, dst, dst_offset, count)
    {
        Ok(None)
    } else {
        Err(Trap::InvalidArgument)
    }
}

/// An array-reference argument of a `Buffer` intrinsic.
fn buffer_array_arg(arg: Option<&Value>) -> Result<crate::object::ObjectRef, Trap> {
    match arg {
        Some(&Value::Object(reference)) => Ok(reference),
        Some(Value::Null) => Err(Trap::NullReference),
        _ => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// A non-negative `int` byte offset / count argument of a `Buffer` intrinsic, as a `usize`. A
/// negative value cannot occur (the managed wrapper rejects it first) but maps to a type mismatch
/// rather than silently wrapping.
fn buffer_count_arg(arg: Option<&Value>) -> Result<usize, Trap> {
    match arg {
        Some(&Value::Int32(value)) => {
            usize::try_from(value).map_err(|_| Trap::TypeMismatch(Opcode::Call))
        }
        _ => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

/// The 128-bit `System.Decimal` value type, implemented over the same `lo`/`mid`/`hi`/`flags`
/// layout .NET uses: a 96-bit unsigned mantissa (the three 32-bit words) scaled by a power of
/// ten in `[0, 28]` (the scale lives in `flags` bits 16..23) with a sign in `flags` bit 31.
/// The decimal value is `(-1)^sign * mantissa * 10^-scale`.
///
/// The managed corlib (`corlib/System/Decimal.cs`) owns everything that only needs 64-bit
/// integer math -- the constructors, `ToString`, `Parse`, the integer conversions, hashing --
/// and reaches the intrinsics below for the operations whose intermediates can exceed 96 bits:
/// the five arithmetic operators, comparison, and the floating-point conversions.
///
/// Those operations live in [`lamella_decimal`], a `no_std` crate with no allocator, because a
/// compiled program on a device needs exactly the same arithmetic and reaches it without a
/// `Value` stack to unpack. Everything in this module is the marshalling on THIS side of that
/// boundary: a `Decimal` on the value stack is a `Value::Struct` of four `Value::Int32`s, and
/// the kernel takes and returns those same four words. Nothing here decides an arithmetic or a
/// rounding question, so the two tiers cannot answer one differently.
mod decimal_ops {
    use crate::value::Value;
    use alloc::boxed::Box;
    use lamella_decimal::Dec;

    /// Reads a [`Dec`] from a `Value::Struct` argument (the inline value-type form a `Decimal`
    /// takes on the stack): its four field slots are `lo, mid, hi, flags`, matching the field
    /// declaration order in the managed `corlib/System/Decimal.cs`. The four-field width is
    /// exactly what a `Decimal` instance carries, so any other shape is rejected.
    fn dec_arg(args: &[Value], index: usize) -> Option<Dec> {
        let fields = match args.get(index) {
            Some(Value::Struct(fields)) if fields.len() == 4 => fields,
            _ => return None,
        };
        let word = |i: usize| match fields[i] {
            Value::Int32(value) => Some(value as u32),
            _ => None,
        };
        Some(lamella_decimal::decode([
            word(0)?,
            word(1)?,
            word(2)?,
            word(3)?,
        ]))
    }

    /// Packs the kernel's four result words back into the `Value::Struct` form a `Decimal` takes
    /// on the value stack.
    pub fn encode(words: [u32; 4]) -> Value {
        Value::Struct(Box::new([
            Value::Int32(words[0] as i32),
            Value::Int32(words[1] as i32),
            Value::Int32(words[2] as i32),
            Value::Int32(words[3] as i32),
        ]))
    }

    /// Decodes the two-`Decimal` argument form (two `Value::Struct`s): `op_Addition(a, b)` etc.
    pub fn two(args: &[Value]) -> Option<(Dec, Dec)> {
        Some((dec_arg(args, 0)?, dec_arg(args, 1)?))
    }

    /// Decodes the single-`Decimal` argument form (one `Value::Struct`): the `this` of a unary
    /// conversion like `op_Explicit(decimal) -> double`.
    #[cfg(feature = "float")]
    pub fn one(args: &[Value]) -> Option<Dec> {
        dec_arg(args, 0)
    }
}

/// Maps a decimal kernel fault onto the trap that raises the matching .NET exception. The kernel
/// decides WHICH fault an operand pair produces, so a compiled program and the interpreter raise
/// the same exception for the same inputs; this only names the interpreter's side of it.
fn decimal_trap(fault: lamella_decimal::Fault) -> Trap {
    match fault {
        lamella_decimal::Fault::Overflow => Trap::Overflow,
        lamella_decimal::Fault::DivideByZero => Trap::DivideByZero,
    }
}

/// ECMA-334, second edition, 11.1.6, The decimal type. Clear the sign and
/// scale of an arithmetic zero after rounding. Conversions keep their own rules.
fn decimal_result(_module: &Module, words: [u32; 4]) -> Option<Value> {
    #[cfg(feature = "csharp-1-and-2-rules")]
    if words[..3] == [0, 0, 0] && _module.uses_csharp_1_library() {
        return Some(decimal_ops::encode([0; 4]));
    }
    Some(decimal_ops::encode(words))
}

/// `System.Decimal::DecAdd(lo1,mid1,hi1,flags1, lo2,mid2,hi2,flags2)`: the exact sum, returned
/// as the four `Decimal` words (`Value::Struct`). Backs the managed `op_Addition`. See
/// [`decimal_ops`] for the algorithm.
///
/// # Errors
/// [`Trap::TypeMismatch`] if the eight arguments are not `Int32`; [`Trap::Overflow`] if the
/// sum is outside the `Decimal` range.
pub fn decimal_add(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (a, b) = decimal_ops::two(args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    lamella_decimal::add(a, b)
        .map(|words| decimal_result(module, words))
        .map_err(decimal_trap)
}

/// `System.Decimal::DecSub(...)`: the exact difference (backs `op_Subtraction`).
///
/// # Errors
/// [`Trap::TypeMismatch`] for non-`Int32` arguments; [`Trap::Overflow`] on range overflow.
pub fn decimal_subtract(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (a, b) = decimal_ops::two(args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    lamella_decimal::subtract(a, b)
        .map(|words| decimal_result(module, words))
        .map_err(decimal_trap)
}

/// `System.Decimal::DecMul(...)`: the exact product (backs `op_Multiply`).
///
/// # Errors
/// [`Trap::TypeMismatch`] for non-`Int32` arguments; [`Trap::Overflow`] on range overflow.
pub fn decimal_multiply(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (a, b) = decimal_ops::two(args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    lamella_decimal::multiply(a, b)
        .map(|words| decimal_result(module, words))
        .map_err(decimal_trap)
}

/// `System.Decimal::DecDiv(...)`: the quotient at full Decimal precision (backs `op_Division`).
///
/// # Errors
/// [`Trap::TypeMismatch`] for non-`Int32` arguments; [`Trap::DivideByZero`] if the divisor is
/// zero; [`Trap::Overflow`] on range overflow.
pub fn decimal_divide(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (a, b) = decimal_ops::two(args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    lamella_decimal::divide(a, b)
        .map(|words| decimal_result(module, words))
        .map_err(decimal_trap)
}

/// `System.Decimal::DecRem(...)`: the remainder with the dividend's sign (backs `op_Modulus`).
///
/// # Errors
/// [`Trap::TypeMismatch`] for non-`Int32` arguments; [`Trap::DivideByZero`] for a zero divisor;
/// [`Trap::Overflow`] on range overflow.
pub fn decimal_remainder(
    _vm: &mut Vm,
    module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (a, b) = decimal_ops::two(args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    lamella_decimal::remainder(a, b)
        .map(|words| decimal_result(module, words))
        .map_err(decimal_trap)
}

/// `System.Decimal::DecCompare(...)`: `-1`/`0`/`1` by value (scale-independent). Backs
/// `CompareTo`, `Equals`, and every relational operator.
///
/// # Errors
/// [`Trap::TypeMismatch`] for non-`Int32` arguments.
pub fn decimal_compare(
    _vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let (a, b) = decimal_ops::two(args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    let ordering = lamella_decimal::compare(a, b).map_err(decimal_trap)?;
    Ok(Some(Value::Int32(ordering)))
}

/// `System.Decimal::FromDouble(double)`: the `Decimal(double)` ctor result as the four words.
///
/// # Errors
/// [`Trap::TypeMismatch`] for a non-`double` argument; [`Trap::Overflow`] for NaN / infinity /
/// out-of-range.
#[cfg(feature = "float")]
pub fn decimal_from_double(
    _vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let value = match args.first() {
        Some(&Value::Float(value)) => value,
        _ => return Err(Trap::TypeMismatch(Opcode::Call)),
    };
    lamella_decimal::from_double(value)
        .map(|words| Some(decimal_ops::encode(words)))
        .map_err(decimal_trap)
}

/// `System.Decimal::ToDouble(lo,mid,hi,flags)`: the `(double)dec` operator.
///
/// # Errors
/// [`Trap::TypeMismatch`] for non-`Int32` arguments.
#[cfg(feature = "float")]
pub fn decimal_to_double(
    _vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let a = decimal_ops::one(args).ok_or(Trap::TypeMismatch(Opcode::Call))?;
    Ok(Some(Value::Float(lamella_decimal::to_double(a))))
}

#[cfg(test)]
#[path = "type_identity_tests.rs"]
mod type_identity_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::Module;
    use crate::{Vm, run};
    use alloc::boxed::Box;
    use alloc::vec;
    use lamella_cil::{Instruction, MethodBodyImage, Operand};
    use lamella_token::Token;

    #[test]
    fn a_number_formatted_without_the_heap_reads_as_its_decimal_text() {
        assert_eq!(StackText::<11>::of(i32::MIN).as_str(), "-2147483648");
        assert_eq!(StackText::<11>::of(i32::MAX).as_str(), "2147483647");
        assert_eq!(StackText::<11>::of(0).as_str(), "0");
        assert_eq!(StackText::<20>::of(i64::MIN).as_str(), "-9223372036854775808");
        assert_eq!(StackText::<20>::of(i64::MAX).as_str(), "9223372036854775807");
        assert_eq!(StackText::<3>::of(12345).as_str(), "123");
        assert_eq!(units_vec(2, [1u16, 2, 3]).map(|units| (units.len(), units)), Ok((3, vec![1, 2, 3])));
        assert_eq!(units_vec(3, [1u16, 2, 3]).map(|units| units.capacity()), Ok(3));
    }

    #[cfg(feature = "reflection")]
    #[test]
    fn event_attributes_have_a_registered_runtime_bridge() {
        use crate::intrinsic_registry::{intrinsic_by_id, intrinsic_id};
        let bridge = intrinsic_by_id(intrinsic_id("type_event_custom_attributes"))
            .expect("event custom attributes need a runtime bridge");
        let mut vm = Vm::new();
        let module = Module::new();
        let name = vm.heap_mut().alloc_string(&"Missing".encode_utf16().collect::<Vec<_>>()).unwrap();
        let value = bridge(&mut vm, &module, &[
            Value::NativeInt(0x0200_0001), Value::Object(name), Value::Int32(0),
        ]).expect("missing event returns an empty attribute array");
        let Some(Value::Object(array)) = value else { panic!("attribute array") };
        assert_eq!(vm.heap().array_len(array), Some(0));
        assert_eq!(bridge(&mut vm, &module, &[Value::Null]), Err(Trap::TypeMismatch(Opcode::Callvirt)));
    }

    #[test]
    fn an_empty_vector_preserves_the_declared_type_across_assemblies() {
        let mut module = Module::new();
        let class = module.add_type(vec![]);
        module.bind_type_token(0, Token(0x0200_0001), class);
        module.bind_type_token(1, Token(0x0100_0001), class);
        let mut vm = Vm::new();
        let alias = crate::module::asm_key(1, 0x0100_0001);
        let typed = Value::Object(vm.heap_mut().alloc_typed_array(vec![], alias));
        let declared = Value::NativeInt(0x0200_0001);
        assert_eq!(
            array_element_type(&mut vm, &module, &[typed]),
            type_from_handle(&mut vm, &module, core::slice::from_ref(&declared))
        );

        let untyped = Value::Object(vm.heap_mut().alloc_array(vec![]));
        assert_eq!(
            array_element_type(&mut vm, &module, core::slice::from_ref(&untyped)),
            Ok(Some(Value::Null))
        );
        assert_eq!(
            array_can_write_as(&mut vm, &module, &[untyped, declared]),
            Ok(Some(Value::Int32(1)))
        );
    }

    #[test]
    fn reference_equals_recognizes_type_handle_identity() {
        let mut module = Module::new();
        let first = module.add_type(vec![]);
        let second = module.add_type(vec![]);
        module.bind_type_token(0, Token(0x0200_0001), first);
        module.bind_type_token(1, Token(0x0100_0001), first);
        module.bind_type_token(1, Token(0x0200_0001), second);
        let mut vm = Vm::new();
        let handle = |asm, token| Value::NativeInt(crate::module::asm_key(asm, token) as i64);
        let first_type = type_from_handle(&mut vm, &module, &[handle(0, 0x0200_0001)])
            .unwrap().unwrap();
        let alias = type_from_handle(&mut vm, &module, &[handle(1, 0x0100_0001)])
            .unwrap().unwrap();
        let other = type_from_handle(&mut vm, &module, &[handle(1, 0x0200_0001)])
            .unwrap().unwrap();
        for (a, b, expected) in [
            (first_type.clone(), first_type.clone(), 1),
            (first_type.clone(), alias.clone(), 1),
            (alias, first_type.clone(), 1),
            (first_type.clone(), other, 0),
            (first_type.clone(), Value::Null, 0),
            (Value::Null, first_type, 0),
        ] {
            assert_eq!(
                object_reference_equals(&mut vm, &module, &[a, b]),
                Ok(Some(Value::Int32(expected)))
            );
        }
    }

    #[test]
    fn type_from_handle_returns_one_reference_for_each_resolved_type() {
        for frozen in [false, true] {
            for reverse in [false, true] {
                let mut module = Module::new();
                let named = module.add_type(vec![]);
                module.bind_type_token(0, Token(0x0200_0001), named);
                module.bind_type_token(1, Token(0x0100_0007), named);
                let mut handles = vec![(0x0200_0001, crate::asm_key(1, 0x0100_0007))];
                for (row, element) in [
                    CastElem::Array(Box::new(CastElem::Prim(crate::CastPrim::I4))),
                    CastElem::Array(Box::new(CastElem::Prim(crate::CastPrim::U4))),
                    CastElem::MdArray { element: Box::new(CastElem::String), rank: 2 },
                    CastElem::MdArray { element: Box::new(CastElem::String), rank: 3 },
                    CastElem::Pointer(Box::new(CastElem::Prim(crate::CastPrim::I4))),
                    CastElem::Pointer(Box::new(CastElem::Prim(crate::CastPrim::U4))),
                ].into_iter().enumerate() {
                    let row = row as u32;
                    let first = Token(0x1b00_0001 + row);
                    let alias = Token(0x1b00_0011 + row);
                    module.bind_cast_elem(0, first, element.clone());
                    module.bind_cast_elem(1, alias, element);
                    handles.push((u64::from(first.0), crate::asm_key(1, alias.0)));
                }
                for asm in [0, 1] {
                    module.bind_cast_elem(asm, Token(0x1b00_00ff), CastElem::Lenient);
                }
                if frozen { module.freeze(); }
                let mut vm = Vm::new();
                let instance = Value::Object(vm.heap_mut().alloc_instance(named, vec![]));
                let runtime_type = object_get_type(&mut vm, &module, &[instance]).unwrap();
                assert_eq!(type_from_handle(&mut vm, &module, &[
                    Value::NativeInt(crate::asm_key(1, 0x0100_0007) as i64),
                ]).unwrap(), runtime_type);
                let mut references = Vec::new();
                for (first, alias) in handles {
                    let (first, alias) = if reverse { (alias, first) } else { (first, alias) };
                    let a = type_from_handle(&mut vm, &module, &[Value::NativeInt(first as i64)]).unwrap();
                    let b = type_from_handle(&mut vm, &module, &[Value::NativeInt(alias as i64)]).unwrap();
                    assert_eq!(a, b, "raw reference identity, frozen={frozen}, reverse={reverse}");
                    assert!(!references.contains(&a), "different exact types must stay distinct");
                    references.push(a);
                }
                for asm in [0, 1] {
                    let unknown = Value::NativeInt(crate::asm_key(asm, 0x1b00_00ff) as i64);
                    assert_eq!(type_from_handle(&mut vm, &module, &[unknown.clone()]), Ok(Some(unknown)));
                }
                assert_eq!(type_from_handle(&mut vm, &module, &[Value::Null]), Ok(Some(Value::Null)));
            }
        }
    }

    #[test]
    fn reference_equals_keeps_boxed_native_values_distinct() {
        let module = Module::new();
        let mut vm = Vm::new();
        let first = Value::Object(vm.heap_mut().alloc_boxed(7, Value::NativeInt(42)));
        let second = Value::Object(vm.heap_mut().alloc_boxed(7, Value::NativeInt(42)));
        for (a, b, expected) in [
            (first.clone(), first.clone(), 1),
            (first.clone(), second, 0),
            (first, Value::NativeInt(42), 0),
            (Value::Null, Value::Null, 1),
        ] {
            assert_eq!(
                object_reference_equals(&mut vm, &module, &[a, b]),
                Ok(Some(Value::Int32(expected)))
            );
        }
    }

    #[test]
    fn delegate_combination_with_null_preserves_operand_identity() {
        let module = Module::new();
        let mut vm = Vm::new();
        let single = vm.heap_mut().alloc_delegate(Value::Null, 7, Some(1));
        let multiple = vm.heap_mut()
            .alloc_multicast(vec![(Value::Null, 7), (Value::Null, 8)], Some(1));
        for reference in [single, multiple] {
            let operand = Value::Object(reference);
            for arguments in [[Value::Null, operand.clone()], [operand.clone(), Value::Null]] {
                assert_eq!(delegate_combine(&mut vm, &module, &arguments), Ok(Some(operand.clone())));
            }
        }
        assert_eq!(
            delegate_combine(&mut vm, &module, &[Value::Null, Value::Null]),
            Ok(Some(Value::Null)),
        );
    }

    #[test]
    fn delegate_combination_of_non_null_operands_creates_an_ordered_copy() {
        let module = Module::new();
        let mut vm = Vm::new();
        let left = vm.heap_mut().alloc_delegate(Value::Null, 7, Some(1));
        let right = vm.heap_mut().alloc_delegate(Value::Null, 8, Some(1));
        let combined = delegate_combine(&mut vm, &module, &[Value::Object(left), Value::Object(right)]);
        let Ok(Some(Value::Object(result))) = combined else {
            panic!("expected a delegate");
        };
        assert_ne!(result, left);
        assert_ne!(result, right);
        assert_eq!(vm.heap().delegate_invocations(result), Ok(Some(vec![(Value::Null, 7), (Value::Null, 8)])));
        assert_eq!(vm.heap().delegate_type_id(result), Some(1));
        assert_eq!(vm.heap().delegate_invocations(left), Ok(Some(vec![(Value::Null, 7)])));
        assert_eq!(vm.heap().delegate_invocations(right), Ok(Some(vec![(Value::Null, 8)])));
        // Its entries are the two delegates themselves.
        let entries = [0, 1, 2].map(|index| vm.heap().delegate_entry(result, index));
        assert_eq!(entries, [Some(left), Some(right), None]);
    }

    #[test]
    fn copying_delegate_entries_preserves_a_bound_invoke_as_one_entry() {
        use crate::object::INVOKE_OF_TARGET;
        let module = Module::new();
        let mut vm = Vm::new();
        let heap = vm.heap_mut();
        let inner = heap.alloc_multicast(vec![(Value::Null, 7), (Value::Null, 8)], Some(1));
        let source = heap.alloc_multicast(
            vec![(Value::Object(inner), INVOKE_OF_TARGET), (Value::Null, 9)],
            Some(2),
        );
        let prototype = heap.alloc_delegate(Value::Object(source), INVOKE_OF_TARGET, Some(3));
        let copied = delegate_copy_entries(&mut vm, &module, &[Value::Object(prototype)]);
        let Ok(Some(Value::Object(result))) = copied else { panic!("expected a delegate") };
        assert_eq!(vm.heap().delegate_length(result), Some(2));
        assert_eq!(vm.heap().delegate_type_id(result), Some(3));
        for i in 0..2 {
            let before = vm.heap().delegate_entry(source, i).unwrap();
            let after = vm.heap().delegate_entry(result, i).unwrap();
            assert_eq!(vm.heap().delegate_type_id(before), Some(2));
            assert_eq!(vm.heap().delegate_type_id(after), Some(3));
            assert_eq!(vm.heap().delegate_method(before), vm.heap().delegate_method(after));
        }
    }

    /// A delegate made from another one holds that one, so it equals no delegate over the same method, and stands for the
    /// methods of the other one, through as many of them as there are.
    #[test]
    fn a_delegate_over_a_delegate_holds_it_and_stands_for_its_methods() {
        let module = Module::new();
        let mut vm = Vm::new();
        let heap = vm.heap_mut();
        let pair = heap.alloc_multicast(vec![(Value::Null, 7), (Value::Null, 8)], Some(1));
        let mut over = heap.alloc_delegate(Value::Object(pair), crate::object::INVOKE_OF_TARGET, Some(1));
        for _ in 0..100_000 {
            over = heap.alloc_delegate(Value::Object(over), crate::object::INVOKE_OF_TARGET, Some(1));
        }
        assert_eq!(heap.delegate_invocations(over), Ok(Some(vec![(Value::Null, 7), (Value::Null, 8)])));
        assert_eq!(heap.delegate_length(over), Some(1));
        let (over, pair) = (Value::Object(over), Value::Object(pair));
        assert_eq!(delegate_equals(&mut vm, &module, &[over.clone(), pair.clone()]), Ok(Some(Value::Int32(0))));
        assert_eq!(delegate_remove(&mut vm, &module, &[pair.clone(), over]), Ok(Some(pair)));
    }

    /// `Remove` answers the delegates that are left as they are: the one itself when one is left, and the same entries in
    /// a new list when more are.
    #[test]
    fn a_removal_leaves_the_other_entries_themselves() {
        let module = Module::new();
        let mut vm = Vm::new();
        let [a, b, c, again] = [7, 8, 9, 8].map(|method| vm.heap_mut().alloc_delegate(Value::Null, method, Some(1)));
        let mut combine = |x: Value, y: ObjectRef| {
            delegate_combine(&mut vm, &module, &[x, Value::Object(y)]).expect("combined").expect("a value")
        };
        let two = combine(Value::Object(a), b);
        let three = combine(two.clone(), c);
        let equal_to_b = Value::Object(again);
        assert_eq!(delegate_remove(&mut vm, &module, &[two, equal_to_b.clone()]), Ok(Some(Value::Object(a))));
        let Ok(Some(Value::Object(left))) = delegate_remove(&mut vm, &module, &[three, equal_to_b]) else {
            panic!("expected a delegate");
        };
        let entries = [0, 1, 2].map(|index| vm.heap().delegate_entry(left, index));
        assert_eq!(entries, [Some(a), Some(c), None]);
    }

    /// `Combine` and `Remove` take delegates of one type, as .NET does.
    #[test]
    fn delegates_of_two_types_are_not_combined_and_not_removed() {
        let module = Module::new();
        let mut vm = Vm::new();
        let [a, b] = [1, 2].map(|type_id| Value::Object(vm.heap_mut().alloc_delegate(Value::Null, 7, Some(type_id))));
        let refused = Err(Trap::Refused(crate::trap::RefusedWith::Argument, "Delegates must be of the same type.".into()));
        assert_eq!(delegate_combine(&mut vm, &module, &[a.clone(), b.clone()]), refused);
        assert_eq!(delegate_remove(&mut vm, &module, &[a, b]), refused);
    }

    /// The bit table in [`widens`] answers exactly the relation it encodes -- the widening .NET
    /// applies to Array.SetValue and Array.Copy, for every pair of the twelve numeric
    /// primitives -- for all fourteen kinds, both ends included.
    #[test]
    fn widens_is_dotnets_widening_relation() {
        use CastPrim::{Bool, Char, F4, F8, I, I1, I2, I4, I8, U, U1, U2, U4, U8};
        let expected = |from: CastPrim, to: CastPrim| {
            from == to
                || match from {
                    Char => matches!(to, U2 | I4 | U4 | I8 | U8 | F4 | F8),
                    I1 => matches!(to, I2 | I4 | I8 | F4 | F8),
                    U1 => matches!(to, Char | I2 | U2 | I4 | U4 | I8 | U8 | F4 | F8),
                    I2 => matches!(to, I4 | I8 | F4 | F8),
                    U2 => matches!(to, Char | I4 | U4 | I8 | U8 | F4 | F8),
                    I4 => matches!(to, I8 | F4 | F8),
                    U4 => matches!(to, I8 | U8 | F4 | F8),
                    I8 | U8 => matches!(to, F4 | F8),
                    F4 => matches!(to, F8),
                    Bool | F8 | I | U => false,
                }
        };
        let kinds = [Bool, Char, I1, U1, I2, U2, I4, U4, I8, U8, F4, F8, I, U];
        for from in kinds {
            for to in kinds {
                assert_eq!(widens(from, to), expected(from, to), "{from:?} -> {to:?}");
            }
        }
    }

    /// `Type.IsAssignableFrom` -- the only one of the five BCL-baseline members that carries real
    /// logic rather than a type-model constant, so it is the one that can be wrong. Partition IV gives three true-cases and one false-case and each
    /// is asserted here, IN BOTH DIRECTIONS: the direction is the part of this contract that reads
    /// backwards, and a swapped implementation passes every reflexive test while failing every
    /// interesting one.
    ///
    /// UNGATED, deliberately. These members are floor -- the standard requires them with the
    /// reflection knob off -- so a test behind `#[cfg(feature = "reflection")]` would run in
    /// exactly the builds that do not need the guarantee.
    #[test]
    fn is_assignable_from_answers_the_four_partition_iv_cases() {
        let mut module = Module::new();
        let base = module.add_type(Vec::new());
        let derived = module.add_type(Vec::new());
        let unrelated = module.add_type(Vec::new());
        let iface = module.add_type(Vec::new());
        let implementor = module.add_type(Vec::new());

        module.set_type_base(derived, Some(base));
        module.set_type_interfaces(implementor, Vec::from([iface]));

        let handle = |n: u32| crate::module::asm_key(0, 0x0200_0000 | n);
        for (n, id) in [(1u32, base), (2, derived), (3, unrelated), (4, iface), (5, implementor)] {
            module.bind_type_token(0, Token(0x0200_0000 | n), id);
        }

        let mut vm = Vm::new();
        let ask = |vm: &mut Vm, target: u32, source: Option<u32>| {
            let args = match source {
                Some(s) => vec![
                    Value::NativeInt(handle(target) as i64),
                    Value::NativeInt(handle(s) as i64),
                ],
                None => vec![Value::NativeInt(handle(target) as i64), Value::Null],
            };
            match type_is_assignable_from(vm, &module, &args) {
                Ok(Some(Value::Int32(n))) => n != 0,
                other => panic!("IsAssignableFrom returned {other:?}"),
            }
        };

        assert!(!ask(&mut vm, 1, None), "IsAssignableFrom(null) is false, never a trap");

        assert!(ask(&mut vm, 1, Some(1)), "a type is assignable from itself");

        assert!(ask(&mut vm, 1, Some(2)), "base IsAssignableFrom derived");
        assert!(
            !ask(&mut vm, 2, Some(1)),
            "derived is NOT assignable from base -- the direction, which is the whole test"
        );

        assert!(ask(&mut vm, 4, Some(5)), "an interface IsAssignableFrom its implementor");
        assert!(
            !ask(&mut vm, 5, Some(4)),
            "an implementor is NOT assignable from the interface"
        );

        assert!(!ask(&mut vm, 1, Some(3)));
        assert!(!ask(&mut vm, 3, Some(1)));
    }

    /// A type definition has neither an array nor a pointer signature.
    #[test]
    fn the_type_model_answers_array_and_pointer_shapes_consistently() {
        let mut module = Module::new();
        let a_type = module.add_type(Vec::new());
        module.bind_type_token(0, Token(0x0200_0001), a_type);
        let args = vec![Value::NativeInt(crate::module::asm_key(0, 0x0200_0001) as i64)];
        let mut vm = Vm::new();

        assert_eq!(
            type_is_array(&mut vm, &module, &args),
            Ok(Some(Value::Int32(0))),
            "a TypeDef handle never names an array type"
        );
        assert_eq!(
            type_is_pointer(&mut vm, &module, &args),
            Ok(Some(Value::Int32(0))),
            "nor a pointer type -- same reason, and IsArray already answered it"
        );
        assert_eq!(
            type_get_element_type(&mut vm, &module, &args),
            Ok(Some(Value::Null)),
            "so GetElementType takes Partition IV's `otherwise, returns null` arm"
        );
    }

    #[test]
    fn array_type_references_keep_the_declared_element_without_a_matching_type_spec() {
        let mut module = Module::new();
        let class = module.add_type(vec![]);
        let def = Token::new(0x02, 1);
        let alias = Token::new(0x01, 7);
        let ctor = Token::new(0x0a, 3);
        let nested = Token::new(0x1b, 4);
        let element = crate::asm_key(1, alias.0);
        module.bind_type_token(0, def, class);
        module.bind_type_token(1, alias, class);
        module.bind_cast_elem(1, alias, CastElem::Named(element));
        let vector = CastElem::Array(Box::new(CastElem::Named(element)));
        module.bind_cast_elem(1, nested, CastElem::Array(Box::new(vector.clone())));
        module.bind_cast_elem(1, ctor, CastElem::MdArray { element: Box::new(vector), rank: 3 });
        let int = module.add_type(vec![]);
        let int_def = Token::new(0x02, 2);
        module.bind_type_token(0, int_def, int);
        module.bind_type_full_name(int, "System.Int32".into());
        let ints = Token::new(0x1b, 5);
        module.bind_cast_elem(1, ints, CastElem::Array(Box::new(CastElem::Prim(CastPrim::I4))));

        for frozen in [false, true] {
            if frozen { module.freeze(); }
            for object_first in [false, true] {
                let mut vm = Vm::new();
                let array = Value::Object(vm.heap_mut().alloc_typed_array(vec![], element));
                let grid = Value::Object(vm.heap_mut().alloc_md_array_typed(vec![1, 0, 1], crate::asm_key(1, ctor.0)));
                let outer = type_reference(&mut vm, &module, crate::asm_key(1, nested.0));
                let grid_type = object_get_type(&mut vm, &module, &[grid]).unwrap().unwrap();
                assert_eq!(type_get_array_rank(&mut vm, &module, core::slice::from_ref(&grid_type)), Ok(Some(Value::Int32(3))));
                let ints = Value::NativeInt(crate::asm_key(1, ints.0) as i64);
                assert_eq!(type_get_element_type(&mut vm, &module, &[ints]), Ok(Some(Value::NativeInt(int_def.0.into()))));
                let from_array = |vm: &mut Vm| object_get_type(vm, &module, core::slice::from_ref(&array));
                let from_nested = |vm: &mut Vm| type_get_element_type(vm, &module, core::slice::from_ref(&outer));
                let (first, second) = if object_first {
                    (from_array(&mut vm), from_nested(&mut vm))
                } else {
                    (from_nested(&mut vm), from_array(&mut vm))
                };
                let vector = first.unwrap().unwrap();
                assert_eq!(second, Ok(Some(vector.clone())));
                assert_eq!(type_get_element_type(&mut vm, &module, &[grid_type]), Ok(Some(vector.clone())));
                assert_eq!(type_is_array(&mut vm, &module, core::slice::from_ref(&vector)), Ok(Some(Value::Int32(1))));
                assert_eq!(type_get_array_rank(&mut vm, &module, core::slice::from_ref(&vector)), Ok(Some(Value::Int32(1))));
                let jagged = array_create_instance(&mut vm, &module, &[vector.clone(), Value::Int32(2)]).unwrap().unwrap();
                assert_eq!(object_get_type(&mut vm, &module, &[jagged]), Ok(Some(outer)));
                assert_eq!(type_get_element_type(&mut vm, &module, &[vector]), Ok(Some(Value::NativeInt(def.0.into()))));
            }
        }
    }

    #[test]
    fn an_array_of_pointers_is_an_array_of_the_same_pointers_alone() {
        let mut module = Module::new();
        let vector = |element| CastElem::Array(Box::new(element));
        let pointer = |element| CastElem::Pointer(Box::new(element));
        let shapes = [
            vector(pointer(CastElem::Prim(CastPrim::I4))),
            vector(pointer(CastElem::Prim(CastPrim::U4))),
            vector(pointer(CastElem::Void)),
            vector(CastElem::Prim(CastPrim::I)),
            vector(CastElem::Object),
        ];
        for (row, shape) in shapes.iter().enumerate() {
            module.bind_cast_elem(1, Token::new(0x1b, row as u32 + 1), shape.clone());
        }
        let handle = |row: usize| Value::NativeInt(crate::asm_key(1, Token::new(0x1b, row as u32 + 1).0) as i64);
        let mut vm = Vm::new();
        for from in 0..shapes.len() {
            for to in 0..shapes.len() {
                let same = Ok(Some(Value::Int32(i32::from(from == to))));
                assert_eq!(type_is_assignable_from(&mut vm, &module, &[handle(to), handle(from)]), same, "{from} to {to}");
            }
        }
        // The element type of `int*[]` has no token. An array of it holds null pointers, and its type is `int*[]` again.
        let element = type_get_element_type(&mut vm, &module, &[handle(0)]).unwrap().unwrap();
        let Some(Value::Object(array)) = array_create_instance(&mut vm, &module, &[element, Value::Int32(2)]).unwrap() else {
            panic!("no array");
        };
        assert_eq!(vm.heap().array_get(array, 1), Some(Value::NativeInt(0)));
        let of_the_array = object_get_type(&mut vm, &module, &[Value::Object(array)]).unwrap().unwrap();
        assert_eq!(reflect_handle_equals(&mut vm, &module, &[of_the_array, handle(0)]), Ok(Some(Value::Int32(1))));
    }

    #[test]
    fn pointer_arrays_keep_their_outer_type_before_and_after_freezing() {
        let mut module = Module::new();
        let pointer = CastElem::Pointer(Box::new(CastElem::Prim(CastPrim::I4)));
        let spec = |row| Token::new(0x1b, row);
        module.bind_cast_elem(1, spec(1), pointer.clone());
        module.bind_cast_elem(1, spec(2), CastElem::Array(Box::new(pointer.clone())));
        module.bind_cast_elem(1, spec(3), CastElem::MdArray { element: Box::new(pointer), rank: 2 });
        module.bind_cast_elem(2, spec(2), CastElem::Pointer(Box::new(CastElem::Void)));

        let check = |module: &Module| {
            let mut vm = Vm::new();
            for (assembly, row, array, pointer) in [(1, 1, 0, 1), (1, 2, 1, 0), (1, 3, 1, 0), (2, 2, 0, 1)] {
                let handle = crate::module::asm_key(assembly, spec(row).0);
                let args = [type_reference(&mut vm, module, handle)];
                assert_eq!(type_is_array(&mut vm, module, &args), Ok(Some(Value::Int32(array))));
                assert_eq!(type_is_pointer(&mut vm, module, &args), Ok(Some(Value::Int32(pointer))));
            }
        };
        check(&module);
        module.freeze();
        check(&module);
    }

    /// .NET notation anchors for the default (no-format) float rendering: fixed-point
    /// inside (-5, 17) for a double and (-5, 9) for a single, scientific outside,
    /// shortest digits either way. Every expected string here is ORACLE OUTPUT -- what
    /// `dotnet` (net8, invariant) actually printed for the same literal.
    #[cfg(feature = "float")]
    #[test]
    fn float_g_notation_matches_dotnet() {
        assert_eq!(format_double(3000000000.0), "3000000000");
        assert_eq!(format_double(999999999999999.0), "999999999999999");
        assert_eq!(format_double(1e15), "1000000000000000");
        assert_eq!(format_double(1.5e15), "1500000000000000");
        assert_eq!(format_double(1e16), "10000000000000000");
        assert_eq!(format_double(-1e16), "-10000000000000000");
        assert_eq!(format_double(12345678901234567.0), "12345678901234568");
        assert_eq!(format_double(1e17), "1E+17");
        assert_eq!(format_double(12345678901234567890.0), "1.2345678901234567E+19");
        assert_eq!(format_double(0.0001), "0.0001");
        assert_eq!(format_double(0.00001), "1E-05");
        assert_eq!(format_double(0.000012345678901234567), "1.2345678901234568E-05");
        assert_eq!(format_double(1e-10), "1E-10");
        assert_eq!(format_double(1e100), "1E+100");
        assert_eq!(format_double(5e-324), "5E-324");
        assert_eq!(format_double(123.456), "123.456");
        assert_eq!(format_double(0.0), "0");
        assert_eq!(format_double(f64::NAN), "NaN");
        assert_eq!(format_single(3000000000.0_f32), "3E+09");
        assert_eq!(format_single(2000000000.0_f32), "2E+09");
        assert_eq!(format_single(999999999.0_f32), "1E+09");
        assert_eq!(format_single(400000000.0_f32), "400000000");
        assert_eq!(format_single(123456792.0_f32), "123456790");
        assert_eq!(format_single(16777216.0_f32), "16777216");
        assert_eq!(format_single(9999999.0_f32), "9999999");
        assert_eq!(format_single(10000000.0_f32), "10000000");
        assert_eq!(format_single(3.4028235e38_f32), "3.4028235E+38");
        assert_eq!(format_single(0.00001_f32), "1E-05");
        assert_eq!(format_single(0.0001_f32), "0.0001");
        assert_eq!(format_single(1.5_f32), "1.5");
        assert_eq!(format_single(123.456_f32), "123.456");
    }

    #[derive(Debug)]
    struct MockNet {
        info: crate::net::InterfaceInfo,
        available: bool,
    }

    impl crate::net::NetBackend for MockNet {
        fn resolve(&mut self, _host: &str) -> alloc::vec::Vec<alloc::vec::Vec<u8>> {
            alloc::vec::Vec::new()
        }
        fn tcp_connect(&mut self, _addr: &[u8], _port: u16) -> crate::net::NetResult<crate::net::SocketHandle> {
            crate::net::NetResult::Error
        }
        fn connect_check(&mut self, _s: crate::net::SocketHandle) -> crate::net::NetResult<()> {
            crate::net::NetResult::Error
        }
        fn tcp_listen(&mut self, _addr: &[u8], _port: u16, _backlog: i32) -> crate::net::NetResult<crate::net::SocketHandle> {
            crate::net::NetResult::Error
        }
        fn accept(&mut self, _l: crate::net::SocketHandle) -> crate::net::NetResult<crate::net::SocketHandle> {
            crate::net::NetResult::Error
        }
        fn recv(&mut self, _s: crate::net::SocketHandle, _buf: &mut [u8]) -> crate::net::NetResult<usize> {
            crate::net::NetResult::Error
        }
        fn send(&mut self, _s: crate::net::SocketHandle, _buf: &[u8]) -> crate::net::NetResult<usize> {
            crate::net::NetResult::Error
        }
        fn udp_bind(&mut self, _addr: &[u8], _port: u16) -> crate::net::NetResult<crate::net::SocketHandle> {
            crate::net::NetResult::Error
        }
        fn udp_send_to(&mut self, _s: crate::net::SocketHandle, _buf: &[u8], _addr: &[u8], _port: u16) -> crate::net::NetResult<usize> {
            crate::net::NetResult::Error
        }
        fn udp_recv_from(&mut self, _s: crate::net::SocketHandle, _buf: &mut [u8], _sender: &mut [u8]) -> crate::net::NetResult<(usize, usize, u16)> {
            crate::net::NetResult::Error
        }
        fn local_port(&mut self, _s: crate::net::SocketHandle) -> Option<u16> {
            None
        }
        fn close(&mut self, _s: crate::net::SocketHandle) {}
        fn register(&mut self, _s: crate::net::SocketHandle, _i: crate::net::Interest) {}
        fn deregister(&mut self, _s: crate::net::SocketHandle) {}
        fn poll(&mut self, _timeout_ms: Option<u64>) -> alloc::vec::Vec<crate::net::SocketHandle> {
            alloc::vec::Vec::new()
        }

        fn network_available(&mut self) -> bool {
            self.available
        }
        fn interface_count(&mut self) -> u32 {
            1
        }
        fn interface_info(&mut self, index: u32) -> Option<crate::net::InterfaceInfo> {
            if index == 0 { Some(self.info) } else { None }
        }
    }

    #[test]
    fn network_interface_seam_reports_the_backend_state() {
        let mut vm = Vm::default();
        vm.set_net_backend(Box::new(MockNet {
            available: true,
            info: crate::net::InterfaceInfo {
                oper_status: crate::net::OperStatus::Up,
                kind: crate::net::IfaceKind::Ethernet,
                ipv4: [192, 168, 1, 50],
                subnet: [255, 255, 255, 0],
                gateway: [192, 168, 1, 1],
                dhcp_enabled: true,
            },
        }));
        let m = Module::new();
        let i0 = [Value::Int32(0)];

        assert_eq!(net_is_available(&mut vm, &m, &[]).unwrap(), Some(Value::Int32(1)));
        assert_eq!(net_iface_count(&mut vm, &m, &[]).unwrap(), Some(Value::Int32(1)));

        assert_eq!(net_iface_oper_status(&mut vm, &m, &i0).unwrap(), Some(Value::Int32(1)));
        assert_eq!(net_iface_type(&mut vm, &m, &i0).unwrap(), Some(Value::Int32(6)));

        assert_eq!(
            net_iface_ipv4(&mut vm, &m, &i0).unwrap(),
            Some(Value::Int32(i32::from_be_bytes([192, 168, 1, 50])))
        );
        assert_eq!(
            net_iface_subnet(&mut vm, &m, &i0).unwrap(),
            Some(Value::Int32(i32::from_be_bytes([255, 255, 255, 0])))
        );
        assert_eq!(
            net_iface_gateway(&mut vm, &m, &i0).unwrap(),
            Some(Value::Int32(i32::from_be_bytes([192, 168, 1, 1])))
        );

        assert_eq!(net_iface_flags(&mut vm, &m, &i0).unwrap(), Some(Value::Int32(1)));

        let i9 = [Value::Int32(9)];
        assert_eq!(net_iface_oper_status(&mut vm, &m, &i9).unwrap(), Some(Value::Int32(4)));
        assert_eq!(net_iface_type(&mut vm, &m, &i9).unwrap(), Some(Value::Int32(1)));
        assert_eq!(net_iface_ipv4(&mut vm, &m, &i9).unwrap(), Some(Value::Int32(0)));
    }

    #[test]
    fn network_interface_seam_without_a_backend_is_empty() {
        let mut vm = Vm::default();
        let m = Module::new();
        assert_eq!(net_is_available(&mut vm, &m, &[]).unwrap(), Some(Value::Int32(0)));
        assert_eq!(net_iface_count(&mut vm, &m, &[]).unwrap(), Some(Value::Int32(0)));
    }

    #[test]
    fn clock_intrinsics_set_and_report_the_wall_clock() {
        let mut vm = Vm::default();
        let m = Module::new();
        assert_eq!(clock_is_set(&mut vm, &m, &[]).unwrap(), Some(Value::Int32(0)));
        assert_eq!(datetime_now_ticks(&mut vm, &m, &[]).unwrap(), Some(Value::Int64(0)));

        let ticks = 637_000_000_000_000_000i64;
        assert_eq!(clock_set_ticks(&mut vm, &m, &[Value::Int64(ticks)]).unwrap(), None);
        assert_eq!(clock_is_set(&mut vm, &m, &[]).unwrap(), Some(Value::Int32(1)));
        assert_eq!(datetime_now_ticks(&mut vm, &m, &[]).unwrap(), Some(Value::Int64(ticks)));

        assert!(clock_set_ticks(&mut vm, &m, &[Value::Int32(5)]).is_err());
    }

    #[cfg(feature = "bcl")]
    #[test]
    fn hello_world_from_a_hand_built_assembly() {
        let mut module = Module::new();

        let write_line = module.add_intrinsic(
            0,
            console_write_line,
            crate::intrinsic_registry::intrinsic_id("console_write_line"),
            1,
        );
        let write_line_token = Token(0x0A00_0001);
        module.bind_token(0, write_line_token, write_line);

        let string_token = Token(0x7000_0001);
        let hello: Vec<u16> = "Hello, World".encode_utf16().collect();
        module.bind_string(0, string_token, &hello);

        let main = module.add_method_image(
            0,
            MethodBodyImage {
                max_stack: 8,
                init_locals: false,
                local_var_sig: None,
                code: vec![
                    Instruction::new(Opcode::Ldstr, Operand::Token(string_token)),
                    Instruction::new(Opcode::Call, Operand::Token(write_line_token)),
                    Instruction::simple(Opcode::Ret),
                ]
                .into_boxed_slice(),
                handlers: Box::new([]),
            },
            0,
        );

        let mut vm = Vm::new();
        let result = run(&module, &mut vm, main, Vec::new());

        assert_eq!(result, Ok(None));
        assert_eq!(vm.output_string(), "Hello, World\n");
    }

    #[test]
    fn write_line_of_null_is_a_blank_line() {
        let mut vm = Vm::new();
        assert_eq!(
            console_write_line(&mut vm, &Module::new(), &[Value::Null]),
            Ok(None)
        );
        assert_eq!(vm.output_string(), "\n");
    }

    #[test]
    fn write_line_of_a_non_string_traps() {
        let mut vm = Vm::new();
        assert_eq!(
            console_write_line(&mut vm, &Module::new(), &[Value::Int32(7)]),
            Err(Trap::TypeMismatch(Opcode::Call))
        );
    }

    /// `typeof(T).ToString()` must be the type's name, not the pointer the handle IS.
    ///
    ///
    /// The negative row is the whole reason this is keyed on the handle RESOLVING rather than on
    /// the value being a native int: an ordinary `IntPtr` still has to render as its number.
    #[test]
    fn a_type_handle_renders_as_its_name_and_a_plain_native_int_still_renders_as_a_number() {
        use crate::module::{ReflectType, asm_key};

        fn render(module: &Module, vm: &mut Vm, value: Value) -> String {
            match object_to_string(vm, module, &[value]) {
                Ok(Some(Value::Object(text))) => vm
                    .heap()
                    .as_string(text)
                    .map(|units| String::from_utf16_lossy(&units))
                    .unwrap_or_default(),
                other => panic!("unexpected object_to_string result: {other:?}"),
            }
        }

        let mut vm = Vm::new();
        let mut module = Module::new();
        let handle = asm_key(0, 0x0200_0007);
        module.bind_reflect_type(
            handle,
            ReflectType {
                namespace: String::from("Widgets"),
                full_name: String::from("Widgets.Gadget"),
                is_enum: false,
                is_value_type: false,
                is_interface: false,
                is_abstract: false,
                is_public: true,
                base_handle: 0,
                generic_definition: false,
                constructed_generic: false,
            },
        );

        assert_eq!(
            render(&module, &mut vm, Value::NativeInt(handle as i64)),
            "Widgets.Gadget",
            "a native int that IS a recorded type handle renders as the type"
        );
        let lazy_handle = asm_key(0, 0x0200_0009);
        module.bind_type_token(0, Token(0x0200_0009), 3);
        module.bind_type_full_name(3, String::from("System.Int32"));
        assert!(
            module.reflect_type(lazy_handle).is_none(),
            "the row is only meaningful while this handle has NO reflection record"
        );
        assert_eq!(
            render(&module, &mut vm, Value::NativeInt(lazy_handle as i64)),
            "System.Int32",
            "a handle with a type identity but no reflection record still renders as the type"
        );
        assert_eq!(
            render(&module, &mut vm, Value::NativeInt(4096)),
            "4096",
            "a native int that names no type is still a number"
        );
    }

    /// A boxed `bool`/`char` must display by its true kind, not the raw `Int32` the stack collapses
    /// both into -- the REPL / `WriteLine(object)` display bug (`1 == 1` showed "1" not "True",
    /// `(char)66` showed "66" not "B"). The kind is recorded per box-operand token by the loader;
    /// here we bind it directly and drive the same `object_to_string` the REPL's display uses.
    #[test]
    fn boxed_bool_and_char_display_by_kind_not_raw_int() {
        use crate::module::{BoxedPrimitive, asm_key};

        fn render(module: &Module, vm: &mut Vm, handle: u64, value: Value) -> String {
            let boxed = vm.heap_mut().alloc_boxed(handle, value);
            match object_to_string(vm, module, &[Value::Object(boxed)]) {
                Ok(Some(Value::Object(text))) => vm
                    .heap()
                    .as_string(text)
                    .map(|units| String::from_utf16_lossy(&units))
                    .unwrap_or_default(),
                other => panic!("unexpected object_to_string result: {other:?}"),
            }
        }

        let mut module = Module::new();
        let bool_token = Token(0x0100_0001);
        let char_token = Token(0x0100_0002);
        let int_token = Token(0x0100_0003);
        module.bind_box_primitive(0, bool_token, BoxedPrimitive::Boolean);
        module.bind_box_primitive(0, char_token, BoxedPrimitive::Char);

        let bool_handle = asm_key(0, bool_token.0);
        let char_handle = asm_key(0, char_token.0);
        let int_handle = asm_key(0, int_token.0);

        let mut vm = Vm::new();
        assert_eq!(render(&module, &mut vm, bool_handle, Value::Int32(1)), "True");
        assert_eq!(render(&module, &mut vm, bool_handle, Value::Int32(0)), "False");
        assert_eq!(render(&module, &mut vm, bool_handle, Value::Int32(2)), "True");
        assert_eq!(render(&module, &mut vm, char_handle, Value::Int32(66)), "B");
        assert_eq!(render(&module, &mut vm, int_handle, Value::Int32(5)), "5");
    }

    /// Encodes a `Decimal` value (`mantissa * 10^-scale`, mantissa <= 2^96-1) as the inline
    /// `Value::Struct` an operand arrives as: four field slots `lo, mid, hi, flags`.
    #[cfg(test)]
    fn dec_words(mantissa: u128, scale: u32, negative: bool) -> Vec<Value> {
        let flags = (scale << 16) | if negative { 0x8000_0000 } else { 0 };
        alloc::vec![Value::Struct(Box::new([
            Value::Int32(mantissa as u32 as i32),
            Value::Int32((mantissa >> 32) as u32 as i32),
            Value::Int32((mantissa >> 64) as u32 as i32),
            Value::Int32(flags as i32),
        ]))]
    }

    /// Decodes a result `Value::Struct` back into `(mantissa, scale, negative)` for assertions.
    #[cfg(test)]
    fn dec_parts(value: &Value) -> (u128, u32, bool) {
        let Value::Struct(fields) = value else {
            panic!("expected a Decimal struct, got {value:?}");
        };
        let word = |i: usize| match fields[i] {
            Value::Int32(v) => v as u32 as u128,
            _ => panic!("non-int field"),
        };
        let mant = word(0) | (word(1) << 32) | (word(2) << 64);
        let flags = match fields[3] {
            Value::Int32(v) => v as u32,
            _ => panic!("non-int flags"),
        };
        (mant, (flags >> 16) & 0xFF, flags & 0x8000_0000 != 0)
    }

    /// Builds the eight-argument vector for a two-operand decimal intrinsic.
    #[cfg(test)]
    fn two_args(a: (u128, u32, bool), b: (u128, u32, bool)) -> Vec<Value> {
        let mut args = Vec::new();
        args.extend(dec_words(a.0, a.1, a.2));
        args.extend(dec_words(b.0, b.1, b.2));
        args
    }

    #[cfg(feature = "csharp-1-and-2-rules")]
    #[test]
    fn csharp_1_and_2_decimal_zero_loses_its_sign_and_scale_only_in_the_second_edition() {
        let mut module = Module::new();
        let mut vm = Vm::new();
        let unit = (120, 2, false);
        let negative = (120, 2, true);
        let zero = (0, 0, false);
        let difference = two_args(unit, unit);
        let before = decimal_subtract(&mut vm, &module, &difference).unwrap().unwrap();
        assert_eq!(dec_parts(&before), (0, 2, false));

        module.set_csharp_1_and_2_rules(0, true);
        for (operation, left, right) in [
            (decimal_add as crate::module::IntrinsicFn, unit, negative),
            (decimal_subtract, unit, unit),
            (decimal_multiply, negative, zero),
            (decimal_divide, zero, negative),
            (decimal_remainder, negative, unit),
        ] {
            let result = operation(&mut vm, &module, &two_args(left, right)).unwrap().unwrap();
            assert_eq!(dec_parts(&result), zero);
        }
        let sum = decimal_add(&mut vm, &module, &two_args(unit, unit)).unwrap().unwrap();
        assert_eq!(dec_parts(&sum), (240, 2, false));
    }

    #[test]
    fn decimal_add_aligns_scales_exactly() {
        let mut vm = Vm::new();
        let r = decimal_add(&mut vm, &Module::new(), &two_args((1, 1, false), (2, 1, false)))
            .unwrap()
            .unwrap();
        assert_eq!(dec_parts(&r), (3, 1, false));
    }

    #[test]
    fn decimal_add_keeps_larger_scale() {
        let mut vm = Vm::new();
        let r = decimal_add(
            &mut vm,
            &Module::new(),
            &two_args((10000, 2, false), (1, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec_parts(&r), (10100, 2, false));
    }

    #[test]
    fn decimal_subtract_opposite_magnitudes() {
        let mut vm = Vm::new();
        let r = decimal_subtract(
            &mut vm,
            &Module::new(),
            &two_args((1, 0, false), (9, 1, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec_parts(&r), (1, 1, false));
    }

    #[test]
    fn decimal_multiply_adds_scales() {
        let mut vm = Vm::new();
        let r = decimal_multiply(
            &mut vm,
            &Module::new(),
            &two_args((15, 1, false), (2, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec_parts(&r), (30, 1, false));
        let r = decimal_multiply(
            &mut vm,
            &Module::new(),
            &two_args((12345678, 4, false), (1000, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec_parts(&r), (12_345_678_000, 4, false));
    }

    #[test]
    fn decimal_divide_full_precision_half_even() {
        let mut vm = Vm::new();
        let r = decimal_divide(
            &mut vm,
            &Module::new(),
            &two_args((1, 0, false), (3, 0, false)),
        )
        .unwrap()
        .unwrap();
        let (mant, scale, neg) = dec_parts(&r);
        assert_eq!((scale, neg), (28, false));
        assert_eq!(mant, 3_333_333_333_333_333_333_333_333_333u128);
        let r = decimal_divide(
            &mut vm,
            &Module::new(),
            &two_args((1, 0, false), (7, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec_parts(&r).0, 1_428_571_428_571_428_571_428_571_429u128);
        let r = decimal_divide(
            &mut vm,
            &Module::new(),
            &two_args((1, 0, false), (8, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec_parts(&r), (125, 3, false));
        let r = decimal_divide(
            &mut vm,
            &Module::new(),
            &two_args((6, 0, false), (2, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec_parts(&r), (3, 0, false));
    }

    #[test]
    fn decimal_remainder_keeps_dividend_sign() {
        let mut vm = Vm::new();
        let r = decimal_remainder(
            &mut vm,
            &Module::new(),
            &two_args((10, 0, false), (3, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec_parts(&r), (1, 0, false));
        let r = decimal_remainder(
            &mut vm,
            &Module::new(),
            &two_args((10, 0, true), (3, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dec_parts(&r), (1, 0, true));
    }

    #[test]
    fn decimal_compare_is_scale_independent() {
        let mut vm = Vm::new();
        let r = decimal_compare(
            &mut vm,
            &Module::new(),
            &two_args((250, 2, false), (25, 1, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(r, Value::Int32(0));
        let r = decimal_compare(
            &mut vm,
            &Module::new(),
            &two_args((5, 0, false), (3, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(r, Value::Int32(1));
        let r = decimal_compare(
            &mut vm,
            &Module::new(),
            &two_args((1, 0, true), (0, 0, false)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(r, Value::Int32(-1));
    }

    #[test]
    fn decimal_add_overflow_is_a_trap() {
        let mut vm = Vm::new();
        let max = (1u128 << 96) - 1;
        let r = decimal_add(
            &mut vm,
            &Module::new(),
            &two_args((max, 0, false), (1, 0, false)),
        );
        assert_eq!(r, Err(Trap::Overflow));
    }

    #[test]
    fn decimal_divide_by_zero_traps() {
        let mut vm = Vm::new();
        let r = decimal_divide(
            &mut vm,
            &Module::new(),
            &two_args((5, 0, false), (0, 0, false)),
        );
        assert_eq!(r, Err(Trap::DivideByZero));
    }

    /// A double converts to the decimal nearest its exact binary value (ECMA-334 2nd ed 13.2.1:
    /// "rounded to the nearest number after the 28th decimal place if required"), so 0.1 and 1/3
    /// keep every place up to the 28th, and a value with fewer places keeps its own.
    #[cfg(feature = "float")]
    #[test]
    fn decimal_from_double_is_the_nearest_decimal_to_its_exact_value() {
        let mut vm = Vm::new();
        let r = decimal_from_double(&mut vm, &Module::new(), &[Value::Float(0.1)])
            .unwrap()
            .unwrap();
        assert_eq!(dec_parts(&r), (1_000_000_000_000_000_055_511_151_231, 28, false));
        let r = decimal_from_double(&mut vm, &Module::new(), &[Value::Float(1.5)])
            .unwrap()
            .unwrap();
        assert_eq!(dec_parts(&r), (15, 1, false));
        let r = decimal_from_double(&mut vm, &Module::new(), &[Value::Float(1_000_000.0)])
            .unwrap()
            .unwrap();
        assert_eq!(dec_parts(&r), (1_000_000, 0, false));
        let r = decimal_from_double(&mut vm, &Module::new(), &[Value::Float(1.0 / 3.0)])
            .unwrap()
            .unwrap();
        assert_eq!(dec_parts(&r), (3_333_333_333_333_333_148_296_162_562, 28, false));
    }

    #[cfg(feature = "float")]
    #[test]
    fn decimal_to_double_round_trips_simple_values() {
        let mut vm = Vm::new();
        let r = decimal_to_double(&mut vm, &Module::new(), &dec_words(15, 1, false))
            .unwrap()
            .unwrap();
        assert_eq!(r, Value::Float(1.5));
    }
}

/// `System.Object.GetHashCode()`: the IDENTITY hash every reference type inherits.
///
/// Two references to one object answer the same value, two distinct objects almost always answer
/// different values, and the value does not change for the object's lifetime -- including across a
/// collection, which relocates every surviving object. See [`crate::object::Heap::identity_hash`]
/// for where it is stored and why the reference itself cannot be it.
///
/// # Why the base returning a constant was not merely slow
///
/// Every reference type that does not override this inherited `0`, so every hash bucket in every
/// `Hashtable` and `Dictionary` keyed by such a type was bucket zero. The lookups still ANSWERED
/// correctly, because `Equals` settles a collision -- which is exactly why nothing caught it -- but
/// a table of n keys did n comparisons per probe. A value type keeps its own override
/// ([`value_type_get_hash_code`] for the ones that declare none).
///
/// A null receiver cannot reach here through a `callvirt`, which null-checks first; the arm exists
/// because an intrinsic is reachable from the seam directly and answering 0 beats trapping.
pub fn object_get_hash_code(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let hash = match args.first() {
        Some(Value::Object(reference)) => vm.heap_mut().identity_hash(*reference),
        _ => 0,
    };
    Ok(Some(Value::Int32(hash)))
}

/// Hashes the fields compared by [`value_type_equals`]. The loader selects the managed
/// hash method for a structure that needs to call a field's virtual hash method.
pub fn value_type_get_hash_code(
    vm: &mut Vm,
    _module: &Module,
    args: &[Value],
) -> Result<Option<Value>, Trap> {
    let hash = match args.first() {
        Some(Value::Object(reference)) => match vm.heap().boxed_value(*reference) {
            Some(value) => struct_fields_hash(vm, &value),
            None => 0,
        },
        _ => 0,
    };
    Ok(Some(Value::Int32(hash)))
}

/// FNV-1a's offset basis, the start of every fold [`fnv_mix`] continues.
const FNV_OFFSET: u32 = 2_166_136_261;

/// Folds `part`'s four bytes into an FNV-1a `accumulator`: order-sensitive, cheap, and no table.
/// The field-wise value-type hash and the delegate hash share it.
fn fnv_mix(accumulator: u32, part: i32) -> u32 {
    const PRIME: u32 = 16_777_619;
    let mut hash = accumulator;
    for byte in (part as u32).to_le_bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// The field-wise hash behind [`value_type_get_hash_code`], mirroring [`struct_fields_equal`].
///
/// # A reference field contributes its IDENTITY hash, and that is why this takes the heap mutably
///
/// `struct_fields_equal` gives a non-string reference field identity semantics, so the hash has to
/// use the same notion of identity -- and the only stable one is the assigned identity hash, which
/// may not exist yet. Contributing the raw `ObjectRef` instead would be stable only until the next
/// collection, which compacts: a struct holding a reference would then hash differently before and
/// after a GC, breaking the one property `GetHashCode` exists to guarantee.
fn struct_fields_hash(vm: &mut Vm, value: &Value) -> i32 {
    match value {
        Value::Struct(fields) => {
            let mut hash = FNV_OFFSET;
            for field in fields.iter() {
                hash = fnv_mix(hash, struct_fields_hash(vm, field));
            }
            hash as i32
        }
        Value::Object(reference) => {
            let as_characters = vm.heap().as_string(*reference).map(|text| {
                let mut hash = FNV_OFFSET;
                for unit in text.iter() {
                    hash = fnv_mix(hash, i32::from(*unit));
                }
                hash as i32
            });
            match as_characters {
                Some(hash) => hash,
                None => vm.heap_mut().identity_hash(*reference),
            }
        }
        Value::Null => 0,
        Value::Int32(number) => *number,
        Value::Int64(number) => (*number as u64 ^ (*number as u64 >> 32)) as i32,
        // By its bits, but for the numbers that are equal with different ones: both zeros, and every NaN.
        #[cfg(feature = "float")]
        Value::Float(number) => {
            let bits = if number.is_nan() { f64::NAN.to_bits() } else { (*number + 0.0).to_bits() };
            (bits ^ (bits >> 32)) as i32
        }
        #[cfg(feature = "float")]
        Value::Single(number) => if number.is_nan() { f32::NAN.to_bits() as i32 } else { (*number + 0.0).to_bits() as i32 },
        other => {
            let _ = other;
            0
        }
    }
}
