//! MIR instructions and the operators they use.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::function::ValueId;
use crate::types::{MirType, TypeHandle};

/// A binary arithmetic or bitwise operator. Both operands and the result share
/// one [`MirType`]; where signedness matters it is part of the operator (the two
/// shift-right forms), following the CLI's stack typing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BinOp {
    /// Two's-complement addition.
    Add,
    /// Two's-complement subtraction.
    Sub,
    /// Two's-complement multiplication, keeping the low bits.
    Mul,
    /// Bitwise AND.
    And,
    /// Bitwise OR.
    Or,
    /// Bitwise exclusive OR.
    Xor,
    /// Shift left.
    Shl,
    /// Arithmetic (sign-propagating) shift right.
    ShrSigned,
    /// Logical (zero-filling) shift right.
    ShrUnsigned,
    /// Signed truncating division (the CLI's `div`). Division by zero / overflow are the
    /// hardware's (a target without a divide instruction lowers it to a soft routine).
    DivSigned,
    /// Unsigned division (the CLI's `div.un`).
    DivUnsigned,
    /// Signed remainder (the CLI's `rem`), with the sign of the dividend.
    RemSigned,
    /// Unsigned remainder (the CLI's `rem.un`).
    RemUnsigned,
}

/// An integer comparison operator. The result is an `int32` equal to 1 when the
/// comparison holds and 0 otherwise, matching the CLI's comparison instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CmpOp {
    /// Equal.
    Eq,
    /// Not equal.
    Ne,
    /// Signed less-than.
    SignedLt,
    /// Signed less-than-or-equal.
    SignedLe,
    /// Signed greater-than.
    SignedGt,
    /// Signed greater-than-or-equal.
    SignedGe,
    /// Unsigned less-than.
    UnsignedLt,
    /// Unsigned less-than-or-equal.
    UnsignedLe,
    /// Unsigned greater-than.
    UnsignedGt,
    /// Unsigned greater-than-or-equal.
    UnsignedGe,
}

/// A conversion between the stack's value types: the CLI's narrowings and widenings, the
/// conversions between integers and floats, and the one-word retypes.
///
/// Every conversion from a float to an integer truncates toward zero and saturates: a NaN gives 0,
/// and a value below or above the target's range gives the target's minimum or maximum. A narrowing
/// from a float (`conv.i1`, `conv.u1`, `conv.i2`, `conv.u2`) first saturates to `int32` and then
/// keeps the low bits, so `(byte)1e10` is 255 and `(short)70000.5` is 4464.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConvKind {
    /// Sign-extend the low 8 bits (`conv.i1`).
    SignExtend8,
    /// Zero-extend the low 8 bits (`conv.u1`).
    ZeroExtend8,
    /// Sign-extend the low 16 bits (`conv.i2`).
    SignExtend16,
    /// Zero-extend the low 16 bits (`conv.u2`).
    ZeroExtend16,
    /// Truncate a 32-bit float toward zero to a signed `int32`, saturating (`conv.i4` from an `R4`).
    /// ARM `__aeabi_f2iz`, or an inline routine in an image with no linker; wasm
    /// `i32.trunc_sat_f32_s`.
    ///
    /// This is also the first step of every sub-word narrowing from a 32-bit float.
    Float32ToInt,
    /// Convert a signed `int32` to a 32-bit float (`conv.r4` from an integer), exact for
    /// magnitudes below 2^24. The soft form on a no-FPU target.
    IntToFloat32,
    /// Truncate a 64-bit float toward zero to a signed `int32`, saturating (`conv.i4` from an `R8`).
    /// ARM `__aeabi_d2iz`; wasm `i32.trunc_sat_f64_s`.
    ///
    /// This is also the first step of every sub-word narrowing from a 64-bit float.
    Float64ToInt,
    /// Truncate a 32-bit float toward zero to an unsigned `int32`, saturating (`conv.u4` from an
    /// `R4`): a NaN or any value below 0 gives 0, and a value of 2^32 or more gives
    /// `uint.MaxValue`. ARM `__aeabi_f2uiz`; RISC-V `__fixunssfsi`; wasm `i32.trunc_sat_f32_u`.
    ///
    /// A distinct conversion from [`ConvKind::Float32ToInt`], since a signed one cannot reach the
    /// upper half of the unsigned range.
    Float32ToUInt,
    /// Truncate a 64-bit float toward zero to an unsigned `int32`, saturating (`conv.u4` from an
    /// `R8`), as [`ConvKind::Float32ToUInt`] does. ARM `__aeabi_d2uiz`; RISC-V `__fixunsdfsi`; wasm
    /// `i32.trunc_sat_f64_u`.
    Float64ToUInt,
    /// Truncate a 32-bit float toward zero to a signed `int64` (`conv.i8` from an `R4`).
    /// ARM `__aeabi_f2lz`; wasm `i64.trunc_f32_s`.
    Float32ToLong,
    /// Truncate a 32-bit float toward zero to an UNSIGNED `int64` (`conv.u8` from an `R4`).
    /// ARM `__aeabi_f2ulz`; wasm `i64.trunc_f32_u`. See [`ConvKind::Float64ToULong`] for why the
    /// unsigned form cannot be the signed one reinterpreted.
    Float32ToULong,
    /// Truncate a 64-bit float toward zero to a signed `int64` (`conv.i8` from an `R8`).
    /// ARM `__aeabi_d2lz`; wasm `i64.trunc_f64_s`.
    Float64ToLong,
    /// Truncate a 64-bit float toward zero to an unsigned `int64` (`conv.u8` from an `R8`).
    /// ARM `__aeabi_d2ulz`; wasm `i64.trunc_f64_u`.
    ///
    /// A distinct conversion from [`ConvKind::Float64ToLong`], not that one's result reinterpreted.
    /// ECMA-335 III.3.27 defines `conv.u8` as a conversion to *unsigned* int64 truncating toward
    /// zero, so the target's range reaches `2^64` and every answer below it is specified --
    /// including the whole half above `2^63`, which a signed conversion cannot represent at all.
    ///
    /// NaN and the infinities are the exception the same clause names: the result is unspecified
    /// when the value does not fit the target or is a NaN. There it saturates, as every conversion
    /// from a float to an integer does (see [`ConvKind`]).
    Float64ToULong,
    /// Convert a signed `int32` to a 64-bit float (`conv.r8` from an int32 -- e.g. `double d = intVar`).
    /// The no-FPU ARM form is the `__aeabi_i2d` soft helper; wasm has `f64.convert_i32_s`.
    IntToFloat64,
    /// Convert a signed `int64` to a 64-bit float (`conv.r8` from an int64). ARM `__aeabi_l2d`; wasm
    /// `f64.convert_i64_s`.
    LongToFloat64,
    /// Widen a 32-bit float to a 64-bit float (`conv.r8` from an R4 -- `double d = floatVar`). ARM
    /// `__aeabi_f2d`; wasm `f64.promote_f32`.
    Float32ToFloat64,
    /// Narrow a 64-bit float to a 32-bit float (`conv.r4` from an R8 -- `float f = doubleVar`). ARM
    /// `__aeabi_d2f`; wasm `f32.demote_f64`.
    Float64ToFloat32,
    /// Convert a signed `int64` to a 32-bit float (`conv.r4` from an int64). ARM `__aeabi_l2f`; wasm
    /// `f32.convert_i64_s`.
    LongToFloat32,
    /// Convert an UNSIGNED `int32` to a 64-bit float (`conv.r.un` from a uint). ARM `__aeabi_ui2d`;
    /// wasm `f64.convert_i32_u`.
    UIntToFloat64,
    /// Convert an UNSIGNED `int64` to a 64-bit float (`conv.r.un` from a ulong). ARM `__aeabi_ul2d`;
    /// wasm `f64.convert_i64_u`.
    ULongToFloat64,
    /// Reinterpret an `int32` as an `ObjectRef` -- a no-op at the machine level (both are one word), a
    /// pure retype so a computed integer can stand in for a reference. `isinst` uses it to fold a
    /// branchless `matched ? object : null` mask (an `int32`) into the reference result.
    IntToRef,
    /// Reinterpret an `ObjectRef` as an `int32` -- the inverse no-op of [`ConvKind::IntToRef`], so a
    /// reference can enter integer (bitmask) arithmetic. `isinst` masks the object pointer this way.
    RefToInt,
    /// Produce a NATIVE INT from any one-word value -- `conv.i`/`conv.u`, and the implicit
    /// conversion when a reference or byref is assigned to an unmanaged pointer.
    ///
    /// A no-op at the machine level on a 32-bit target, but NOT at the type level, and the type is
    /// the whole content: from a reference or managed pointer this is the instruction at which the
    /// collector stops tracking the word. It exists apart from [`ConvKind::RefToInt`] because that
    /// one yields `int32` for bitmask arithmetic, whereas a pointer is a `NativeInt`.
    ///
    /// On a 64-bit target the two sources part company -- a reference would still be a move while an
    /// `int32` would need extending -- so a port must split this, not widen it.
    ToNativeInt,
}

impl ConvKind {
    /// The [`MirType`] this conversion produces: `F32` for the int-to-float case, `int64` for the
    /// float-to-long cases, `int32` for the narrowing/extending and float-to-int cases.
    #[must_use]
    pub fn result_type(self) -> MirType {
        match self {
            ConvKind::IntToFloat32
            | ConvKind::Float64ToFloat32
            | ConvKind::LongToFloat32 => MirType::F32,
            ConvKind::IntToFloat64
            | ConvKind::LongToFloat64
            | ConvKind::Float32ToFloat64
            | ConvKind::UIntToFloat64
            | ConvKind::ULongToFloat64 => MirType::F64,
            ConvKind::Float32ToLong
            | ConvKind::Float64ToLong
            | ConvKind::Float32ToULong
            | ConvKind::Float64ToULong => MirType::I64,
            ConvKind::IntToRef => MirType::ObjectRef,
            ConvKind::ToNativeInt => MirType::NativeInt,
            ConvKind::SignExtend8
            | ConvKind::ZeroExtend8
            | ConvKind::SignExtend16
            | ConvKind::ZeroExtend16
            | ConvKind::Float32ToInt
            | ConvKind::Float64ToInt
            | ConvKind::Float32ToUInt
            | ConvKind::Float64ToUInt
            | ConvKind::RefToInt => MirType::I32,
        }
    }
}

/// A Python binary operator for [`PyOp::Binop`] -- the abstract `PyNumber_*` operations.
/// The runtime-support entry resolves the operand types, reflected forms (`__radd__`), and
/// in-place variants; the operator selects which protocol slot it consults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PyBinOp {
    /// `+` (`__add__`).
    Add,
    /// `-` (`__sub__`).
    Sub,
    /// `*` (`__mul__`).
    Mul,
    /// `/` (`__truediv__`).
    TrueDiv,
    /// `//` (`__floordiv__`).
    FloorDiv,
    /// `%` (`__mod__`).
    Mod,
    /// `**` (`__pow__`).
    Pow,
    /// `<<` (`__lshift__`).
    LShift,
    /// `>>` (`__rshift__`).
    RShift,
    /// `&` (`__and__`).
    And,
    /// `|` (`__or__`).
    Or,
    /// `^` (`__xor__`).
    Xor,
    /// `@` (`__matmul__`, PEP 465).
    MatMul,
}

/// A Python rich-comparison or identity operator for [`PyOp::Compare`]. The result reduces a
/// Python bool to a branchable `int32` 0 or 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PyCmpOp {
    /// `<` (`__lt__`).
    Lt,
    /// `<=` (`__le__`).
    Le,
    /// `==` (`__eq__`).
    Eq,
    /// `!=` (`__ne__`).
    Ne,
    /// `>` (`__gt__`).
    Gt,
    /// `>=` (`__ge__`).
    Ge,
    /// `is` -- object identity.
    Is,
    /// `is not` -- object non-identity.
    IsNot,
}

/// A dynamic-object operation for [`Inst::PyIntrinsic`] -- one entry of Python's abstract
/// object protocol (CPython's `PyObject_*`/`PyNumber_*`/`tp_*` layer). Each names a single
/// Python runtime-support entry point the backend calls. The op set follows the official Python
/// data-model reference; an un-wired op rejects in codegen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PyOp {
    /// Attribute load `obj.name`. `args = [receiver]`; `name` is the attribute's index into the
    /// module's name table (the per-module name-table-index ABI), and the inst's `cache` is the
    /// inline-cache slot -- so this lowers to `py_getattr(receiver, name_id, cache_slot)`.
    Getattr {
        /// The attribute name, as an index into the module's name table.
        name: u32,
    },
    /// Attribute store `obj.name = value` -- `args = [obj, name, value]`. Side-effecting.
    Setattr,
    /// A binary operator `a <op> b` -- `args = [a, b]`, the operator in the payload.
    Binop(PyBinOp),
    /// A call `f(*args)` -- `args[0]` is the callable, `args[1..]` the positional arguments.
    Call,
    /// Subscript load `obj[key]` -- `args = [obj, key]`.
    Getitem,
    /// Subscript store `obj[key] = value` -- `args = [obj, key, value]`. Side-effecting.
    Setitem,
    /// `iter(obj)` -- get an iterator. `args = [obj]`.
    Iter,
    /// `next(it)` -- advance an iterator. `args = [it]`.
    Next,
    /// `len(obj)` -- the result is a `PyValue` (the Python `int` length, per the locked
    /// `py_len(x) -> PyValue` ABI; the frontend unboxes it where a raw `int32` is wanted). `args =
    /// [obj]`.
    Len,
    /// Truthiness `bool(obj)` for a condition -- the result is an `int32` 0 or 1. `args = [obj]`.
    Truthy,
    /// A rich comparison `a <cmp> b` -- the result is an `int32` 0 or 1. `args = [a, b]`.
    Compare(PyCmpOp),
    /// Membership `x in obj` -- the result is an `int32` 0 or 1. `args = [x, obj]`.
    Contains,
    /// `__enter__` of a `with` context manager -- `args = [obj]`.
    Enter,
    /// `__exit__` of a `with` context manager -- `args = [obj, exc_type, exc_value, traceback]`.
    /// Side-effecting (its bool result governs exception suppression in the runtime, not the slot).
    Exit,
    /// Module import `import name` -- `args = [name]`, the name an interned-string `PyValue`.
    Import,
}

impl PyOp {
    /// The [`MirType`] this operation's result must have, or `None` when the operation is
    /// side-effecting and its result is an ignored placeholder (like [`Inst::Store`]). The
    /// C-bool-result ops (`Truthy`/`Compare`/`Contains`, consumed by a branch) yield `int32`; the
    /// rest yield a `PyValue` (`Len` returns the Python `int` length object, not a raw `int32`).
    #[must_use]
    pub fn result_type(self) -> Option<MirType> {
        match self {
            PyOp::Truthy | PyOp::Compare(_) | PyOp::Contains => Some(MirType::I32),
            PyOp::Setattr | PyOp::Setitem | PyOp::Exit => None,
            PyOp::Getattr { .. }
            | PyOp::Binop(_)
            | PyOp::Call
            | PyOp::Getitem
            | PyOp::Iter
            | PyOp::Next
            | PyOp::Len
            | PyOp::Enter
            | PyOp::Import => Some(MirType::PyValue),
        }
    }
}

/// One MIR instruction: an operation defining a single typed result value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inst {
    /// An integer constant of an integer [`MirType`] (`i32`, `i64`, or native).
    ConstInt {
        /// The integer type of the constant.
        ty: MirType,
        /// The value, interpreted at `ty`'s width.
        value: i64,
    },
    /// `lhs op rhs`, where the operands and the result all share one type.
    Binary {
        /// The operator.
        op: BinOp,
        /// The left operand.
        lhs: ValueId,
        /// The right operand.
        rhs: ValueId,
    },
    /// `lhs cmp rhs`, producing an `int32` of 0 or 1.
    Compare {
        /// The comparison operator.
        op: CmpOp,
        /// The left operand.
        lhs: ValueId,
        /// The right operand.
        rhs: ValueId,
    },
    /// Converts `value` to a narrower integer width and back to `int32`, signed or
    /// unsigned per `kind` -- the CLI's sub-word `conv.*`. The result is `int32`.
    Convert {
        /// The value to convert.
        value: ValueId,
        /// The width and signedness of the conversion.
        kind: ConvKind,
    },
    /// Widens a 32-bit integer to `int64`, sign- or zero-extended per `signed` (the CLI's
    /// `conv.i8`/`conv.u8` from an `int32`). The result is `int64`.
    Widen {
        /// The 32-bit value to widen.
        value: ValueId,
        /// Sign-extend (`conv.i8`) when true, zero-extend (`conv.u8`) when false.
        signed: bool,
    },
    /// Truncates an `int64` to its low 32 bits (the CLI's `conv.i4`/`conv.u4` from an
    /// `int64`). The result is `int32`.
    Truncate {
        /// The 64-bit value to truncate.
        value: ValueId,
    },
    /// A direct call to another function of the program (named by index), passing
    /// `args` and producing the callee's return value.
    Call {
        /// The index of the called function within the program.
        callee: u32,
        /// The argument values, in order (placed in the ABI's argument registers).
        args: Vec<ValueId>,
    },
    /// A virtual call dispatched through the receiver's vtable. `args[0]` is the receiver, whose
    /// `obj-4` TypeDesc anchors the vtable; the target is `[TypeDesc - 4 - slot*4]` (laid out by the
    /// backend's vtable emission). Produces the callee's return value, like [`Inst::Call`], and is a
    /// safepoint (the call may collect).
    CallVirtual {
        /// The called method's vtable slot.
        slot: u32,
        /// The type that declares the called method, when the call site names it. A link keeps the
        /// slot's method only in descriptors of that type and of the types deriving from it, since
        /// no other receiver can reach this call. `None` when the site cannot name the type; the
        /// slot is then kept in every descriptor that has it.
        declaring_type: Option<TypeHandle>,
        /// The argument values, in order; `args[0]` is the receiver (`this`).
        args: Vec<ValueId>,
        /// Whether the callee returns a value (false for a `void` method). A signature-checked
        /// target (wasm `call_indirect`) needs the exact result arity; an untyped `blx` ignores it.
        returns_value: bool,
    },
    /// A `callvirt` on an INTERFACE method, dispatched through the receiver's interface table. The
    /// implementation is found by matching `tag` (the interface-method identity) in the receiver
    /// type's itable, which the backend lays after the TypeDesc.
    CallInterface {
        /// The called interface method's identity tag (`resolver::interface_method_tag`).
        tag: u32,
        /// The argument values, in order; `args[0]` is the receiver (`this`).
        args: Vec<ValueId>,
        /// Whether the callee returns a value (false for a `void` method); see [`Inst::CallVirtual`].
        returns_value: bool,
    },
    /// The ADDRESS of a function of the program (a code pointer), named by index -- the CIL `ldftn`,
    /// the substrate for delegates and callbacks. The result is an `i32` raw address (the target's
    /// entry, with the Thumb bit on ARM so it can be `blx`ed). In an object the backend emits it as an
    /// absolute relocation to the function's symbol; the linker fills the real address.
    FuncAddr {
        /// The index of the referenced function within the program.
        func: u32,
    },
    /// The virtual function pointer for a `ldvirtftn` -- like [`Inst::FuncAddr`], but the target is
    /// resolved through the object's vtable at run time (the slot's entry off its `obj-4` TypeDesc, as
    /// [`Inst::CallVirtual`] dispatches), so a delegate created from a virtual method binds the override
    /// for the object's RUNTIME type. The result is the same `i32` code pointer `FuncAddr` yields (the
    /// Thumb bit set on ARM), consumed by a delegate's method field or an [`Inst::CallIndirect`].
    VirtualFuncAddr {
        /// The object whose runtime-type vtable resolves the pointer (`ldvirtftn` pops it).
        object: ValueId,
        /// The method's vtable slot.
        slot: u32,
        /// The type that declares the method; see [`Inst::CallVirtual`].
        declaring_type: Option<TypeHandle>,
    },
    /// The function pointer for a `ldvirtftn` on an INTERFACE method -- [`Inst::VirtualFuncAddr`]'s
    /// twin for a method with no vtable slot: the implementation is found by matching `tag` in the
    /// object's itable, as [`Inst::CallInterface`] dispatches, so a delegate created from an interface
    /// method binds the receiver's implementation. The result is the same `i32` code pointer.
    InterfaceFuncAddr {
        /// The object whose runtime type's itable resolves the pointer (`ldvirtftn` pops it).
        object: ValueId,
        /// The interface method's identity tag; see [`Inst::CallInterface`].
        tag: u32,
    },
    /// An INDIRECT call through a code pointer in `target` (the CIL `calli`, and the engine of a
    /// delegate's `Invoke`): passes `args` in the ABI's argument registers and calls `target`.
    /// Produces the callee's return value, like [`Inst::Call`], and is a safepoint.
    CallIndirect {
        /// The code pointer to call (e.g. from [`Inst::FuncAddr`] or a delegate's method field).
        target: ValueId,
        /// The argument values, in order (placed in the ABI's argument registers).
        args: Vec<ValueId>,
        /// Whether the callee returns a value (false for a `void` target); see [`Inst::CallVirtual`].
        returns_value: bool,
    },
    /// A call to an EXTERNAL native symbol named by `symbol` -- a `u32` index into the module's
    /// extern-symbol table (`__aeabi_fadd`, a `[DllImport]` entry point, a `py_*` helper). The
    /// substrate for soft-float helpers, P/Invoke, and the GC/Python support entries. `args` pass in
    /// the platform C ABI (ARM AAPCS, so an `f64` rides `r0:r1`); the result is the call's return
    /// value (typed by the producing op). The backend lowers it to a call plus an `R_<arch>_CALL_PLT`
    /// relocation the linker resolves (e.g. against `libgcc.a`). A safepoint. Marshaling (by-ref
    /// structs, varargs, callbacks) layers on top later.
    CallNative {
        /// The index of the external symbol in the module's extern-symbol table.
        symbol: u32,
        /// The argument values, in order (placed in the C ABI's argument registers).
        args: Vec<ValueId>,
    },
    /// A P/Invoke call to an unmanaged `[DllImport]` function -- the CIL `call` of an external method.
    /// Carries the import symbol name; a pre-pass interns it into the module's extern table and rewrites
    /// this to a [`Inst::CallNative`] (the same C-ABI boundary the own-linker resolves). Blittable
    /// arguments pass directly; non-blittable marshaling (strings, by-ref, structs) layers on later.
    PInvoke {
        /// The unmanaged import symbol (the `DllImport` entry point name).
        import: Box<str>,
        /// The argument values, in order (the C ABI's argument registers).
        args: Vec<ValueId>,
    },
    /// Invokes a single-cast delegate -- the CIL `Delegate::Invoke`. Loads the delegate's `_methodPtr`
    /// (offset 4) and calls it indirectly, passing the delegate's `_target` (offset 0) as the implicit
    /// first argument WHEN it is non-null (an instance-method delegate) and omitting it when null (a
    /// static-method delegate); the dispatch branches on `_target` at run time. A safepoint; the result
    /// is the call's return value. (Multicast -- iterating an invocation list -- layers on top later.)
    InvokeDelegate {
        /// The delegate object (`_target` at offset 0, `_methodPtr` at offset 4).
        delegate: ValueId,
        /// The explicit arguments (Invoke's signature params), in order.
        args: Vec<ValueId>,
        /// Whether `Invoke` returns a value (false for an `Action`-style void delegate); see
        /// [`Inst::CallVirtual`].
        returns_value: bool,
    },
    /// Raises NullReferenceException when the object reference `object` is null -- the test a
    /// `callvirt` makes of its receiver before the method runs (ECMA-335 III.4.2). The raise is the
    /// function's inline-check stub, the one a field access through null takes: the exception's tag
    /// stored, then a return, as a throw with no handler of this function's own leaves. So it is laid
    /// only where no catch or finally of the function can be reached; inside a protected try the front
    /// end hoists a check that routes there instead. A side effect; the result is a placeholder.
    NullCheck {
        /// The object reference tested.
        object: ValueId,
    },
    /// A `castclass` base-pointer chain scan: walks `args[0]` (the object's TypeDesc address) up the
    /// base_ptr@12 chain looking for `args[1]` (the target type's TypeDesc address). The result is 1 if
    /// the target is found (the cast holds) or 0 if the chain ends first; the front end feeds it into the
    /// cast's trap leader (a 0 raises InvalidCastException). Exact -- no FNV-collision risk a tag compare
    /// would carry, and O(depth) rather than O(subtype count) at the call site.
    CastClassScan {
        /// `[object_typedesc, target_typedesc]` -- the scan's start descriptor and the sought ancestor.
        args: Vec<ValueId>,
    },
    /// An INTERFACE type test: scans `descriptor`'s itable for `tag`, one of the interface's method
    /// tags. The result is 1 if the entry is present (the object's type implements the interface) or 0
    /// if it is not, which is what a `castclass`/`isinst` to an interface needs.
    ///
    /// A SEPARATE instruction from [`Inst::CastClassScan`] because implementing an interface is not
    /// being a subtype: the `base_ptr@12` chain that scan walks carries CLASSES only, so a cast to an
    /// interface can never be answered by it -- and the alternative, comparing the descriptor against
    /// every in-program implementer, makes the emitted code grow with the implementer count and
    /// overflows a literal-pool reach on a broad interface. The itable is already emitted, already keyed
    /// by a name-derived tag, and O(1) in code size.
    ///
    /// ONE TAG IS ENOUGH, and that is what makes this cheap: a type's itable carries an entry for every
    /// interface method it implements, so any single method of the interface answers for the whole
    /// interface. A MARKER interface (no methods) has no tag to test and the front end must decline
    /// rather than emit this.
    InterfaceHasTag {
        /// The object's TypeDesc address (from [`Inst::LoadTypeDesc`]; 0 for a null reference, which
        /// answers 0).
        descriptor: ValueId,
        /// The sought interface-method tag, derived from the interface's name and one of its methods --
        /// the same derivation [`Inst::CallInterface`] uses, so the two agree by construction.
        tag: u32,
    },
    /// [`Inst::InterfaceHasTag`] for an interface named by an array's descriptor rather than by the
    /// code: scans `descriptor`'s itable for the tag in `array_descriptor`'s `cast_class@20` word. The
    /// result is 1 if the entry is present and 0 if it is not.
    ///
    /// A store into an array of references needs this form because the type it must satisfy is the
    /// array's run-time element type: `object[] o = new IFoo[1]; o[0] = x` names no `IFoo` where it
    /// stores. An array whose element is not an interface holds 0 in that word, and no itable holds a
    /// tag of 0, so the answer for one is 0.
    InterfaceHasArrayElementTag {
        /// The value's TypeDesc address (from [`Inst::LoadTypeDesc`]; 0 for a null reference, which
        /// answers 0).
        descriptor: ValueId,
        /// The array's TypeDesc address (from [`Inst::LoadTypeDesc`]).
        array_descriptor: ValueId,
    },
    /// Tests the remaining assignment conversions for a reference array store after the
    /// class hierarchy check. An interface can be implemented by the value. An array
    /// value can also have elements compatible with the destination's component type
    /// (ECMA-335 6th ed III.4.27, I.8.7.1).
    ArrayStoreTypeTest {
        /// The descriptor of the value being stored.
        descriptor: ValueId,
        /// The descriptor of the array receiving the value.
        array_descriptor: ValueId,
    },
    /// The word at byte `offset` of a type descriptor. An array cast reads a descriptor's words before
    /// it knows an object is there, and a null object's descriptor is 0, so reading through 0 does not
    /// fault on any target, including one where address 0 does not read. What it answers there is
    /// unspecified.
    DescriptorWord {
        /// The TypeDesc address (from [`Inst::LoadTypeDesc`]; 0 for a null reference).
        descriptor: ValueId,
        /// The word's byte offset in the descriptor.
        offset: u32,
    },
    /// The TYPE NAME string of `descriptor`'s type, as a `System.String` reference -- what
    /// `Object.ToString()` returns for a type that does not override it. 0 (null) when the build laid
    /// no name for that type, which is every build with the name knob off.
    ///
    /// Reads the NAME word the descriptor carries after its itable, at
    /// `desc + 16 + nrefs * 4 + 4 + 8 * itable_count` -- the same arithmetic
    /// [`Inst::CallInterface`] already does to find the itable, plus one step past it. Nothing in the
    /// descriptor moves to make room, which is why an existing consumer is unaffected.
    ///
    /// THE NAME TRAVELS WITH THE TYPE, and that is the whole reason it lives in the descriptor rather
    /// than in a per-assembly table. `Object.ToString()` is answered for the receiver's RUNTIME type,
    /// which routinely comes from another assembly; a cascade over the compiling assembly's types --
    /// the shape a `castclass` uses -- structurally cannot answer for a type it never saw. This is the
    /// same argument that made [`Inst::InterfaceHasTag`] read the itable instead of comparing against
    /// every implementer.
    TypeName {
        /// The object's TypeDesc address (from [`Inst::LoadTypeDesc`]; 0 for a null reference, which
        /// answers null rather than dereferencing).
        descriptor: ValueId,
    },
    /// The `System.Type` object of `descriptor`'s type, as a reference -- what `typeof(T)` and
    /// `Object.GetType()` answer. 0 (null) for a 0 descriptor.
    ///
    /// Every descriptor carries its own read-only `Type` object, laid right after the NAME word that
    /// [`Inst::TypeName`] reads: a header word naming `System.Type`'s descriptor, then one payload word
    /// holding this descriptor's address relative to the object. So this walks to the name word by the
    /// same arithmetic -- `desc + 16 + nrefs * 4` to the itable for a class, the fixed array offset for an
    /// array, `+ 4 + 8 * count` past it -- and answers the address 8 bytes on, where the object's
    /// payload starts (its header is at `object - 4`, as every object's is).
    ///
    /// ONE OBJECT PER TYPE where the descriptor is canonical per type -- a class, a struct, a constructed
    /// generic type -- so `typeof(T) == typeof(T)` and `a.GetType() == typeof(T)` stay pointer compares:
    /// there is one `System.Type` object for any given type (ECMA-334 4th ed, 14.5.11), and two objects
    /// of identical run-time types answer `Type`s that `ReferenceEquals` (ECMA-335 4th ed, IV.5.3, the
    /// library XML's `System.Object.GetType`). An ARRAY's descriptor
    /// is laid by each assembly that allocates it, so it is not canonical, and the backend never answers
    /// an array's `Type` (its `GetType()` traps). A virtual call on the object dispatches through
    /// `System.Type`'s vtable like any object's. A descriptor is not an object itself -- its word before
    /// is a vtable slot, not a header -- which is why it cannot be the `Type`.
    TypeObject {
        /// The TypeDesc address (from [`Inst::LoadTypeDesc`] or [`Inst::TypeDescAddr`]; 0 answers null).
        descriptor: ValueId,
    },
    /// A dynamic-object operation from Python's abstract object protocol -- the `op`-selected
    /// operation over `args` (receiver-first). Lowers to a call into the Python runtime-support
    /// library at a backend-threaded entry point (the [`Inst::Alloc`]/`lamella_gc_alloc` pattern),
    /// so it is a SAFEPOINT: the support entry may run arbitrary Python that allocates and collects.
    /// `cache` is the inline-cache SLOT index the frontend assigned (the runtime sizes the table by
    /// the code object's cache_count, so slot 0 is valid -- not "no cache"); the backend passes it to
    /// the entry, which reads/writes that RAM cache slot. The result type is `op.result_type()` (a
    /// `PyValue`, a scalar `int32`, or an ignored placeholder for a side-effecting op). Emitted by the
    /// Python frontend; the C# lowering never emits one.
    PyIntrinsic {
        /// Which abstract-object operation this performs.
        op: PyOp,
        /// The operand values, receiver-first, with op-specific arity.
        args: Vec<ValueId>,
        /// The inline-cache slot index (sized by cache_count; slot 0 is valid, not "no cache").
        cache: u32,
    },
    /// Stores `value` to the memory address held in `address` -- the memory-mapped-I/O write
    /// primitive. The write is a side effect; the instruction's own result value is a placeholder
    /// that callers ignore.
    Store {
        /// The value holding the destination address.
        address: ValueId,
        /// The value to write there.
        value: ValueId,
        /// The width in bytes of the store: 1 (`stind.i1` -> `strb`), 2 (`stind.i2` -> `strh`), or
        /// 4 (`stind.i4` -> `str`). The low bits of `value` are written; the rest are ignored.
        width: u32,
    },
    /// Loads the value at the memory address held in `address` -- the memory-mapped-I/O read
    /// primitive. The instruction's result is the loaded value, a sub-word load sign- or
    /// zero-extended to 32 bits.
    Load {
        /// The value holding the source address.
        address: ValueId,
        /// The width in bytes of the load: 1 (`ldind.i1`/`u1`), 2 (`ldind.i2`/`u2`), or 4
        /// (`ldind.i4`/`u4`).
        width: u32,
        /// Whether a sub-word load is sign-extended (`ldind.i1`/`i2` -> `ldrsb`/`ldrsh`) or
        /// zero-extended (`ldind.u1`/`u2` -> `ldrb`/`ldrh`). Ignored at word width.
        signed: bool,
    },
    /// Copies `size` bytes from `src` to `dst` -- the CLI's `cpblk` (a raw block copy / `memcpy`). A
    /// side effect; the instruction's result is a placeholder callers ignore.
    CopyBlock {
        /// The destination address.
        dst: ValueId,
        /// The source address.
        src: ValueId,
        /// The number of bytes to copy.
        size: ValueId,
    },
    /// Fills `size` bytes at `dst` with the low byte of `value` -- the CLI's `initblk` (a raw block
    /// fill / `memset`). A side effect; the instruction's result is a placeholder callers ignore.
    FillBlock {
        /// The destination address.
        dst: ValueId,
        /// The fill byte (the low 8 bits of this value).
        value: ValueId,
        /// The number of bytes to fill.
        size: ValueId,
    },
    /// Zero-initializes the value-type instance this defines -- the CLI's `initobj`. The
    /// result is the zeroed value type; its size comes from the result's [`MirType`].
    InitStruct,
    /// Allocates fresh, zeroed, eight-byte-aligned storage for the current invocation.
    /// A zero count returns zero. Exhausting the local memory pool raises stack overflow
    /// (ECMA-335 6th ed III.3.47).
    LocalAlloc {
        /// The unsigned byte count, held in one native word.
        size: ValueId,
    },
    /// Does nothing, so that a place in the source has an instruction to stand at.
    ///
    /// A Debug build gives every statement of a method an instruction of its own, as .NET's JIT does
    /// in a Debug build, so every sequence point the compiler wrote has an address. A statement
    /// whose IL makes no code gets this: the `nop` a C# compiler writes at an opening brace, a
    /// `return` whose value is already in place, a method's closing brace at its `ret`. A Release
    /// build never emits it. A back end lowers it to its target's no-operation instruction. The
    /// instruction's result is a placeholder nothing reads.
    Nop,
    /// Loads the scalar field at byte `offset` of the value-type `base` -- the CLI's
    /// `ldfld` on a local struct. The result is the field's value.
    FieldLoad {
        /// The value-type instance being read.
        base: ValueId,
        /// The field's byte offset within the value type.
        offset: u32,
    },
    /// Stores `value` into the value-type `base` at byte `offset` -- the CLI's `stfld`.
    /// A side effect; the instruction's result is a placeholder callers ignore.
    FieldStore {
        /// The value-type instance being written.
        base: ValueId,
        /// The field's byte offset within the value type.
        offset: u32,
        /// The scalar value to store (its width comes from its type).
        value: ValueId,
    },
    /// Loads a SUB-WORD scalar field -- a `bool`/`byte`/`sbyte` (`size` 1) or `short`/`ushort`/
    /// `char` (`size` 2) `ldfld`. A distinct instruction because the width is invisible in the
    /// result's type (a narrow field widens to I32 on the evaluation stack) yet the ACCESS must
    /// be byte-/halfword-wide: such fields sit at unaligned offsets in the natural layout, and a
    /// word-wide read would misread the neighboring fields.
    FieldLoadNarrow {
        /// The instance being read (a heap reference, managed pointer, or slot-resident struct).
        base: ValueId,
        /// The field's byte offset within the instance.
        offset: u32,
        /// The field's width in bytes: 1 or 2.
        size: u8,
        /// Whether the loaded value sign-extends (`sbyte`/`short`) or zero-extends
        /// (`bool`/`byte`/`char`/`ushort`) into the I32 result.
        signed: bool,
    },
    /// Stores the low `size` bytes of `value` into a SUB-WORD scalar field -- the `stfld` twin
    /// of [`Inst::FieldLoadNarrow`]. Width-exact by necessity: a word-wide store to a 1-byte
    /// field would STOMP the adjacent fields (`signaled = false` zeroing its neighbor).
    FieldStoreNarrow {
        /// The instance being written.
        base: ValueId,
        /// The field's byte offset within the instance.
        offset: u32,
        /// The scalar whose low `size` bytes are stored.
        value: ValueId,
        /// The field's width in bytes: 1 or 2.
        size: u8,
    },
    /// The address of the value-type `base`'s field at byte `offset` -- the CLI's `ldflda`
    /// once the address escapes (e.g. as an instance method's `this`). The result is a
    /// managed pointer; the lowering materializes `&base + offset`.
    FieldAddr {
        /// The value-type instance whose field address is taken.
        base: ValueId,
        /// The field's byte offset within the value type.
        offset: u32,
    },
    /// Copies the value-type `src` to the instance this defines -- the CLI's `ldobj`/`stobj`
    /// value copy (struct assignment, pass-by-value). The result is the copy; its size comes
    /// from the result's [`MirType`].
    CopyStruct {
        /// The value-type instance to copy from.
        src: ValueId,
    },
    /// Writes a NUL-terminated string to the host via an ARM semihosting `SYS_WRITE0`
    /// request -- the `Debug.WriteLine` / console-output primitive. A side effect; the
    /// instruction's result is a placeholder that callers ignore.
    SemihostWrite {
        /// The NUL-terminated bytes to emit.
        text: Box<[u8]>,
    },
    /// Formats the `int32` `value` as signed decimal and writes it with a trailing newline via
    /// semihosting -- the `Console.WriteLine(int)` primitive. A side effect; the instruction's
    /// result is a placeholder callers ignore.
    WriteInt {
        /// The integer to format and write.
        value: ValueId,
    },
    /// A static string literal: the result is an `ObjectRef` to a read-only UTF-16 blob
    /// `[u32 length_in_utf16_units][UTF-16LE units]` the target lowering emits. (The build's
    /// string-storage encoding -- UTF-16 by default; the consumer reads the unit count at
    /// offset 0 for `String.Length`.)
    StringLiteral {
        /// The string's UTF-16 code units.
        utf16: Box<[u16]>,
    },
    /// Compares two strings (`ObjectRef`s to UTF-16 blobs, or null) for ordinal equality -- the
    /// CLI's `System.String::op_Equality`. The result is an `int32` 0 or 1: two nulls are equal,
    /// null and non-null are not, otherwise compared length-then-content.
    StringEquals {
        /// The left string.
        lhs: ValueId,
        /// The right string.
        rhs: ValueId,
    },
    /// Concatenates two strings -- the CLI's `System.String::Concat(string, string)` (what `a + b`
    /// emits). Allocates a new `[u32 unit_count][UTF-16LE]` blob of `lhs.length + rhs.length` units
    /// and copies both in; the result is an `ObjectRef` to it. A backend may lower it inline or
    /// rewrite it to a generated helper.
    StringConcat {
        /// The left string.
        lhs: ValueId,
        /// The right string.
        rhs: ValueId,
    },
    /// Formats a signed 32-bit integer as its decimal string -- the CLI's `System.Int32::ToString()`.
    /// Allocates a `[u32 unit_count][UTF-16LE]` blob of the decimal digits (a leading `-` for a
    /// negative value); the result is an `ObjectRef` to it. A backend may lower it inline or rewrite
    /// it to a generated helper.
    IntToString {
        /// The integer value to format.
        value: ValueId,
    },
    /// Allocates a garbage-collected object of a reference type on the managed heap -- the
    /// reference-type `newobj` (and, later, `box`). The result is an `ObjectRef` to the
    /// zero-initialized payload. The target lowers it to a `lamella_gc_alloc(payload_size,
    /// &TypeDesc) -> payload*` runtime call (an allocation safepoint) and emits the type's
    /// `TypeDesc` -- the GC trace map -- from the fields below. The front end carries the map
    /// here because the backend has no metadata access.
    Alloc {
        /// The reference type's identity, so allocations of one type share a single TypeDesc.
        handle: TypeHandle,
        /// The payload size in bytes (the object's fields, from the type's layout).
        payload_size: u32,
        /// The byte offsets within the payload of the fields that hold an `ObjectRef`/`&` --
        /// the roots the emitted TypeDesc lists for the collector to trace and relocate.
        ref_offsets: Box<[u32]>,
    },
    /// Allocates a garbage-collected object of `payload_size` bytes whose runtime type -- its `obj-4`
    /// TypeDesc -- is CLONED from `proto`'s header, rather than baked from a static [`TypeHandle`] like
    /// [`Inst::Alloc`]. The target reads `proto`'s descriptor (`[proto - 4]`), allocates via
    /// `lamella_gc_alloc(payload_size, that_desc)` (an allocation safepoint), writes that descriptor at the
    /// new object's `obj-4`, and yields the `ObjectRef`. Because the descriptor is shared with `proto`, the
    /// GC traces the new object with PROTO's trace map -- so the two MUST be the same shape (a same-type
    /// clone). The engine of an immutable delegate `Combine`: the concrete delegate type is only known at
    /// run time (from the `a`/`b` operands), so the new `MulticastDelegate` clones an operand's descriptor
    /// and a following `castclass` to the concrete delegate type still passes. The payload is NOT zeroed
    /// (the bump allocator does not zero); the producer must initialize the ref fields before any safepoint.
    AllocLike {
        /// The prototype object whose runtime TypeDesc (`obj-4`) the new object clones.
        proto: ValueId,
        /// The payload size in bytes of the new object (a delegate is 12; matches `proto`'s size).
        payload_size: u32,
    },
    /// Allocates a garbage-collected object of `payload_size` bytes carrying `descriptor` -- the
    /// allocator's own ABI, `lamella_gc_alloc(size, desc)`, with BOTH operands run-time values. The
    /// result is an `ObjectRef` to the payload (the header word sits at `obj - 4`).
    ///
    /// Every other allocation form fixes the type at BUILD time: [`Inst::Alloc`] and
    /// [`Inst::AllocArray`] take a handle, and [`Inst::AllocLike`] takes a run-time descriptor but a
    /// build-time size. This one fixes neither, which is what an untyped body needs: `Array.GetValue`
    /// must BOX an element of a type it learns only by reading the array's descriptor
    /// (`element_desc@16`) and the size only by reading THAT descriptor's payload word. A boxed value's
    /// identity is its descriptor address, so an `unbox.any`/`castclass` on the result compares equal
    /// to the element type exactly as a build-time `box` of it would.
    ///
    /// A SAFEPOINT, like every allocation. Its operands are deliberately NOT collector roots: a
    /// descriptor address names a static, and a size is an integer, so neither can move across the
    /// call -- unlike [`Inst::AllocLike`]'s prototype, which is a live object.
    AllocDescribed {
        /// The address of the TypeDesc the new object carries (a run-time value: read from another
        /// descriptor, or from an object's header).
        descriptor: ValueId,
        /// The payload size in bytes (a run-time value: the descriptor's own payload word).
        payload_size: ValueId,
    },
    /// Loads the TypeDesc pointer of a heap object -- the word the allocator wrote in the header
    /// just before the payload (`object - 4` per the GC ABI). The runtime type identity of a boxed
    /// value / reference, compared against [`Inst::TypeDescAddr`] for an `unbox.any`/`castclass`
    /// type check. Result is the descriptor address (an `i32` on a 32-bit target).
    LoadTypeDesc {
        /// The heap object (an `ObjectRef`).
        object: ValueId,
    },
    /// The address of the TypeDesc the backend emits for `handle` -- the same per-type descriptor an
    /// `Alloc` of that type points at. Compared against [`Inst::LoadTypeDesc`]: equal addresses mean
    /// the same runtime type (descriptors are deduplicated per type). Result is that address.
    TypeDescAddr {
        /// The type whose TypeDesc address this is.
        handle: TypeHandle,
    },
    /// The address of constant bytes, which the image holds beside its code and never writes: the initial data of a field that has some
    /// (ECMA-335 6th ed II.16.3), such as the elements of an array that a compiler writes as one block. The bytes start at a multiple of four.
    DataAddr {
        /// The bytes.
        bytes: Box<[u8]>,
    },
    /// The address of a type's canonical TypeDesc on the object/linked path, identified by `handle`. The
    /// backend emits ONE named descriptor symbol per type (`__lamella_typedesc_<handle>`), laid once per
    /// object, and references it here by an absolute relocation -- so every `new` of a type shares one
    /// descriptor (box / type-identity compare by address), and a program can reference a descriptor that
    /// another assembly defines. The `words` are the GC ABI header + trace map: `[payload_size, nrefs,
    /// type_tag, base_ptr, ref_offsets...]` (`base_ptr` is a `0` placeholder until the base chain is
    /// threaded in). An ARRAY descriptor keeps that four-word header under the array spelling --
    /// `[MARK | rank, element_kind, type_tag, base_ptr]` -- and takes `element_desc` at offset 16,
    /// where a class takes its first ref offset: word 1 is the element KIND, not a reference count,
    /// so an array carries no ref-offset table and the slot is free for arrays only. The `vtable` is laid as TypeDesc-relative slots BEFORE the descriptor, so `callvirt`
    /// dispatches through it on the linked device path. Result is the descriptor's address (an `i32`).
    TypeDescLiteral {
        /// The type handle -- the descriptor's identity, deduplicated to one symbol per type per object.
        handle: u32,
        /// The descriptor words, in GC-ABI order.
        words: Box<[u32]>,
        /// The type's vtable as this-module function indices in slot order. The backend lays them as
        /// `R_LAMELLA_REL_DESC` slots before the descriptor (slot `k` at `desc - 4 - k*4`, holding
        /// `method_entry - desc`), so dispatch reads `desc + slot + 1`. Empty when the type has no
        /// virtual methods.
        vtable: Box<[u32]>,
        /// For an ARRAY descriptor, the ELEMENT type's handle -- the canonical descriptor the
        /// backend binds `element_desc@16` to, as a `R_LAMELLA_REL_DESC` holding
        /// `element_words - desc` (the same encoding, and the same "add it to this descriptor's
        /// address" rule, as `base_ptr@12`). `None` for a class descriptor, and for an array whose
        /// element names no descriptor -- the word is then laid `0`, meaning ABSENT.
        element: Option<u32>,
    },
    /// Allocates a garbage-collected array of `length` elements of `element_size` bytes -- the
    /// CLI's `newarr`. The payload is `[u32 length][elements...]`; the result is an `ObjectRef`
    /// to it. Lowers to `lamella_gc_alloc(4 + length*element_size, &TypeDesc)` (a safepoint) and
    /// stores the length at offset 0. `ldlen` reads that length word (a `FieldLoad` at offset 0).
    AllocArray {
        /// The array type's identity, for the emitted TypeDesc -- its OWN, distinct from the
        /// element's (see [`array_handle`](crate::array_handle)), so that `T[]` and a boxed `T`
        /// cannot share one descriptor.
        handle: TypeHandle,
        /// The ELEMENT type's identity: which descriptor the array descriptor's `element_desc@16`
        /// word names. `None` where the element HAS no descriptor to name -- a synthesized array's
        /// primitive elements, or an element the metadata reader cannot resolve to a type -- and
        /// the word is laid `0`, the absent value a consumer must refuse rather than stride by.
        ///
        /// It rides beside `element_kind` because the two answer different questions: the kind is
        /// a STRIDE (how wide is one element), the descriptor is an IDENTITY (which type is it).
        /// Four kinds name two types each, so identity cannot be recovered from the kind -- which
        /// is why `Array::GetValue` cannot know what to box, and why a collector cannot size a
        /// struct element, from the kind alone.
        element: Option<TypeHandle>,
        /// The number of elements.
        length: ValueId,
        /// The size in bytes of one element.
        element_size: u32,
        /// What one element IS, for the emitted array descriptor's element-kind word: a frozen
        /// primitive code (`I1=1 U1=2 I2=3 U2=4 I4=5 I8=6 F4=7 F8=8`, whose byte width the code alone
        /// derives), `0` for a REFERENCE element the collector traces, or `0xFF` for an element this
        /// scheme deliberately cannot describe -- a struct, whose per-element reference offsets one
        /// word cannot express, so the honest answer is "do not scan" rather than a wrong one.
        ///
        /// It rides here rather than being derived from `element_size` because size does not
        /// determine kind: a 4-byte element is `int`, `float`, or a reference, and a collector must
        /// tell them apart. An array's trace comes from this plus the `length` at the object's
        /// offset 0 -- a ref-offset TABLE cannot describe an array, since it would have to be
        /// length-dependent. The front end supplies it; the backend has no metadata access.
        element_kind: u32,
        /// Which elements this array's may be cast BETWEEN, for the array descriptor's cast-class
        /// word -- ECMA-335 III.4.3's array-element rule, decided from the element's metadata by the
        /// front end and carried here because the backend has none.
        ///
        /// It is a THIRD fact beside `element_size` (a stride) and `element_kind` (what to trace),
        /// and none of the three derives from another. The kind cannot serve: it answers a WIDTH
        /// question, so it names `Byte`/`Boolean` and `UInt16`/`Char` with one code each while
        /// giving `SByte`/`Byte` and `Int16`/`UInt16` different ones -- and an array cast must
        /// separate the first two pairs and join the second two.
        ///
        /// `0` where the element's only compatible partner is its own exact identity: every
        /// class, and every real struct. An element that is an interface carries one of that
        /// interface's method tags here, for [`Inst::InterfaceHasArrayElementTag`].
        element_cast_class: u32,
    },
    /// Loads element `index` of `array` -- the CLI's `ldelem`. The result is the element at
    /// `array + 4 + index*element_size` (the 4-byte length prefix is skipped). A sub-word element
    /// is sign- or zero-extended to the 32-bit result per `signed` (`ldelem.i1` vs `ldelem.u1`).
    ArrayLoad {
        /// The array `ObjectRef`.
        array: ValueId,
        /// The element index.
        index: ValueId,
        /// The size in bytes of one element.
        element_size: u32,
        /// Whether a sub-word element is sign-extended (signed) or zero-extended (unsigned).
        signed: bool,
    },
    /// Stores `value` into element `index` of `array` -- the CLI's `stelem`. A side effect; the
    /// instruction's result is a placeholder callers ignore.
    ArrayStore {
        /// The array `ObjectRef`.
        array: ValueId,
        /// The element index.
        index: ValueId,
        /// The value to store (its width comes from its type).
        value: ValueId,
        /// The size in bytes of one element.
        element_size: u32,
    },
    /// The ADDRESS of element `index` of `array` -- the CLI's `ldelema`. The result is a `ManagedPtr`
    /// to `array + 4 + index*element_size` (the same element location [`Inst::ArrayLoad`] reads, past
    /// the length prefix), bounds-checked like a load. It backs `ref`/`out` array elements and calling
    /// a method on a value-type array element (`arr[i].M()`), and is the address a value-type
    /// `ldelem`/`stelem` loads or stores the struct through.
    ArrayElemAddr {
        /// The array `ObjectRef`.
        array: ValueId,
        /// The element index.
        index: ValueId,
        /// The size in bytes of one element.
        element_size: u32,
    },
    /// Allocates a 2-D rectangular array of `dim0 * dim1` elements -- the CLI's `newobj int[,]::.ctor`
    /// (rectangular arrays go through `System.Array` calls, not the `szarray` opcodes). The payload is
    /// `[u32 dim0][u32 dim1][elements...]` in row-major order; the result is an `ObjectRef` to it.
    /// Lowers to `lamella_gc_alloc(8 + dim0*dim1*element_size, &TypeDesc)` (a safepoint), storing the
    /// two dimensions at offsets 0 and 4.
    AllocArray2D {
        /// The array type's identity, for the emitted TypeDesc.
        handle: TypeHandle,
        /// The number of rows (the first dimension's length).
        dim0: ValueId,
        /// The number of columns (the second dimension's length).
        dim1: ValueId,
        /// The size in bytes of one element.
        element_size: u32,
        /// What one element IS, as the array descriptor's word-1 code (see
        /// `ELEMENT_KIND_REFERENCE`). Carried for the same reason the vector's `AllocArray` carries
        /// it: `element_size` is a compile-time stride baked at each access site, while this is the
        /// run-time fact a tracing collector needs to know whether an element is a reference.
        ///
        /// It must be written into the descriptor in the SAME EDIT that marks word 0 with the rank:
        /// the kind's absent value is 0, which is itself a meaningful code (a reference element), so
        /// neither word can be published without the other.
        element_kind: u32,
        /// The element's identity, for the array descriptor's `element_desc@16`, as on [`Inst::AllocArray`]:
        /// a cast to an array of a reference type walks it, and a collector strides and traces a struct
        /// element through it. `None` for a primitive element, which neither question reaches, and for
        /// an element no metadata row names.
        element: Option<TypeHandle>,
        /// Which elements this array may be cast between, for the descriptor's cast-class word, as on
        /// [`Inst::AllocArray`].
        element_cast_class: u32,
    },
    /// Loads element `(index0, index1)` of a 2-D `array` -- the CLI's `int[,]::Get`. The element sits
    /// at `array + 8 + (index0*dim1 + index1)*element_size` (row-major; `dim1` is read from
    /// `[array+4]`), with a per-dimension bounds check (`index0 < dim0`, `index1 < dim1`). A sub-word
    /// element is sign- or zero-extended to the 32-bit result per `signed`.
    Array2DLoad {
        /// The array `ObjectRef`.
        array: ValueId,
        /// The first (row) index.
        index0: ValueId,
        /// The second (column) index.
        index1: ValueId,
        /// The size in bytes of one element.
        element_size: u32,
        /// Whether a sub-word element is sign-extended (signed) or zero-extended (unsigned).
        signed: bool,
    },
    /// Stores `value` into element `(index0, index1)` of a 2-D `array` -- the CLI's `int[,]::Set`. A
    /// side effect; the instruction's result is a placeholder callers ignore.
    Array2DStore {
        /// The array `ObjectRef`.
        array: ValueId,
        /// The first (row) index.
        index0: ValueId,
        /// The second (column) index.
        index1: ValueId,
        /// The value to store (its width comes from its type).
        value: ValueId,
        /// The size in bytes of one element.
        element_size: u32,
    },
    /// The ADDRESS of element `(index0, index1)` of a 2-D `array` -- the CLI's `int[,]::Address`, the
    /// rectangular-array twin of `ldelema`. The result is a `ManagedPtr` to the same element
    /// [`Inst::Array2DLoad`] reads, bounds-checked the same way.
    ///
    /// It is the third of the four pseudo-methods a multidimensional array type declares (`.ctor`,
    /// `Get`, `Set`, `Address`), and the one `fixed (int* p = m)` needs: pinning a rectangular array
    /// points at element `[0, ..]` through `Address`, never through the 1-D `ldelema`.
    Array2DElemAddr {
        /// The array `ObjectRef`.
        array: ValueId,
        /// The first (row) index.
        index0: ValueId,
        /// The second (column) index.
        index1: ValueId,
        /// The size in bytes of one element.
        element_size: u32,
    },
    /// Allocates a rank-N (N >= 3) rectangular array -- the CLI's `int[,,...]::.ctor`. The layout is
    /// `[dim0][dim1]...[dim(N-1)][elements]`: N u32 dimension words, then the elements row-major, so the
    /// size is `4*N + (dim0*dim1*...*dim(N-1))*element_size`. `dims` holds the N dimension lengths in
    /// order. The result is the array `ObjectRef` (the header base). Rank 1 is [`AllocArray`], rank 2 is
    /// [`AllocArray2D`] (this generalizes it; a rank-N Horner index folds to their forms at N=1/2).
    AllocArrayMD {
        /// The array type's identity, for the emitted TypeDesc.
        handle: TypeHandle,
        /// The N dimension lengths, in order (`dims[0]` is the outermost / slowest-varying).
        dims: alloc::boxed::Box<[ValueId]>,
        /// The size in bytes of one element.
        element_size: u32,
        /// What one element IS, as the array descriptor's word-1 code (see
        /// `ELEMENT_KIND_REFERENCE`). Carried for the same reason the vector's `AllocArray` carries
        /// it: `element_size` is a compile-time stride baked at each access site, while this is the
        /// run-time fact a tracing collector needs to know whether an element is a reference.
        ///
        /// It must be written into the descriptor in the SAME EDIT that marks word 0 with the rank:
        /// the kind's absent value is 0, which is itself a meaningful code (a reference element), so
        /// neither word can be published without the other.
        element_kind: u32,
        /// The element's identity, for the array descriptor's `element_desc@16`, as on [`Inst::AllocArray`]:
        /// a cast to an array of a reference type walks it, and a collector strides and traces a struct
        /// element through it. `None` for a primitive element, which neither question reaches, and for
        /// an element no metadata row names.
        element: Option<TypeHandle>,
        /// Which elements this array may be cast between, for the descriptor's cast-class word, as on
        /// [`Inst::AllocArray`].
        element_cast_class: u32,
    },
    /// Loads element `(indices[0], ..., indices[N-1])` of a rank-N `array` -- the CLI's `int[,,...]::Get`.
    /// Row-major: the element sits at `array + 4*N + flat*element_size` where the flat index is the Horner
    /// fold `((...(i0*dim1 + i1)*dim2 + i2)...)*dim(N-1) + i(N-1)` (each `dim_k` read from `[array+4*k]`),
    /// with a per-dimension bounds check (`indices[k] < dim_k`). A sub-word element is sign-/zero-extended
    /// per `signed`.
    ArrayMDLoad {
        /// The array `ObjectRef`.
        array: ValueId,
        /// The N indices, in order.
        indices: alloc::boxed::Box<[ValueId]>,
        /// The size in bytes of one element.
        element_size: u32,
        /// Whether a sub-word element is sign-extended (signed) or zero-extended (unsigned).
        signed: bool,
    },
    /// Stores `value` into element `(indices[0], ..., indices[N-1])` of a rank-N `array` -- the CLI's
    /// `int[,,...]::Set`. A side effect; the instruction's result is a placeholder callers ignore.
    ArrayMDStore {
        /// The array `ObjectRef`.
        array: ValueId,
        /// The N indices, in order.
        indices: alloc::boxed::Box<[ValueId]>,
        /// The value to store (its width comes from its type).
        value: ValueId,
        /// The size in bytes of one element.
        element_size: u32,
    },
    /// The ADDRESS of element `(indices[0], ..., indices[N-1])` of a rank-N `array` -- the CLI's
    /// `int[,,...]::Address`. The rank-N twin of [`Inst::Array2DElemAddr`], addressing the same
    /// element [`Inst::ArrayMDLoad`] reads.
    ArrayMDElemAddr {
        /// The array `ObjectRef`.
        array: ValueId,
        /// The N indices, in order.
        indices: alloc::boxed::Box<[ValueId]>,
        /// The size in bytes of one element.
        element_size: u32,
    },
    /// Loads a static field -- the CLI's `ldsfld`. `offset` is the field's byte offset within
    /// `owner`'s static storage region (the target adds that region's base). Static fields holding
    /// an `ObjectRef` are GC roots the collector must scan; only scalar statics are lowered so far.
    StaticLoad {
        /// Whose static region the field lives in.
        owner: StaticOwner,
        /// The field's byte offset within the owner's static region.
        offset: u32,
    },
    /// Stores `value` into a static field -- the CLI's `stsfld`. A side effect; the result is a
    /// placeholder callers ignore.
    StaticStore {
        /// Whose static region the field lives in.
        owner: StaticOwner,
        /// The field's byte offset within the owner's static region.
        offset: u32,
        /// The value to store.
        value: ValueId,
    },
    /// The ADDRESS of a static field -- the CLI's `ldsflda`. The twin of [`Inst::StaticLoad`],
    /// addressing the same slot rather than reading it; the result is a `ManagedPtr`.
    ///
    /// It is not a convenience over `StaticLoad`. Calling an instance method on a static VALUE-TYPE
    /// field is spelled `ldsflda; call` in CIL and cannot be spelled any other way: an instance
    /// method on a struct receives a managed pointer, so loading the value into a temporary and
    /// taking the temporary's address would give the callee a COPY -- correct for a reader like
    /// `double.MaxValue.CompareTo(x)` and silently wrong for anything that mutates. The address has
    /// to be the field's own.
    ///
    /// A static holding an `ObjectRef` is a GC root, and handing out its ADDRESS lets a caller write
    /// through it -- so the same rule the collector needs from `StaticStore` applies here, reached a
    /// different way.
    StaticAddr {
        /// Whose static region the field lives in.
        owner: StaticOwner,
        /// The field's byte offset within the owner's static region.
        offset: u32,
    },
}

impl Inst {
    /// Whether this instruction allocates an object on the managed heap.
    pub fn is_heap_allocation(&self) -> bool {
        matches!(self, Self::Alloc { .. } | Self::AllocLike { .. } | Self::AllocDescribed { .. }
            | Self::AllocArray { .. } | Self::AllocArray2D { .. } | Self::AllocArrayMD { .. })
    }
}

/// Whose static storage region a [`Inst::StaticLoad`]/[`Inst::StaticStore`] addresses. Every
/// assembly's statics live in the assembly's OWN region; a cross-assembly `ldsfld`/`stsfld` (a
/// field `MemberRef` into a referenced assembly, ECMA-335 II.22.25) must address the OWNER's
/// region with the OWNER's dense slot numbering -- addressing the accessor's own region there
/// would read a phantom slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StaticOwner {
    /// The lowered module's own region (a this-assembly `Field` token, or the synthesized
    /// exception-tag machinery at offset 0).
    #[default]
    Own,
    /// The region of the referenced assembly at this ordinal, in the build's reference order
    /// (the same ordering reference-owned type handles and descriptor qualifiers use).
    Reference(u8),
    /// The static fields of the constructed type at this place in the build's list of them. Each constructed
    /// type has a region of its own, which every object of a link that uses the type names, so the type has
    /// one set of static fields in an image (ECMA-334 4th ed 25.1.4).
    Constructed(u16),
}
