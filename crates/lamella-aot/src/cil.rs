//! Lowering CIL method bodies to the middle IR by abstract interpretation.

pub(crate) mod filters;
pub use filters::ExceptionTests;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use lamella_cil::{EhClause, EhKind, Instruction, MethodBodyImage, Opcode, Operand, OperandKind};
use lamella_ir::{
    BasicBlock, BinOp, BlockId, CmpOp, ConvKind, Function, Inst, MirType, StaticOwner, Terminator,
    TypeHandle, ValueId,
};

/// A nonzero tag names the exception in flight. Catch dispatch tests this word and
/// clears it on entry to the handler. A cleanup saves the pair across managed calls
/// ([`PassingException`]) so the callee can use it for a new exception.
/// All assemblies in a native link use the same pair at `__lamella_eh_tag`.
pub(crate) const G_EXCEPTION_TAG_OFFSET: u32 = 0;

/// The collector traces the second word as a managed pointer. Native objects put the
/// thrown object here or identify a failed initializer by its flag's static
/// address. An implicit fault can leave it null until a handler needs it.
/// Flat images use this word for the message string.
pub(crate) const G_EXCEPTION_MESSAGE_OFFSET: u32 = 4;

/// The in-flight tag for an allocation the native heap cannot satisfy. Named exception
/// types have their high bit set. Startup recognizes this tag even after a rethrow.
pub const HEAP_EXHAUSTED_TAG: u32 = 1;
/// A dimension above the maximum managed array length. An allocator request is unnecessary.
pub(crate) const ARRAY_DIMENSION_TAG: u32 = 2;
pub(crate) const CAUGHT_EXCEPTION: &str = "__lamella_caught_exception";
const MAX_ARRAY_LENGTH: i64 = 0x7fff_ffc7;

/// Each assembly reserves the first two words of its static region for exception
/// delivery. The field layout and type initializer flags start after this pair.
pub(crate) const RESERVED_STATIC_SLOTS: u32 = 2;

/// The byte offset of the FNV identity tag within a type descriptor, whose ratified layout is
/// `[payload@0][nrefs@4][tag@8][base_ptr@12][ref_offsets@16..]` (an array descriptor's
/// `[MARK|rank@0][element_kind@4][tag@8][base_ptr@12]` puts its tag in the same word).
///
/// A throw reads the tag from the object. A handler that can receive a
/// replacement exception also reads it when saving the object for a rethrow.
pub(crate) const TYPE_DESC_TAG_OFFSET: i64 = 8;

/// A native check can send just a tag to a handler. The same entry gives the
/// check its tag and the exception factory its class and message.
#[derive(Clone, Copy)]
pub(crate) struct ImplicitFault {
    pub(crate) namespace: &'static str,
    pub(crate) name: &'static str,
    pub(crate) message: &'static str,
    special_tag: Option<u32>,
}

// Each named constant also contributes a factory arm. The two memory faults
// use distinct tags because they have the same class and different messages.
macro_rules! implicit_faults {
    ($($id:ident, $namespace:literal, $class:literal, $tag:expr, $text:literal;)*) => {
        impl ImplicitFault {
            $(pub(crate) const $id: Self = Self {
                namespace: $namespace, name: $class, message: $text, special_tag: $tag,
            };)*
            pub(crate) const ALL: &'static [Self] = &[$(Self::$id),*];
        }
    };
}

implicit_faults! {
    NULL_REFERENCE, "System", "NullReferenceException", None,
        "Object reference not set to an instance of an object.";
    INDEX, "System", "IndexOutOfRangeException", None,
        "Index was outside the bounds of the array.";
    DIVIDE, "System", "DivideByZeroException", None,
        "Attempted to divide by zero.";
    OVERFLOW, "System", "OverflowException", None,
        "Arithmetic operation resulted in an overflow.";
    ARRAY_TYPE, "System", "ArrayTypeMismatchException", None,
        "Attempted to access an element as a type incompatible with the array.";
    DIMENSION, "System", "OutOfMemoryException", Some(ARRAY_DIMENSION_TAG),
        "Array dimensions exceeded supported range.";
    HEAP, "System", "OutOfMemoryException", Some(HEAP_EXHAUSTED_TAG),
        "Exception of type 'System.OutOfMemoryException' was thrown.";
    CAST, "System", "InvalidCastException", None,
        "Unable to cast object to the target type.";
    DELEGATE, "System", "ArgumentException", None,
        "Delegate to an instance method cannot have null 'this'.";
    INITIALIZER, "System", "TypeInitializationException", None,
        "Type constructor threw an exception.";
}

impl ImplicitFault {
    pub(crate) fn tag(self) -> u32 {
        self.special_tag.unwrap_or_else(|| lamella_metadata::exception_tag_for_name(self.namespace, self.name))
    }
}

/// An exception a backend's inline check raises when no hoisted check has routed it: the check branches
/// to its function's stub entry for the kind, which stores the kind's tag and returns as a throw with no
/// handler does.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineCheck {
    /// A field access through a null object reference.
    NullReference,
    /// An array index outside its dimension.
    IndexOutOfRange,
    /// An integer divide or remainder by zero.
    DivideByZero,
    /// A signed division or remainder whose quotient exceeds the operand's range.
    Overflow,
    /// An allocation the managed heap cannot satisfy.
    OutOfMemory,
}

impl InlineCheck {
    /// Every kind, in the order a backend lays their stub entries.
    const ALL: [Self; 5] = [
        Self::NullReference,
        Self::IndexOutOfRange,
        Self::DivideByZero,
        Self::Overflow,
        Self::OutOfMemory,
    ];

    /// The tag the kind's stub entry stores: the builtin exception's, the tag the hoisted check asks its
    /// resolver for ([`CallResolver::builtin_exception_tag`]), so one `catch` matches both.
    pub(crate) fn tag(self) -> u32 {
        match self {
            Self::NullReference => ImplicitFault::NULL_REFERENCE,
            Self::IndexOutOfRange => ImplicitFault::INDEX,
            Self::DivideByZero => ImplicitFault::DIVIDE,
            Self::Overflow => ImplicitFault::OVERFLOW,
            Self::OutOfMemory => ImplicitFault::HEAP,
        }.tag()
    }
}

/// One function's stub entries, at most one per [`InlineCheck`] kind, each made by the first check that
/// needs it and laid by the backend after the function's last block.
pub(crate) struct CheckStubs<L>([Option<L>; InlineCheck::ALL.len()]);

impl<L: Copy> Default for CheckStubs<L> {
    fn default() -> Self {
        Self([None; InlineCheck::ALL.len()])
    }
}

impl<L: Copy> CheckStubs<L> {
    /// The entry for `kind`, made by `new_label` on first use.
    pub(crate) fn entry(&mut self, kind: InlineCheck, new_label: impl FnOnce() -> L) -> L {
        *self.0[kind as usize].get_or_insert_with(new_label)
    }

    /// Whether no check has made an entry, so there is nothing to lay.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.iter().all(Option::is_none)
    }

    /// The entries made, each with its kind, in [`InlineCheck::ALL`]'s order.
    pub(crate) fn made(&self) -> impl Iterator<Item = (InlineCheck, L)> + '_ {
        InlineCheck::ALL
            .into_iter()
            .filter_map(|kind| self.0[kind as usize].map(|label| (kind, label)))
    }
}

/// A delegate's field offsets within its heap object: `object _target` (a GC ref) first, then
/// `IntPtr _methodPtr` (the `ldftn` code address), then `Delegate[] _invocationList` (a GC ref, null for
/// single-cast; the multicast chain otherwise). The object pointer is the payload start, so these are
/// absolute offsets. Every delegate instance carries all three (a C# delegate type derives from
/// `MulticastDelegate`), so the object is `DELEGATE_SIZE` bytes -- the layout matches the managed
/// `System.Delegate`/`MulticastDelegate` the corlib defines, and the `InvokeDelegate` lowering reads
/// `_invocationList` at `[obj+8]` to choose single-cast vs multicast dispatch.
pub(crate) const DELEGATE_TARGET_OFFSET: u32 = 0;
pub(crate) const DELEGATE_METHODPTR_OFFSET: u32 = 4;
pub(crate) const DELEGATE_INVOCATION_LIST_OFFSET: u32 = 8;
/// The heap size of every delegate instance: `_target` + `_methodPtr` + `_invocationList`, three words.
/// (The metadata layout of a program's delegate type reports 0 own fields -- they are all inherited from
/// the corlib's `Delegate`/`MulticastDelegate`, which a single-assembly layout pass does not resolve --
/// so the AOT sets the size here from the fixed delegate layout.)
pub(crate) const DELEGATE_SIZE: u32 = 12;

/// Set in the function index of an [`Inst::FuncAddr`]: the address is that of a function which passes a null first argument
/// to the one at the index, and its own arguments behind it. The build makes these functions once every method is lowered
/// (`build::lay_null_receivers`).
///
/// A delegate made from an extension method holds the expression before the dot as its target, null or not (ECMA-334 5th ed
/// 11.8, Method group conversions). A null in the target's field says that the method takes no receiver, so the delegate holds
/// this address with it, and whatever calls a delegate calls this one as it calls any other.
pub(crate) const WITH_NULL_RECEIVER: u32 = 1 << 31;

/// Why a method body could not be lowered to MIR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CilError {
    /// An opcode needed more operands than the evaluation stack held.
    StackUnderflow,
    /// The method body did not end in `ret` (control flow is not lowered yet).
    NoReturn,
    /// An opcode's decoded operand was not the shape the opcode requires.
    BadOperand,
    /// A CIL opcode this lowering does not handle yet.
    Unsupported(Opcode),
    /// A `call` target token could not be resolved (no [`CallResolver`] mapping).
    UnresolvedCall,
    /// The operand names the member even though no call target could be bound.
    UnresolvedCallTo(alloc::string::String),
    /// A control-flow shape this lowering does not handle yet, named by [`ControlFlowGap`].
    ///
    /// The reason is part of the error because these shapes have nothing in common but the
    /// refusal: an irreducible back-edge and a `switch` into the middle of a block are
    /// different defects with different fixes, and a payload-less variant reports a count
    /// where what a fix needs is a census.
    UnsupportedControlFlow(ControlFlowGap),
    /// A method selected for module lowering has no CIL body (abstract or extern).
    MissingBody,
    /// A handler in a flat image can retain a temporary exception object
    /// beyond the lifetime of the frame that holds it.
    ExceptionBindingEscapes,
    /// A LOCAL OR ARGUMENT SLOT IS AN INSTANTIATION OF A VALUE TYPE (`Holder<int>`), which this
    /// tier cannot type: the MIR type carries a SIZE and a trace map, and both need the substituted
    /// layout that only monomorphizing value types produces.
    ///
    /// A refusal rather than a fallback, because a fallback to `int32` BUILDS, and every word it
    /// produces is wrong in the same direction: an eight-byte struct gets a four-byte cell, so the
    /// second field's store runs past the end of it; and the cell's identity is `TypeHandle(0)`,
    /// the anonymous no-type handle, so two instantiations of one definition are one type and that
    /// type is none. Neither is visible in a size, and no test that checks only the arithmetic can
    /// see either.
    ///
    /// Carries the instantiation's canonical spelling so a failing build names what it refused.
    GenericValueTypeSlot(alloc::string::String),
    /// A TYPE COULD NOT BE LAID OUT BECAUSE OF ONE OF ITS FIELDS, so an allocation of it or an access
    /// to its fields has no size, offset or trace map to lower with.
    ///
    /// Carries the field (`Namespace.Type::field`) and its type, so a failing build names the
    /// declaration to look at rather than the opcode that met it.
    UnlaidField {
        /// The field, as `Namespace.Type::field`.
        field: alloc::string::String,
        /// The field's type, in this tier's canonical spelling.
        field_type: alloc::string::String,
    },
    /// A STRUCT's DECLARED PACKING OR SIZE LEAVES A VALUE OF THE METHOD's OFF ITS ALIGNMENT: an `int` at byte 1
    /// under `Pack = 1`. The back ends move a halfword and a word with one access, and an ARMv6-M core faults on
    /// one at such an address, so the method is refused rather than left to fault on some boards.
    ///
    /// Carries the value, as a clause: the field and the byte it lies at, or the type and its size.
    UnalignedValue(alloc::string::String),
    /// A `catch (T)` clause bound NO tag, so nothing in flight could ever match it and the handler
    /// would be silently dead.
    ///
    /// Named separately from `Unsupported(Throw)` because `throw` is not what this is about -- the
    /// clause is. Reporting it as a throw failure sends a reader to the throw lowering, which is not
    /// where the fault is. Same reasoning [`CilError::UnsupportedControlFlow`] carries one
    /// variant up: a refusal that names the wrong instruction is worse than one that names none.
    UnmatchableCatchType,
    /// An `ldind.ref` or `stind.ref` whose slot does not hold an object reference: the store's value
    /// is a `long`, a `double`, a struct or a small integer, or the load's address is a `ref` to one.
    ///
    /// These opcodes move one reference, which is one word on both targets, so lowering them would
    /// truncate a `long` or `double`, zero a `byte`'s neighbours, and read a word of a struct as an
    /// object -- silently. Earlier lcsc builds emitted them for every read and write through a
    /// `ref T` or `out T` (csc emits `ldobj`/`stobj !T`), so a stale assembly can still carry them.
    NonReferenceIndirect(Opcode),
}

/// Which control-flow shape a [`CilError::UnsupportedControlFlow`] refused.
///
/// One variant per refusing site, so a corpus census reads as a list of named defects rather
/// than a single total. Several are reachable only from CIL a C# compiler does not emit; the
/// ones that fire on ordinary source are the ones worth fixing, and telling them apart is what
/// this enum is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlFlowGap {
    /// A back-edge targets block 0 (the entry doubling as a loop header) while the entry also
    /// has more than one predecessor, or an argument is memory-backed (`ldarga`) or a promoted
    /// written reference. Block 0's parameters are the arguments, and its instruction stream --
    /// which lays those cells -- re-runs on every back-edge entry, so a loop-carried write
    /// through one would not persist across iterations.
    EntryLoopArgs,
    /// A block no edge reaches, so its locals have no predecessor to inherit from. (A trailing
    /// block after a `throw` or `ret` is handled as an `Unreachable` trap instead; this fires
    /// only where such a block is genuinely threaded.)
    NoPredecessor,
    /// A block whose first predecessor comes LATER in the listing and is not a merge, so the
    /// values it would inherit are not defined yet -- an irreducible back-edge.
    BackEdgeNotHeader,
    /// An `endfinally` terminating a block that is not inside a `finally` handler.
    EndfinallyOutsideFinally,
    /// The method uses an exception filter to select a handler
    /// (ECMA-335 1st ed II.18.4, Filter).
    ExceptionFilter,
    /// A branch, `leave` or `switch` target instruction that does not begin a basic block --
    /// a jump into the middle of one, which would need that block split.
    TargetNotBlockStart,
    /// A block with no terminator and no following block: control runs off the end of the method.
    RanOffEnd,
    /// A branch opcode [`control_flow::branch_kind`] does not classify.
    UnknownBranchOpcode,
    /// A synthesized trap leader needs the tag of a builtin exception the [`CallResolver`] does
    /// not supply, so the failure edge has nothing to dispatch on.
    NoBuiltinExceptionTag,
    /// An edge passes a different number of values than the block it reaches takes.
    ///
    /// The shape ordinary CIL reaches is a BRANCH INTO A HANDLER'S FIRST BLOCK. A catch handler or
    /// finally clause is entered only by the exception mechanism -- ECMA-335 (6th edition, I.12.4,
    /// rule 1) never permits a control transfer to enter one any other way -- so its first block
    /// takes the method's locals from the synthesized edge that routes an exception or a `leave` to
    /// it, and a branch into it passes none of them.
    EdgeArity {
        /// The block the edge reaches.
        target: EdgeTarget,
        /// The values the edge passes.
        passed: usize,
        /// The values the target block takes.
        takes: usize,
    },
}

/// The kind of block an [`ControlFlowGap::EdgeArity`] edge reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeTarget {
    /// The first block of a `catch` handler.
    CatchHandler,
    /// The first block of a `finally` handler.
    FinallyHandler,
    /// Any other block.
    Block,
}

impl core::fmt::Display for ControlFlowGap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ControlFlowGap::EntryLoopArgs => f.write_str(
                "a loop branches back to the method's first block, and that block has more than one \
                 predecessor or an argument whose address is taken or that is reassigned",
            ),
            ControlFlowGap::NoPredecessor => {
                f.write_str("a block that no edge reaches has no predecessor to inherit its locals from")
            }
            ControlFlowGap::BackEdgeNotHeader => f.write_str(
                "a block's first predecessor comes later in the method and is not a loop header, \
                 so the values it would inherit are not defined yet",
            ),
            ControlFlowGap::ExceptionFilter => {
                f.write_str("the method uses an exception filter, which this target cannot evaluate")
            }
            ControlFlowGap::EndfinallyOutsideFinally => {
                f.write_str("an `endfinally` ends a block that is not inside a `finally` handler")
            }
            ControlFlowGap::TargetNotBlockStart => f.write_str(
                "a branch, `leave` or `switch` targets an instruction in the middle of a block",
            ),
            ControlFlowGap::RanOffEnd => {
                f.write_str("control runs off the end of the method with no `ret` or `throw`")
            }
            ControlFlowGap::UnknownBranchOpcode => f.write_str("a branch opcode is not classified"),
            ControlFlowGap::NoBuiltinExceptionTag => f.write_str(
                "a trapping instruction needs a built-in exception's tag that this build does not \
                 supply",
            ),
            ControlFlowGap::EdgeArity { target, passed, takes } => {
                let unit = if *passed == 1 { "value" } else { "values" };
                match target {
                    EdgeTarget::CatchHandler | EdgeTarget::FinallyHandler => write!(
                        f,
                        "a branch enters the first block of a `{}` handler, passing {passed} {unit} \
                         where that block takes {takes}: a handler takes the method's locals from the \
                         exception mechanism, the only way in -- ECMA-335 (I.12.4) never permits a \
                         branch to enter a catch handler or finally clause",
                        if *target == EdgeTarget::CatchHandler { "catch" } else { "finally" },
                    ),
                    EdgeTarget::Block => {
                        write!(f, "an edge passes {passed} {unit} to a block that takes {takes}")
                    }
                }
            }
        }
    }
}

impl core::fmt::Display for CilError {
    /// What the lowering met, for the build's refusal: the control-flow shapes in words, and every
    /// other error by its name and contents.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CilError::UnresolvedCallTo(name) => write!(f, "could not resolve the call to {name}"),
            CilError::UnsupportedControlFlow(gap) => write!(f, "{gap}"),
            CilError::UnalignedValue(value) => write!(
                f,
                "{value}; some of the processors that this build's code runs on cannot read it there",
            ),
            other => write!(f, "{other:?}"),
        }
    }
}

/// What a `call`'s target is, recovered from its metadata token by a [`CallResolver`].
#[derive(Clone)]
pub enum CallTarget {
    /// A method within this program, by function index -- lowered to a direct call.
    Internal(u32),
    /// A recognized BCL method, lowered to a backend intrinsic instead of a call.
    Intrinsic(Intrinsic),
    /// A managed method in another assembly (a BCL/library method with no intrinsic lowering), by its
    /// stable cross-assembly symbol -- lowered to an extern call the own linker resolves against the
    /// library object that defines it. `None` on the flat (linker-free) path.
    External(Box<str>),
}

/// A BCL method the AOT lowers specially rather than as a managed call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intrinsic {
    /// `System.Diagnostics.Debug.WriteLine(string)` -> semihosting output.
    DebugWriteLine,
    /// `System.Console.WriteLine(int)` -> a decimal int written over semihosting.
    ConsoleWriteLineInt,
    /// `System.String::op_Equality(string, string)` -> an ordinal length-then-content compare.
    StringEquals,
    /// `System.Object::.ctor()` -- the implicit base constructor a derived constructor chains to.
    /// A no-op: the object header is the runtime allocator's, and there is no managed base state.
    ObjectCtor,
    /// `System.Array::GetLength(int)` -- a dimension's length, read from the array header
    /// (`[array + dim*4]`: dim0 at +0, dim1 at +4; for a 1-D array dimension 0 is the length).
    ArrayGetLength,
    /// `System.String::Concat(string, string)` -- what `a + b` emits; allocates and fills a new blob.
    StringConcat,
    /// `System.Int32::ToString()` -- formats the receiver int as its decimal string.
    IntToString,
    /// `System.Runtime.CompilerServices.RuntimeHelpers::InitializeArray(Array, RuntimeFieldHandle)`, which a C# compiler calls for an array of
    /// constants: the array's bytes, copied from the ones that the field has in the image.
    InitializeArray,
}

/// What the lowering needs about a `call` target: how many arguments to pop, whether it
/// yields a value, and what it resolves to.
pub struct CallInfo {
    /// The number of arguments the callee takes (popped from the evaluation stack).
    pub args: usize,
    /// Whether the call pushes a return value onto the stack.
    pub has_result: bool,
    /// The result's [`MirType`] when `has_result` (so a value-type return types correctly);
    /// `None` falls back to `int32`.
    pub result_type: Option<MirType>,
    /// Whether the callee takes a receiver -- already counted in [`Self::args`], and needed on its
    /// own to answer ONE question the count cannot: whether a pending `ldloca` address is the
    /// RECEIVER or an ordinary `ref`/`out` ARGUMENT.
    ///
    /// **THE TWO GO IN DIFFERENT PLACES AND THE DIFFERENCE IS SILENT.** A receiver is prepended at
    /// argument 0; an argument belongs at the evaluation-stack depth it was recorded at. Assuming
    /// the first for a STATIC callee reorders the operands of every `Foo(x, out s)` -- the byref
    /// arrives where `x` was expected -- and nothing refuses, because both are one word wide and
    /// the arity still matches.
    pub has_this: bool,
    /// The resolved target.
    pub target: CallTarget,
}

/// What a `[DllImport]` P/Invoke `call` resolves to -- enough for the lowering to emit the import call
/// AND marshal its arguments (strings to native buffers, bool result normalized).
pub struct PInvokeCall {
    /// The unmanaged import symbol (the `DllImport` entry point).
    pub import: Box<str>,
    /// Per parameter (in order), whether it is a managed `string` -- so the lowering marshals it to a
    /// native `char*` via the runtime helper instead of passing the ObjectRef. Its length is the
    /// argument count.
    pub param_is_string: Vec<bool>,
    /// The result [`MirType`], or `None` for a `void` import.
    pub result_type: Option<MirType>,
    /// Whether the result is a `bool` (normalized to 0/1 after the call).
    pub result_is_bool: bool,
    /// The `CharSet` as the marshal helper's encoding selector: 0 = Ansi, 1 = Unicode.
    pub charset: u8,
}

/// The runtime helper that transcodes a managed string to a native NUL-terminated buffer (in a per-call
/// arena), selected by CharSet: `(objref, charset) -> char*`. Emitted as a P/Invoke (a `CallNative`).
const PINVOKE_STR_TO_NATIVE: &str = "lamella_pinvoke_str_to_native";
/// The runtime helper that frees the per-call arena of marshaled buffers, once, after the import returns.
const PINVOKE_FRAME_END: &str = "lamella_pinvoke_frame_end";

/// Resolves a `call`'s metadata token to a [`CallInfo`]. The lowering owns this seam; the
/// implementation (over `lamella-metadata`) lives in the caller, so CIL->MIR lowering
/// needs no metadata of its own and stays testable against a mock.
pub trait CallResolver {
    /// Native links with two-pass exception handling supply the table
    /// in which the outlined tests are assigned function indices.
    fn exception_tests(&self) -> Option<&ExceptionTests> {
        None
    }

    /// A direct call to ValueType.Equals takes a boxed receiver, as a method of a class does
    /// (ECMA-335 6th ed II.13.3).
    fn calls_value_type_equals(&self, _operand: &Operand) -> bool {
        false
    }

    /// Resolves a `call`'s operand (its metadata token) to a [`CallInfo`], or `None` if
    /// the target is unknown or unsupported.
    fn resolve(&self, operand: &Operand) -> Option<CallInfo>;

    /// The member as written in the caller's metadata, for a failed lookup.
    fn call_name(&self, _operand: &Operand) -> Option<alloc::string::String> {
        None
    }

    /// Resolves the operand of a `call` to a virtual method that [`resolve`](Self::resolve) has no answer for, because no table
    /// holds what overrides the method. A `call` runs the method itself (ECMA-335 6th ed III.3.19, call - call a method), so it can
    /// be made all the same. A `callvirt` cannot, and is refused. Defaults to `None`.
    fn resolve_exact(&self, _operand: &Operand) -> Option<CallInfo> {
        None
    }

    /// Resolves an `ldstr`'s operand (a `#US` user-string token) to the string's UTF-16 CODE UNITS,
    /// or `None`. Defaults to `None` for resolvers that handle only calls.
    ///
    /// Units, not bytes, and not a Rust `String`: the `#US` heap is UTF-16 and so is a managed
    /// string, so a lone surrogate survives this path intact. Whichever storage encoding a backend
    /// then chooses is its own decision, made on units it received losslessly.
    fn user_string(&self, _operand: &Operand) -> Option<Box<[u16]>> {
        None
    }

    /// The byte offset of a field (an `ldfld`/`stfld` operand token) within its declaring
    /// value type's layout. Defaults to `None`.
    fn field_offset(&self, _operand: &Operand) -> Option<u32> {
        None
    }

    /// Whether this store sets Thread.IsBackground.
    fn is_thread_background(&self, _operand: &Operand) -> bool {
        false
    }

    /// The MIR type of a field (an `ldfld` operand token), so the lowering types the loaded
    /// value -- a reference field reads an `ObjectRef` (a chained `a.Next.V` then dereferences
    /// it), not an `int`. Defaults to `None` (the lowering falls back to `int32`).
    fn field_type(&self, _operand: &Operand) -> Option<MirType> {
        None
    }

    /// The field that an `ldfld` or an `ldsfld` operand names, as `(Namespace.Type::field, the field's type)`, when
    /// it is a structure that no value can have the type of ([`Self::field_type`] is `None`). An instruction that
    /// moves it whole is then refused. Its parts are used by their addresses. Defaults to `None`.
    fn unmovable_field(
        &self,
        _operand: &Operand,
    ) -> Option<(alloc::string::String, alloc::string::String)> {
        None
    }

    /// The stack-cell shape of a value type (an `initobj` type-operand token), from its layout: its
    /// size in bytes, which of its words hold object references, AND its alignment in bytes.
    /// Defaults to `None`.
    ///
    /// **ONE CALL RATHER THAN TWO, AND THAT IS THE WHOLE REASON IT IS SHAPED THIS WAY.** These were
    /// a size alone, and the trace map went unasked -- so a struct local holding a live reference
    /// was laid with the right number of bytes and no GC map, and the reference was collectable
    /// while live on a mark-compact heap. Two calls are two chances to ask only the first.
    fn value_type_cell(&self, _operand: &Operand) -> Option<(u32, lamella_ir::RefWords, u32)> {
        None
    }

    /// The value that `body` holds or reaches into and that a struct's declared packing or size leaves at an
    /// address its width does not divide, as a clause that names it ([`CilError::UnalignedValue`]). Defaults to
    /// `None`: a resolver with no types has no layouts.
    fn unaligned_value(&self, _body: &MethodBodyImage) -> Option<alloc::string::String> {
        None
    }

    /// The field that stops the layout of the type an operand allocates or reads -- a `newobj`
    /// constructor, or an `ldfld`/`stfld`/`ldflda` field -- as `(Namespace.Type::field, the field's
    /// type)`, so a refusal can name the declaration rather than the opcode. Defaults to `None`,
    /// which leaves the refusal unnamed.
    fn unlaid_field(
        &self,
        _operand: &Operand,
    ) -> Option<(alloc::string::String, alloc::string::String)> {
        None
    }

    /// Whether a field (an `ldfld`/`stfld` operand token) is declared on a REFERENCE type, so its
    /// instance can be null and the access is a null-deref candidate. A field on a value type (a
    /// struct) is excluded -- the "object" is a struct value/address, never null. Defaults to
    /// `false` (a resolver with no type hierarchy makes no null-deref leaders).
    fn field_on_reference_type(&self, _operand: &Operand) -> bool {
        false
    }

    /// Whether this call lowers to the `System.Array::GetLength(int)` intrinsic, which reads the
    /// length out of the array header at `[array + dim*4]` -- so it dereferences null exactly as
    /// `ldfld` does and needs the same hoisted check.
    ///
    /// ASKED THROUGH [`CallResolver::resolve`] SO IT CANNOT DISAGREE WITH THE LOWERING. The obvious
    /// implementation -- resolve the token and test the method's name -- would be a SECOND statement
    /// of a condition the resolver already makes, and a narrower one: that intrinsic is selected only
    /// for a cross-assembly `MethodKind::Reference`, because corlib's own `GetUpperBound` calls
    /// `GetLength` with a PARAMETER and must keep the real body. A gate written to the name would
    /// have made a trap leader for a call the lowering does not treat as the intrinsic at all. Asking
    /// for the resolved TARGET asks the one question that matters, and there is no second condition
    /// to keep in step.
    fn array_length_read(&self, operand: &Operand) -> bool {
        matches!(
            self.resolve(operand),
            Some(CallInfo {
                target: CallTarget::Intrinsic(Intrinsic::ArrayGetLength),
                ..
            })
        )
    }

    /// The symbol of the method that a call of `System.Array::GetLength(int)` names ([`Self::array_length_read`]), for a call that no
    /// constant stands directly before. `None`, the default, where the build has no class library to link the call to.
    fn array_length_method(&self, _operand: &Operand) -> Option<Box<str>> {
        None
    }

    /// The value type a `newobj` constructs, named by its constructor token: the declaring
    /// type's [`MirType::ValueType`] (with size), so the lowering can allocate the instance.
    /// `None` for a reference type (use [`CallResolver::newobj_reference_layout`]).
    fn newobj_value_type(&self, _operand: &Operand) -> Option<MirType> {
        None
    }

    /// The scalar a `newobj` of a value type leaves on the evaluation stack, named by its constructor
    /// token, when the type's value is one scalar rather than its fields: `System.IntPtr` and
    /// `System.UIntPtr`, whose value is the native int. The construction still runs through the
    /// one-word instance [`CallResolver::newobj_value_type`] lays out (the constructor's `this`), and the
    /// lowering then reads the scalar out of it. `None` for every other type, whose value is the
    /// instance itself.
    fn newobj_scalar(&self, _operand: &Operand) -> Option<MirType> {
        None
    }

    /// The layout of the reference type a `newobj` constructs, named by its constructor token:
    /// its identity, payload size, and reference-field offsets (the GC trace map), so the
    /// lowering can allocate the object on the heap. `None` for a value type or unresolved type.
    fn newobj_reference_layout(&self, _operand: &Operand) -> Option<ReferenceLayout> {
        None
    }

    /// The heap layout of a delegate type a `newobj` builds, or `None` if the operand is not a
    /// delegate constructor. A delegate (`_target` at offset 0, `_methodPtr` at offset 4) is
    /// special-cased: the lowering allocates it and stores the two ctor args directly, skipping the
    /// bodyless `Delegate(object, native int)` ctor. Defaults to `None`.
    fn newobj_delegate(&self, _operand: &Operand) -> Option<ReferenceLayout> {
        None
    }

    /// Resolves a delegate allocation for emission. Constructed delegates require a descriptor
    /// with their inherited virtual slots before an object can carry their type handle.
    fn delegate_allocation(&self, operand: &Operand) -> Result<Option<ReferenceLayout>, CilError> {
        Ok(self.newobj_delegate(operand))
    }

    /// Whether the delegate constructor binds the receiver of this instance method.
    fn delegate_binds_receiver(&self, _method: &Operand, _constructor: &Operand) -> bool {
        false
    }

    /// Whether the delegate constructor binds the first argument of this static method, as it does for an extension method.
    fn delegate_binds_first_argument(&self, _method: &Operand, _constructor: &Operand) -> bool {
        false
    }

    /// Which [`StringCtorForm`] a `newobj` names, or `None` for any other constructor.
    fn newobj_string_ctor(&self, _operand: &Operand) -> Option<StringCtorForm> {
        None
    }

    /// The number of arguments and the optional return type of a managed
    /// static method pointer call. Refuse an unknown calling convention.
    fn static_calli_signature(&self, _operand: &Operand) -> Option<(usize, Option<MirType>)> {
        None
    }

    /// A delegate `Invoke` a `callvirt` names: its explicit argument count (the signature params,
    /// excluding the delegate receiver) and the MIR type of its result (`None` for a void `Invoke`), or
    /// `None` if the call is not a delegate `Invoke`. The lowering loads `_methodPtr` and calls it
    /// indirectly. The result type comes from the `Invoke` SIGNATURE rather than being assumed: an
    /// `ObjectRef` result recorded as an integer is a root the GC stack map does not contain, which is
    /// the same defect [`mir_type`]'s generic-instantiation arm exists to prevent. Defaults to `None`.
    ///
    /// [`mir_type`]: crate::resolver
    fn delegate_invoke_args(&self, _operand: &Operand) -> Option<(usize, Option<MirType>)> {
        None
    }

    /// The [`PInvokeCall`] a `call` resolves to if its method is a `[DllImport]` P/Invoke (the import
    /// symbol, per-parameter string-ness, result type/bool-ness, and CharSet), or `None` for an ordinary
    /// call. The lowering emits an [`Inst::PInvoke`] (rewritten to a `CallNative` to the symbol),
    /// marshaling string arguments through the runtime helper. A P/Invoke method has no managed body, so
    /// it is intercepted here BEFORE the normal call resolution. Defaults to `None`.
    fn pinvoke_call(&self, _operand: &Operand) -> Option<PInvokeCall> {
        None
    }

    /// The element of an array a `newarr` allocates, named by its element-type token: the array
    /// type's identity (for the emitted TypeDesc) and the element's size in bytes (so the lowering
    /// sizes `4 + length*element_size`). Defaults to `None` (the lowering cannot allocate it).
    fn array_element(&self, _operand: &Operand) -> Option<ArrayElement> {
        None
    }

    /// The 2-D rectangular-array operation a `newobj`/`call` operand names -- the `int[,]::.ctor`,
    /// `Get`, or `Set` pseudo-method on an array TypeSpec of rank 2 (rectangular arrays go through
    /// `System.Array` calls, not the `szarray` opcodes), or `None` if the operand is not one. The
    /// resolver recognizes it by decoding the operand's MemberRef parent (a TypeSpec) as an array
    /// signature. Defaults to `None`.
    fn array_2d_op(&self, _operand: &Operand) -> Option<Array2DOp> {
        None
    }

    /// The rank-N (N>=3) rectangular-array operation a `newobj`/`call` operand names -- the
    /// `int[,,]::.ctor`/`Get`/`Set` pseudo-method on an array TypeSpec of rank >= 3, or `None`. The 2-D
    /// forms go through [`array_2d_op`]; this recognizes rank >= 3 the same way (decoding the operand's
    /// MemberRef parent as an array signature), the rank driving how many indices/dimensions to pop.
    /// Defaults to `None`.
    fn array_md_op(&self, _operand: &Operand) -> Option<ArrayMDOp> {
        None
    }

    /// A static field (an `ldsfld`/`stsfld` operand token) as `(owner, byte offset)`: whose
    /// static region it lives in -- this assembly's own, or a referenced assembly's for a field
    /// `MemberRef` -- and its offset within THAT region (the owner's dense slot numbering).
    /// Defaults to `None`.
    fn static_field_offset(&self, _operand: &Operand) -> Option<(StaticOwner, u32)> {
        None
    }

    /// The INITIALIZATION THUNK to call before a trigger site, when the type the site names demands
    /// precise timing. `None` means no check is emitted, and it covers two cases the caller must not
    /// try to tell apart itself: the type has no initializer, or the type's initializer is
    /// `beforefieldinit` (so it may run early and the site is free).
    ///
    /// A type declared by ANOTHER assembly answers [`TypeInitThunk::Extern`] rather than `None`: its
    /// thunk is a function in the declaring assembly's own object, so this build names it by symbol
    /// instead of by index. That is not an optional refinement -- the program's startup stops
    /// chaining a referenced precise `.cctor` exactly because a trigger now owns it, so a site that
    /// answered `None` here would leave the initializer with no caller at all.
    ///
    /// `trigger` says which of ECMA-335 I.8.9.5's four rules the site is, because the same token
    /// tables serve sites that do and do not trigger -- an ordinary instance `call` names a method
    /// exactly like a static one does. Deciding that here rather than at the call site keeps the rule
    /// in one place: it has four cases across three opcodes, and a rule with several implementations
    /// gains a new case in none of them.
    ///
    /// Defaults to `None`, which is the eager tier's behavior -- a lowering that never asks runs
    /// every initializer from the startup chain instead, which is conformant only for the relaxed
    /// types.
    fn type_init_thunk(&self, _operand: &Operand, _trigger: InitTrigger) -> Option<TypeInitThunk> {
        None
    }

    /// A runtime method defined in this assembly has no managed body to inspect.
    fn is_local_runtime_method(&self, _operand: &Operand) -> bool {
        false
    }

    /// How a FIELD is stored when it is narrower than a word, as the extension a load of it applies:
    /// [`Self::sub_word_scalar`]'s question, asked of the field a `ldfld`/`stfld` token names. A
    /// `bool`, `byte`, `sbyte`, `char`, `short` or `ushort` field, an enum field over one of those,
    /// and a `T` field whose argument is one of those all answer, so `ldfld`/`stfld` lower to the
    /// width-exact [`Inst::FieldLoadNarrow`]/[`Inst::FieldStoreNarrow`]: such fields sit at
    /// unaligned offsets in the natural layout, and a word-wide store would stomp the neighbors.
    /// `None` for a word-or-wider field. Defaults to `None`.
    fn field_narrow(&self, _operand: &Operand) -> Option<ConvKind> {
        None
    }

    /// Native object files exchange exception objects across assembly boundaries.
    /// A flat image carries a message and builds a temporary object in the handler.
    fn carries_exception_objects(&self) -> bool {
        false
    }

    /// Whether constructing this exception has no effects if the object is discarded.
    /// The caller must also prove that no handler observes or rethrows it.
    fn can_omit_exception_ctor(&self, _operand: &Operand) -> bool {
        false
    }

    /// Returns the type tag for an exception constructor or a catch type.
    /// A throw and a catch in different assemblies must agree on this value.
    fn exception_tag(&self, _operand: &Operand) -> Option<u32> {
        None
    }

    /// In a flat image, where the message argument of an exception constructor sits on the evaluation stack,
    /// counted from the top (`1` = the topmost operand), for the throw that is about to consume it.
    /// `None` when there is no message to put in flight.
    ///
    /// The arguments stay on the stack until the adjacent `throw` ends the block.
    /// The constructor's first argument is therefore the deepest of them.
    /// `new E(message)` puts it at depth 1, `new E(message, inner)` at depth 2.
    ///
    /// **AN IMPLEMENTATION MUST ANSWER ONLY FOR A CONSTRUCTOR THAT WOULD HAVE STORED THAT ARGUMENT
    /// AS THE MESSAGE**, because on this path no constructor runs: nothing downstream can discover
    /// that `class E : Exception { E(string code) : base("fixed") {} }` meant something else by it,
    /// and answering `code` there would be a wrong message that reads exactly like a right one.
    /// Defaults to `None`.
    fn exception_message_argument(&self, _operand: &Operand) -> Option<u32> {
        None
    }

    /// The payload byte offset of `System.Exception::_message` in this world, or `None` when the
    /// corlib in force declares no such field.
    ///
    /// Layout starts with the base class, so the field has the same offset
    /// in every exception type.
    fn exception_message_offset(&self) -> Option<u32> {
        None
    }

    /// Whether a `catch` clause's type token is a universal catch -- `System.Exception` (or
    /// `System.Object` for a typeless `catch {}`) -- which matches any in-flight exception, so the
    /// dispatch tests the tag for nonzero rather than an exact value. Defaults to `false`.
    fn is_catch_all_type(&self, _operand: &Operand) -> bool {
        false
    }

    /// The set of tags a `catch (T)` clause matches: `T`'s own tag plus the tags of every type
    /// that derives from `T` (a thrown subtype the catch must take). The default is exact-match
    /// only -- just `T`'s tag -- so a resolver with no type hierarchy keeps the original behavior;
    /// the metadata resolver adds in-program subtypes by walking `extends`. (BCL subtypes live in
    /// another assembly and are added later from the compiler's emitted base-chain vectors.)
    fn subtype_tags(&self, operand: &Operand) -> Vec<u32> {
        self.exception_tag(operand).into_iter().collect()
    }

    /// Returns the layout for an exception type. Flat images use the catch type
    /// for a temporary object. Native runtime methods use the type they raise.
    fn catch_binding_layout(&self, _operand: &Operand) -> Option<ReferenceLayout> {
        None
    }

    /// The type HANDLES a `castclass T` accepts: `T`'s own handle plus the handles of every
    /// in-program type that derives from `T` (a subtype the cast must also accept). Each handle
    /// names a TypeDesc to compare the cast object's runtime type against. Empty by default; the
    /// metadata resolver walks `extends`. (BCL subtypes are not enumerable here, so a cast to a BCL
    /// base accepts only the exact type for now.)
    fn cast_subtype_handles(&self, _operand: &Operand) -> Vec<TypeHandle> {
        Vec::new()
    }

    /// For a `castclass T` where T is an in-program TypeDef, T's handle -- the cast lowers to a base-
    /// pointer chain scan of the object's TypeDesc instead of per-subtype compares. `None` for a BCL
    /// TypeRef target (which uses [`cast_subtype_handles`]). `None` by default; the metadata resolver fills it.
    fn cast_target_chain(&self, _operand: &Operand) -> Option<TypeHandle> {
        None
    }

    /// Whether an object can be of a class below the operand's class that this build does not see. A
    /// library's own class, in that library's code, is one: an assembly that is linked with the library
    /// later may extend it. [`Self::cast_subtype_handles`] is then not the whole set, and the object's
    /// chain of base classes answers.
    fn cast_target_may_be_extended_elsewhere(&self, _operand: &Operand) -> bool {
        false
    }

    /// The tag of a `catch` clause's class when the clause asks the program's matcher for it
    /// ([`DispatchMatch::Matcher`]) instead of comparing its own list: in a library's own object, for a class that
    /// another assembly can derive from; in a program's object that lays the matchers, for a class whose whole list is
    /// long. `None` for every other clause.
    fn catch_matcher(&self, _operand: &Operand) -> Option<u32> {
        None
    }

    /// The constructed class that a cast or a type test names, where a type below it may exist: the
    /// object's chain of base classes answers then. `None` where the class stands alone, which one
    /// comparison with [`Self::cast_subtype_handles`]'s only handle answers, and for any other target.
    ///
    /// Comparing with each type below it would name every one of their descriptors, and a descriptor
    /// that an instruction names stays in the image with all that it names in turn.
    fn constructed_cast_chain(&self, _operand: &Operand) -> Option<TypeHandle> {
        None
    }

    /// The initial data of the static field that the operand names, where the program file has some for it (ECMA-335 6th ed II.16.3). A C#
    /// compiler keeps the elements of a constant array in such a field, and the bytes of a `u8` literal. `None` for every other field.
    fn field_data(&self, _operand: &Operand) -> Option<Box<[u8]>> {
        None
    }

    /// Whether only its type's initializer may write the field that the operand names (`readonly`).
    fn field_is_init_only(&self, _operand: &Operand) -> bool {
        false
    }

    /// The descriptor of a type named by `ldtoken` (ECMA-335 6th ed III.4.17).
    fn runtime_type_handle(&self, _operand: &Operand) -> Option<TypeHandle> {
        None
    }

    /// The answer to `typeof(target).IsAssignableFrom(typeof(source))` when
    /// both types and the two methods can be identified at compile time.
    fn type_literal_assignability(
        &self,
        _target: &Operand,
        _source: &Operand,
        _get_type: &Operand,
        _test: &Operand,
    ) -> Option<bool> {
        None
    }

    /// An array literal also needs the descriptor of every inner array.
    fn runtime_array_type(&self, _operand: &Operand) -> Option<Box<(u32, ArrayElement)>> {
        None
    }

    /// The interface table tag for a type test. A methodless interface has a membership entry.
    fn cast_interface_tag(&self, _operand: &Operand) -> Option<u32> {
        None
    }

    /// For a generic collection interface, the vector type that also satisfies it
    /// (ECMA-335 I.8.9.1). Ordinary implementations still use their interface table.
    fn vector_interface_test(&self, _operand: &Operand) -> Option<ArrayCastTest> {
        None
    }

    /// Whether an exact membership tag would miss a conversion allowed by interface variance
    /// (ECMA-335 6th ed I.8.7.1, rule 8).
    fn variant_marker_cast(&self, _operand: &Operand) -> bool {
        false
    }

    /// The exception tag of a BUILTIN throwable named directly (no token), so a synthesized check
    /// can raise it -- e.g. `System.IndexOutOfRangeException` from an array bounds check. The tag
    /// matches a `catch` that names the same type. Defaults to `None`.
    fn builtin_exception_tag(&self, _namespace: &str, _name: &str) -> Option<u32> {
        None
    }

    /// The heap layout for `box`/`unbox.any` of the value type named by the operand token: the
    /// boxed payload's size (the value's width) and reference-offset map, with the type's identity
    /// (its TypeDesc, which IS the box's type identity per the GC ABI -- payload is value bytes
    /// only, no type tag). Defaults to `None`.
    fn boxed_layout(&self, _operand: &Operand) -> Option<ReferenceLayout> {
        None
    }

    /// The fields of a core-library nullable and the box of its underlying type. An operand
    /// recognized as nullable must have a complete layout before it can be converted.
    fn nullable_layout(&self, _operand: &Operand) -> Result<Option<NullableLayout>, CilError> {
        Ok(None)
    }

    /// The type HANDLES an `unbox`/`unbox.any` to the operand type ACCEPTS -- the descriptors a boxed
    /// value may legally carry for the cast to succeed (III.4.32, III.4.33).
    ///
    /// A SET rather than the operand's own handle, because of the enum/underlying interchange: an
    /// enum unboxes as itself, as any enum sharing its EXACT underlying primitive, and as that
    /// primitive. Comparing one handle would reject all of those, which .NET accepts -- so this is
    /// not `boxed_layout().handle`.
    ///
    /// Empty by default, and an empty set means "emit no check" -- the pre-existing behaviour, so a
    /// resolver that does not implement this is no worse off than before.
    fn unbox_accepted_handles(&self, _operand: &Operand) -> Vec<TypeHandle> {
        Vec::new()
    }

    /// The primitive element code for unboxing in a library that can receive boxes
    /// from assemblies linked after it.
    fn linked_unbox_kind(&self, _operand: &Operand) -> Option<u8> {
        None
    }

    /// How a `castclass`/`isinst` tests an ARRAY target, or `None` when the target is not an array
    /// type this can decide. Defaults to `None`, which keeps the pre-existing behaviour: `isinst`
    /// refuses the build and `castclass` emits no check.
    fn array_cast_test(&self, _operand: &Operand) -> Option<ArrayCastTest> {
        None
    }

    /// Returns the storage size in bytes of a primitive or pointer on the target.
    /// The operand can name a primitive in another assembly or describe a pointer
    /// in a TypeSpec signature. The default implementation returns `None`.
    ///
    /// SEPARATE FROM [`Self::value_type_cell`] BECAUSE A STACK TYPE IS NOT A SIZE. Every other
    /// cross-assembly primitive question here answers a [`MirType`], and `Boolean`, `Byte`, `Char`
    /// and `Int16` all answer `I32` -- correct for the stack and wrong by a factor of four for
    /// `sizeof`. This answers storage width, so it cannot be served by widening one of those.
    fn primitive_sizeof(&self, _operand: &Operand) -> Option<u32> {
        None
    }

    /// The MIR type a `box`/`unbox.any` value type lowers to: `i32` for a sub-word or 32-bit scalar,
    /// `f32`/`i64`/`f64` for the wider scalars, the underlying integer for an enum, a native integer for `IntPtr` and
    /// `UIntPtr`, or a `ValueType` for a struct: the type that [`Self::type_operand_mir`] gives a value type. Used to
    /// type the `unbox.any` result so a multi-word scalar reads its full width. Defaults to None.
    fn boxed_value_type(&self, _operand: &Operand) -> Option<MirType> {
        None
    }

    /// The [`MirType`] of a type-token operand (`ldobj`/`stobj`/`ldelem`/`stelem` `<T>`): a scalar
    /// for a `System` primitive, the underlying int for an enum, a `ValueType` for a struct, else
    /// `ObjectRef` for a reference type. Distinguishes a whole-struct copy from a scalar element
    /// load/store. Defaults to None.
    fn type_operand_mir(&self, _operand: &Operand) -> Option<MirType> {
        None
    }

    /// How a value of this type token is STORED when it is narrower than a word -- a 1- or 2-byte
    /// primitive, or an enum over one -- as the extension a load of it applies. `None` for every
    /// other type, which a whole-word access reads and writes right.
    ///
    /// [`Self::type_operand_mir`] cannot carry this: every integer narrower than a word is `I32`
    /// there, which is right for the stack and wrong by up to three bytes for memory. An access
    /// that sized itself by that type read three neighbors of a byte and wrote over them.
    /// Defaults to `None`, the whole-word access every token-form load and store made before.
    fn sub_word_scalar(&self, _operand: &Operand) -> Option<ConvKind> {
        None
    }

    /// The vtable slot a virtual `callvirt` target dispatches through: its index in its declaring
    /// type's vtable (the same index across the hierarchy, so the receiver's runtime-type vtable at
    /// this slot is the override to call). `None` for a non-virtual target, or one this resolver
    /// cannot place (an interface/abstract method, or a cross-module ref) -- dispatched directly.
    /// Defaults to None (direct dispatch everywhere).
    fn virtual_slot(&self, _operand: &Operand) -> Option<usize> {
        None
    }

    /// The type that declares a virtual `callvirt` or `ldvirtftn` target, as the handle its
    /// descriptor is named by: only a receiver of that type, or of a type deriving from it, can
    /// reach the call, so a link keeps the slot's method in those descriptors alone. `None` when
    /// this resolver cannot name the type, and the slot is then kept in every descriptor that has
    /// it. Defaults to `None`.
    fn virtual_declaring_type(&self, _operand: &Operand) -> Option<TypeHandle> {
        None
    }

    /// Whether a `box` of this type token is a NO-OP -- the value on the stack is already an object
    /// reference and no allocation happens.
    ///
    /// ECMA-335 III.4.1: boxing a REFERENCE type yields the reference unchanged. csc emits `box !0`
    /// inside a generic body because `T` may be a value type at SOME instantiation; at a reference
    /// instantiation there is nothing to box, and the resolver is the only thing that knows which
    /// instantiation is in force.
    ///
    /// Defaults to `false`, which is the conservative answer: the caller then takes the ordinary
    /// path, and a type that cannot be laid out refuses `BadOperand` rather than silently skipping
    /// an allocation.
    fn box_is_noop(&self, _operand: &Operand) -> bool {
        false
    }

    /// Whether `unbox.any` of this type token is a `castclass` -- the token names a REFERENCE type
    /// once the instantiation in force is applied.
    ///
    /// ECMA-335 III.4.33 gives `unbox.any` two meanings, chosen by its operand: at a value type it
    /// unboxes, and at a reference type it is `castclass`, so the object comes back as itself and
    /// a null comes back null. csc writes `unbox.any !0` for every `(T)o` in a generic body because
    /// `T` may be either, which leaves the choice to the resolver, the one component that knows the
    /// instantiation.
    ///
    /// It is the question [`Self::box_is_noop`] answers from the other direction, so by default it
    /// takes that answer.
    fn unbox_is_castclass(&self, operand: &Operand) -> bool {
        self.box_is_noop(operand)
    }

    /// What a cast to a TYPE PARAMETER checks against once the instantiation in force is applied:
    /// `castclass !0`, and `unbox.any !0` at a reference type. `None` for every other operand, and
    /// the cast questions are then asked of the operand itself.
    ///
    /// Every question a cast asks is asked of a token, and a bare `!0` names no type, so it
    /// answers none of them. Defaults to `None`, which leaves such a cast with no check.
    fn closed_cast_target(&self, _operand: &Operand) -> Option<ClosedCastTarget> {
        None
    }

    /// The interface-method identity tag a `callvirt` on an INTERFACE method dispatches through (the
    /// receiver type's itable is searched for it). `None` for a non-interface target -- which then
    /// falls to [`virtual_slot`](Self::virtual_slot) or a direct call. Defaults to None.
    fn interface_call_tag(&self, _operand: &Operand) -> Option<u32> {
        None
    }

    /// Whether the vector helper or the array descriptor supplies this method.
    /// A resolver without a descriptor leaves the call unchecked.
    fn array_implements(&self, _tag: u32) -> bool {
        true
    }

    /// Where a `constrained. T` prefix names a value type that ITSELF provides the method the
    /// following `callvirt` names, the implementation to call -- directly, on the byref receiver,
    /// with no box (ECMA-335 4th ed, III.2.1's first case).
    ///
    /// `constrained` is the prefix's type token and `method` the `callvirt`'s method token, which
    /// names the BASE declaration (`object::ToString()`); the answer is T's override of it, so the
    /// returned target differs from what [`resolve`](Self::resolve) gives for the same operand.
    ///
    /// `None` means T inherits the method, and the lowering then takes ECMA-335 4th ed III.2.1's
    /// second case: dereference the byref, BOX the value, and dispatch on the boxed object. That is
    /// also the default. Boxing reaches the same implementation through the object's TypeDesc, but on
    /// a COPY: where T implements the method itself and the implementation changes its own receiver,
    /// the change lands in the box rather than in the caller's value.
    /// [`constrained_implementation_unbound`](Self::constrained_implementation_unbound) is how a
    /// resolver says that a box would be such a copy, and the lowering then refuses the call.
    fn constrained_call(&self, _constrained: &Operand, _method: &Operand) -> Option<CallInfo> {
        None
    }

    /// Whether `constrained`'s type implements `method` itself while
    /// [`constrained_call`](Self::constrained_call) bound no direct call to that implementation, so
    /// that boxing would run it on a copy where ECMA-335 4th ed, III.2.1 runs it on the original
    /// value. The lowering refuses such a call rather than box it. Defaults to `false`.
    fn constrained_implementation_unbound(&self, _constrained: &Operand, _method: &Operand) -> bool {
        false
    }

    /// Whether a `constrained.` call selects the value type's own class-virtual override or
    /// interface implementation, rather than an inherited `System.Object`, `System.ValueType`
    /// or `System.Enum` method (ECMA-335 4th ed III.2.1). Enums declare no methods of their own
    /// (II.14.3). This classification is independent of direct binding and controls the receiver's
    /// initialization check. Defaults to `false`, where only a direct binding counts.
    fn constrained_runs_own_method(&self, _constrained: &Operand, _method: &Operand) -> bool {
        false
    }
}

/// These constructors produce a variable-length string at the `newobj` instruction
/// (ECMA-335 III.4.21). The constructor arguments determine the allocation size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringCtorForm {
    /// `String(char c, int count)` repeats a UTF-16 code unit.
    Repeat,
    /// `String(char[] value)` -- every code unit in the array.
    WholeArray,
    /// `String(char[] value, int startIndex, int length)` -- a window of it.
    Window,
}

/// The layout of a reference type a `newobj` allocates: its identity ([`TypeHandle`]), payload
/// size in bytes, and the byte offsets of its reference fields within the payload (the GC map).
#[derive(Clone)]
pub struct ReferenceLayout {
    /// The reference type's identity, for the emitted TypeDesc.
    pub handle: TypeHandle,
    /// The object's payload size in bytes.
    pub size: u32,
    /// The byte offsets of the fields holding an `ObjectRef`/`&`, for the collector to trace.
    pub reference_offsets: Vec<u32>,
}

/// The storage involved in converting a nullable value to or from an object reference.
pub struct NullableLayout {
    /// The inline nullable, including its reference map.
    pub slot: MirType,
    /// The byte offset of the Boolean presence field.
    pub has_value: u32,
    /// The byte offset of the underlying value.
    pub value: u32,
    /// The heap object that holds a present value.
    pub boxed: ReferenceLayout,
}

/// The element of an array a `newarr` allocates: the array type's identity (for its TypeDesc) and
/// the size in bytes of one element.
pub struct ArrayElement {
    /// The array type's identity, for the emitted TypeDesc --
    /// [`array_handle`](lamella_ir::array_handle) of `element`, so an array and its element type
    /// never share a descriptor.
    pub handle: TypeHandle,
    /// The element's canonical descriptor handle, when its type can be resolved.
    pub element: Option<TypeHandle>,
    /// The rank and layout of an array-valued element, including arrays with no allocation site.
    pub component: Option<Box<(u32, ArrayElement)>>,
    /// The size in bytes of one element.
    pub element_size: u32,
    /// What one element IS, as the array descriptor's word-1 code (see
    /// [`crate::resolver::ELEMENT_KIND_REFERENCE`]). `element_size` is a compile-time constant
    /// baked at each access site; this is the same fact carried at RUN TIME, which is what an
    /// untyped `System.Array` body and a tracing collector need.
    pub element_kind: u32,
    /// Which elements this array's may be cast BETWEEN -- ECMA-335 III.4.3's array-element rule,
    /// carried at run time so `castclass`/`isinst` on an array target can decide it. See
    /// [`crate::resolver::array_element_cast_class`];
    /// [`crate::resolver::ARRAY_CAST_CLASS_NONE`] for a class element or a real struct, whose
    /// only compatible partner is its own exact identity. An interface element carries one of its
    /// method tags here instead, which is what a store into the array asks of a value's itable.
    ///
    /// **IT IS A WORD OF ITS OWN AND NOT SPARE BITS OF `element_kind`, WHICH WAS MEASURED RATHER
    /// THAN ASSUMED.** `element_kind` looks like it has 24 free bits, and it does not: `Array`'s
    /// `GetValue`/`SetValue` compare that word for EXACT EQUALITY against
    /// `ELEMENT_KIND_REFERENCE` at run time, and the collector's scan-by-kind uses it as a SHIFT
    /// amount. Packing anything above it turns a legal `GetValue` on a reference array into a trap.
    pub element_cast_class: u32,
}

/// What a cast to a type parameter checks, once the parameter is closed -- see
/// [`CallResolver::closed_cast_target`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClosedCastTarget {
    /// The closed type is named by this token in the lowering assembly's own tables, so every cast
    /// question is asked of it exactly as if the body had written the type out.
    Token(lamella_token::Token),
    /// A class in the caller's assembly. The generic body sees only the
    /// library's subclasses, so follow the object's base classes instead.
    Chain(TypeHandle),
    /// A non-generic interface supplied by the caller.
    Interface(u32),
    /// The closed type accepts exactly these descriptors. `System.String` is sealed, and a
    /// signature spells it with a byte rather than a row, so it has no token to ask.
    Exactly(Vec<TypeHandle>),
    /// The closed type is `System.Object`, which every object is: there is nothing to check.
    Anything,
}

/// How a `castclass`/`isinst` whose TARGET is an ARRAY type tests the object -- ECMA-335 4th ed
/// III.4.3 notes 2 and 3, which is a different and LOOSER rule than I.8.7's assignment
/// compatibility (that one requires reference elements, and the CLR performs `(uint[])intArr`).
///
/// The object must be an array of the same rank whose ELEMENT passes [`ArrayCastTest::element`].
#[derive(Clone)]
pub struct ArrayCastTest {
    /// The rank the object's descriptor must carry beside the array mark in word 0.
    pub rank: u32,
    /// How the element is judged.
    pub element: ArrayElementTest,
}

/// How an array cast judges the object's ELEMENT, which depends on what the TARGET's element is.
///
/// **THE ARMS READ DIFFERENT DESCRIPTOR WORDS, AND EACH IS THE ONLY ONE SOUND FOR ITS CASE.**
/// A value element compares `element_cast_class@20`, which is always emitted; a named reference
/// element walks `element_desc@16`, which the emitter guarantees for a reference element and DROPS
/// for a value one (a value element's descriptor may be a minimal type-test stand-in, so the word is
/// 0 and would read alike for `int[]`, `uint[]` and `long[]`); and `System.Object` as a target
/// element reads `element_kind@4`, because for THAT target the question is not which type the
/// element is.
#[derive(Clone)]
pub enum ArrayElementTest {
    /// An array element has its own rank and element compatibility test.
    Nested(Box<ArrayCastTest>),
    /// A VALUE element: `element_cast_class@20` must equal this exactly. Sign-folded, so `int[]` and
    /// `uint[]` share one class and `bool[]`/`byte[]` and `char[]`/`ushort[]` do not.
    Class(u32),
    /// ANY REFERENCE element -- the whole of the rule when the TARGET's element is `System.Object`,
    /// since every reference type is assignable to `object` and no value type is.
    ///
    /// **IT IS A SEPARATE ARM RATHER THAN `Chain(System.Object)`, AND THE REASON IS THE ONE WORD IT
    /// DOES NOT READ.** A chain walk starts at `element_desc@16`, and that edge is ABSENT for an
    /// element no metadata row names -- a nested array, which is exactly the `int[][]` case
    /// `(object[])` has to accept. Reading `element_kind@4` instead needs no element descriptor at
    /// all, so it answers for a jagged array and a `string[]` by the same rule.
    Reference,
    /// A REFERENCE element: the object's `element_desc@16` must reach this descriptor by the
    /// base-pointer chain -- the same walk `castclass` uses on an object, run one level in.
    Chain(TypeHandle),
    /// An interface element accepts the interface itself, an implementation
    /// with this tag, or a compatible vector (ECMA-335 6th ed I.8.7.1).
    Interface {
        /// The identifier of the closed interface.
        tag: u32,
        /// The rank and element test when a vector supplies the interface.
        vector: Option<Box<ArrayCastTest>>,
    },
    /// A nullable array stores the complete `Nullable<T>` value. Its element
    /// descriptor must match, even if two underlying types have the same size.
    Nullable(TypeHandle),
    /// A STRUCT element, whose only partner is itself: the object's element must be a struct, and
    /// `element_desc@16` must be this descriptor. An emitter that had no size for the element leaves
    /// that edge absent, and then the kind answers alone, so a valid cast is never refused.
    Struct(TypeHandle),
}

/// Identifies the metadata operand used to find a type initializer (ECMA-335 6th ed I.8.9.5).
/// A struct's instance method also checks its declaring type on entry, where the selected
/// implementation is known even for an interface call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InitTrigger {
    /// First access to a static field: `ldsfld`, `stsfld`, `ldsflda`. The operand is a field token
    /// and the type is the field's DECLARING type.
    StaticField,
    /// A method token, from `call`/`callvirt`/`newobj`. Covers two of the four rules -- first
    /// invocation of a static method, and first invocation of any constructor -- because both are
    /// read off the same token and neither is distinguishable by opcode.
    Method,
    /// The value type's own token, from a constrained receiver or an instance method definition.
    ValueTypeCall,
}

/// WHERE the initialization thunk a trigger site must call lives -- in this build's own function
/// table, or in the object of the assembly that declares the type.
///
/// The two arms are not two policies; they are one rule seen from either side of an assembly
/// boundary. A thunk belongs to the assembly that DECLARES the type, because the flag word it tests
/// lives in that assembly's static region and there must be exactly one of them: two assemblies each
/// carrying their own flag for one type would each run the initializer once.
///
/// So a build that declares the type emits the thunk and calls it by index, and every other build
/// calls the same function by the symbol its owner exports it under. That is what makes a referenced
/// type's initializer run AT MOST ONCE across the whole link -- the property ECMA-335 I.8.9.5
/// requires and the reason the caller cannot substitute a local copy.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TypeInitThunk {
    /// An index into the function table this build is producing -- the type is declared here.
    Local(u32),
    /// The exported symbol of a thunk in another assembly's object, called as an extern.
    Extern(alloc::string::String),
}

impl TypeInitThunk {
    pub(crate) fn into_call(self) -> Inst {
        match self {
            Self::Local(callee) => Inst::Call { callee, args: Vec::new() },
            Self::Extern(import) => Inst::PInvoke { import: import.into(), args: Vec::new() },
        }
    }
}

/// A 2-D rectangular-array pseudo-method a `newobj`/`call` names (`int[,]::.ctor`/`Get`/`Set` on an
/// array TypeSpec of rank 2). The lowering pops the operands and emits the matching 2-D MIR primitive.
pub enum Array2DOp {
    /// `newobj int[,]::.ctor(dim0, dim1)` -- allocate; carries the array identity + element size.
    New {
        /// The array type's identity, for the emitted TypeDesc.
        handle: TypeHandle,
        /// The size in bytes of one element.
        element_size: u32,
        /// The array descriptor's word-1 element KIND -- see `Inst::AllocArray2D`.
        element_kind: u32,
        /// The element's identity -- see `Inst::AllocArray2D`.
        element: Option<TypeHandle>,
        /// The layout to emit when the element is itself an array.
        component: Option<Box<(u32, ArrayElement)>>,
        /// What the array may be cast between -- see `Inst::AllocArray2D`.
        element_cast_class: u32,
    },
    /// `call int[,]::Get(i, j)` -- load; carries the element width/signedness and the loaded type.
    Get {
        /// The size in bytes of one element.
        element_size: u32,
        /// Whether a sub-word element is sign-extended (signed) or zero-extended.
        signed: bool,
        /// The MIR type of the loaded element (the `Get` result).
        element_type: MirType,
    },
    /// `call int[,]::Set(i, j, value)` -- store (the value's width comes from its stacked type).
    Set {
        /// The size in bytes of one element.
        element_size: u32,
        /// The MIR type of the stored element, which a check hoisted ahead of the store receives it as.
        element_type: MirType,
    },
    /// `call int[,]::Address(i, j)` -- the element's ADDRESS. The fourth pseudo-method a
    /// multidimensional array type declares, and the one `fixed (int* p = m)` pins through.
    Address {
        /// The size in bytes of one element.
        element_size: u32,
    },
}

/// A rank-N (N>=3) rectangular-array pseudo-method a `newobj`/`call` names (`int[,,]::.ctor`/`Get`/`Set`
/// on an array TypeSpec of rank >= 3). Generalizes [`Array2DOp`] to N dimensions -- the `rank` drives how
/// many indices/dimensions the lowering pops -- emitting the matching rank-N MIR primitive.
pub enum ArrayMDOp {
    /// `newobj int[,,]::.ctor(dim0, ..., dim(N-1))` -- allocate; carries the array identity, element
    /// size, and rank (the dimension count to pop).
    New {
        /// The array type's identity, for the emitted TypeDesc.
        handle: TypeHandle,
        /// The size in bytes of one element.
        element_size: u32,
        /// The array descriptor's word-1 element KIND -- see `Inst::AllocArrayMD`.
        element_kind: u32,
        /// The element's identity -- see `Inst::AllocArrayMD`.
        element: Option<TypeHandle>,
        /// The layout to emit when the element is itself an array.
        component: Option<Box<(u32, ArrayElement)>>,
        /// What the array may be cast between -- see `Inst::AllocArrayMD`.
        element_cast_class: u32,
        /// The array's rank -- the number of dimension arguments.
        rank: usize,
    },
    /// `call int[,,]::Get(i0, ..., i(N-1))` -- load; carries the element width/signedness, the loaded
    /// type, and the rank (the index count to pop).
    Get {
        /// The size in bytes of one element.
        element_size: u32,
        /// Whether a sub-word element is sign-extended (signed) or zero-extended.
        signed: bool,
        /// The MIR type of the loaded element (the `Get` result).
        element_type: MirType,
        /// The array's rank -- the number of index arguments.
        rank: usize,
    },
    /// `call int[,,]::Set(i0, ..., i(N-1), value)` -- store (the value's width comes from its type).
    Set {
        /// The size in bytes of one element.
        element_size: u32,
        /// The MIR type of the stored element, which a check hoisted ahead of the store receives it as.
        element_type: MirType,
        /// The array's rank -- the number of index arguments (before the value).
        rank: usize,
    },
    /// `call int[,,]::Address(i0, ..., i(N-1))` -- the element's ADDRESS, the rank-N twin of
    /// [`Array2DOp::Address`].
    Address {
        /// The size in bytes of one element.
        element_size: u32,
        /// The array's rank -- the number of index arguments.
        rank: usize,
    },
}

/// A [`CallResolver`] for call-free bodies: every resolution fails. The default for the
/// existing entry points, which lower methods that make no calls (the MMIO drivers).
pub struct NoCalls;

impl CallResolver for NoCalls {
    fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
        None
    }
}

/// Refuses an `ldind.ref` whose address is pushed, directly before it, by `ldarg` of a byref whose
/// declared pointee is not a reference, or by `ldloca`/`ldarga` of a slot that is not one.
///
/// A load that reads one word into an object reference is wrong for every other slot: it takes half
/// a `long` or a `double`, and a word of a struct, as a pointer. An address that reaches the load
/// any other way -- through a local, a `dup`, a field -- is not traced here; the store side
/// ([`CilError::NonReferenceIndirect`] at `stind.ref`) reads the value's own type instead.
fn refuse_non_reference_ldind(
    code: &[lamella_cil::Instruction],
    arg_types: &[MirType],
    local_types: &[MirType],
    pointees: &[Option<MirType>],
) -> Result<(), CilError> {
    let not_reference = |ty: Option<&MirType>| ty.is_some_and(|ty| *ty != MirType::ObjectRef);
    let mut previous: Option<&lamella_cil::Instruction> = None;
    for inst in code.iter().filter(|inst| inst.opcode != Opcode::Nop) {
        if inst.opcode == Opcode::LdindRef
            && let Some(address) = previous
        {
            let slot = match &address.operand {
                Operand::Variable(slot) => Some(usize::from(*slot)),
                _ => None,
            };
            let refused = match address.opcode {
                Opcode::Ldarg0 => not_reference(pointees.first().and_then(Option::as_ref)),
                Opcode::Ldarg1 => not_reference(pointees.get(1).and_then(Option::as_ref)),
                Opcode::Ldarg2 => not_reference(pointees.get(2).and_then(Option::as_ref)),
                Opcode::Ldarg3 => not_reference(pointees.get(3).and_then(Option::as_ref)),
                Opcode::LdargS | Opcode::Ldarg => {
                    not_reference(slot.and_then(|slot| pointees.get(slot)).and_then(Option::as_ref))
                }
                Opcode::LdlocaS | Opcode::Ldloca => not_reference(slot.and_then(|slot| local_types.get(slot))),
                Opcode::LdargaS | Opcode::Ldarga => not_reference(slot.and_then(|slot| arg_types.get(slot))),
                _ => false,
            };
            if refused {
                return Err(CilError::NonReferenceIndirect(Opcode::LdindRef));
            }
        }
        previous = Some(inst);
    }
    Ok(())
}

/// Lowers an integer [`MethodBodyImage`] to a MIR [`Function`] by abstract
/// interpretation: the CIL is split into basic blocks, the evaluation stack and
/// locals are tracked per block, and join points (merges) become block parameters.
fn lower_with_source(
    body: &MethodBodyImage,
    resolver: &dyn CallResolver,
    arg_types: &[MirType],
    local_types: &[MirType],
    returns: Returns,
    narrowing: Narrowing<'_>,
    kind: crate::BuildKind,
) -> Result<(Function, CilSourceMap), CilError> {
    lower_body(body, resolver, arg_types, local_types, returns, narrowing, kind, None)
}

#[allow(clippy::too_many_arguments)]
fn lower_body(
    body: &MethodBodyImage,
    resolver: &dyn CallResolver,
    arg_types: &[MirType],
    local_types: &[MirType],
    returns: Returns,
    narrowing: Narrowing<'_>,
    kind: crate::BuildKind,
    callback: Option<&filters::Captures>,
) -> Result<(Function, CilSourceMap), CilError> {
    let code = &body.code;
    let tests = resolver.exception_tests().filter(|_| !body.handlers.is_empty());
    if tests.is_none() && body.handlers.iter().any(|clause| matches!(clause.kind, EhKind::Filter { .. })) {
        return Err(CilError::UnsupportedControlFlow(ControlFlowGap::ExceptionFilter));
    }
    let shared = if tests.is_some() {
        filters::Captures::scan(body, arg_types, local_types)?
    } else {
        filters::Captures::default()
    };
    let captures = callback.unwrap_or(&shared);
    if let Some(value) = resolver.unaligned_value(body) {
        return Err(CilError::UnalignedValue(value));
    }
    refuse_non_reference_ldind(code, arg_types, local_types, narrowing.pointees)?;
    let widths = eval_stack_widths(code, arg_types, local_types, resolver);
    let mut byte_offsets: Vec<u32> = Vec::with_capacity(code.len());
    let mut running = 0u32;
    for instr in code.iter() {
        byte_offsets.push(running);
        let opcode = instr.opcode.encoding().byte_len() as u32;
        let operand = match instr.opcode.operand_kind() {
            OperandKind::Switch => match &instr.operand {
                Operand::Switch(targets) => 4 + targets.len() as u32 * 4,
                _ => 4,
            },
            kind => kind.fixed_operand_len().unwrap_or(0) as u32,
        };
        running = running.wrapping_add(opcode + operand);
    }
    let mut blocks = control_flow::discover_blocks(
        code,
        &body.handlers,
        &|op| resolver.field_on_reference_type(op),
        &|op| rectangular_access(resolver, op).is_some(),
        &|op| resolver.array_length_read(op),
        &|op| resolver.type_operand_mir(op) == Some(MirType::ObjectRef),
        &widths,
        callback.is_some(),
    );
    let mut preds = control_flow::predecessors(code, &blocks);
    let reachable = {
        let block_at = |instr: usize| blocks.iter().position(|&(s, e)| instr >= s && instr < e);
        let mut live = alloc::vec![false; blocks.len()];
        let mut work: Vec<usize> = alloc::vec![0];
        for clause in body.handlers.iter() {
            work.extend(block_at(clause.handler_range.start as usize));
        }
        while let Some(b) = work.pop() {
            if b >= live.len() || live[b] {
                continue;
            }
            live[b] = true;
            if let Some(last) = blocks[b].1.checked_sub(1)
                && let Some(inst) = code.get(last)
            {
                for next in control_flow::successors(inst, last) {
                    work.extend(block_at(next));
                }
            }
        }
        live
    };
    for list in &mut preds {
        list.retain(|&pred| reachable[pred]);
    }
    let (used_args, local_count) = scan_slots(code);
    let described_locals = local_types.len().max(local_count);
    let arg_count = used_args.max(arg_types.len());

    // A filter needs an address shared with its owner. It uses a traced reference cell instead
    // of the ordinary promotion described below.
    let mut arg_written = alloc::vec![false; arg_count];
    let mut arg_addr_taken = alloc::vec![false; arg_count];
    for inst in code.iter() {
        if let Operand::Variable(n) = &inst.operand {
            let n = *n as usize;
            match inst.opcode {
                Opcode::Starg | Opcode::StargS if n < arg_count => arg_written[n] = true,
                Opcode::Ldarga | Opcode::LdargaS if n < arg_count => arg_addr_taken[n] = true,
                _ => {}
            }
        }
    }
    let mut promoted_arg: Vec<Option<usize>> = alloc::vec![None; arg_count];
    let mut promoted_types: Vec<MirType> = Vec::new();
    for n in 0..arg_count {
        if arg_written[n]
            && captures.arg(n).is_none()
            && !arg_addr_taken[n]
            && matches!(arg_types.get(n), Some(MirType::ObjectRef))
        {
            promoted_arg[n] = Some(local_count + promoted_types.len());
            promoted_types.push(MirType::ObjectRef);
        }
    }
    let mut arg_addr_used = alloc::vec![false; arg_count];
    for &(start, end) in blocks.iter() {
        for at in start..end {
            let (Opcode::Ldarga | Opcode::LdargaS, Operand::Variable(n)) = (code[at].opcode, &code[at].operand) else {
                continue;
            };
            let n = usize::from(*n);
            arg_addr_used[n] |= match arg_types.get(n) {
                Some(MirType::ObjectRef) => arg_written[n] || !only_receives_a_call(code, at, end, resolver),
                Some(MirType::ValueType { .. }) => !only_reads_a_field(&code[at + 1..end]),
                _ => false,
            };
        }
    }

    let mut mem_elem = vec![None; local_count];
    for (b, &(start, end)) in blocks.iter().enumerate() {
        if reachable[b] {
            mark_addressed_locals(&code[start..end], local_types, &mut mem_elem);
        }
    }

    // The outlined filter reads and writes its owner's storage.
    for (n, home) in mem_elem.iter_mut().enumerate() {
        if captures.local(n).is_some() {
            *home = Some(local_types[n]);
        }
    }
    // A branch to the first instruction must skip the initialization of local and
    // argument storage. The empty entry block falls through to the loop header.
    if preds.first().is_some_and(|incoming| {
        !incoming.is_empty()
            && (incoming.len() > 1
                || tests.is_some()
                || arg_written.contains(&true)
                || arg_addr_taken.contains(&true)
                || mem_elem.iter().any(Option::is_some))
    }) {
        blocks.insert(0, (0, 0));
        for pred in preds.iter_mut().flatten() {
            *pred += 1;
        }
        preds[0].insert(0, 0);
        preds.insert(0, Vec::new());
    }

    let finally_clauses: Vec<&EhClause> = body
        .handlers
        .iter()
        .filter(|clause| matches!(clause.kind, EhKind::Finally | EhKind::Fault))
        .collect();
    let keeps_passing: Vec<bool> = finally_clauses
        .iter()
        .map(|clause| tests.is_some() || handler_keeps_the_passing_exception(code, clause, &body.handlers, resolver))
        .collect();
    for (clause, _) in finally_clauses.iter().zip(&keeps_passing).filter(|&(_, &keeps)| keeps) {
        let handler = clause.handler_range.start as usize..clause.handler_range.end as usize;
        let Some(head) = blocks.iter().position(|&(start, end)| start < end && start == handler.start) else {
            continue;
        };
        if preds[head].is_empty() || !preds[head].iter().all(|&pred| handler.contains(&blocks[pred].0)) {
            continue;
        }
        blocks.insert(head, (handler.start, handler.start));
        for pred in preds.iter_mut().flatten().filter(|pred| **pred >= head) {
            *pred += 1;
        }
        preds[head].insert(0, head);
        preds.insert(head, Vec::new());
    }

    let mut cell_types: Vec<MirType> = (0..local_count)
        .map(|n| match mem_elem[n] {
            Some(elem) => cell_type(elem),
            None => local_types.get(n).copied().unwrap_or(MirType::I32),
        })
        .collect();
    cell_types.extend_from_slice(&promoted_types);
    mem_elem.resize(local_count + promoted_types.len(), None);

    let block_of = |instr: usize| blocks.iter().position(|&(s, e)| instr >= s && instr < e);
    let finally_handler_block: Vec<usize> = finally_clauses
        .iter()
        .map(|clause| {
            blocks.iter().position(|&(start, _)| start == clause.handler_range.start as usize).ok_or(
                CilError::UnsupportedControlFlow(ControlFlowGap::TargetNotBlockStart),
            )
        })
        .collect::<Result<_, _>>()?;
    let (finally_protect, leave_exits, finally_continuations) =
        finally_exit_analysis(code, &blocks, &finally_clauses, &finally_handler_block)?;
    // A handler with several normal destinations carries its choice in a local.
    // A nested handler can select a destination while the outer choice is still pending.
    let continuation_selectors: Vec<Option<usize>> = finally_continuations
        .iter()
        .map(|targets| {
            (targets.len() > 1).then(|| {
                cell_types.push(MirType::I32);
                mem_elem.push(None);
                cell_types.len() - 1
            })
        })
        .collect();
    let local_count = cell_types.len();
    // A bare rethrow uses the exception on entry, even after a nested catch or a
    // write to the catch variable (ECMA-334 2nd ed 15.10, The try statement).
    // Save the tag as an integer and the payload as a separate traced local.
    let exception_objects = resolver.carries_exception_objects();
    let with_payload = exception_objects || resolver.exception_message_offset().is_some();
    let catch_clauses: Vec<&EhClause> = body
        .handlers
        .iter()
        .filter(|clause| matches!(clause.kind, EhKind::Catch(_) | EhKind::Filter { .. }))
        .collect();
    let rethrow_owner = |i: usize| -> Option<usize> {
        catch_clauses
            .iter()
            .enumerate()
            .filter(|(_, clause)| {
                (clause.handler_range.start as usize..clause.handler_range.end as usize).contains(&i)
            })
            .min_by_key(|(_, clause)| clause.handler_range.end - clause.handler_range.start)
            .map(|(index, _)| index)
    };
    let catch_inputs: Vec<_> = catch_clauses.iter()
        .map(|clause| catch_input(body, clause, exception_objects))
        .collect();
    let mut rethrow_slots: Vec<Option<(usize, Option<usize>)>> = alloc::vec![None; catch_clauses.len()];
    let mut rethrow_slot_count = 0usize;
    for (i, inst) in code.iter().enumerate() {
        if inst.opcode != Opcode::Rethrow {
            continue;
        }
        let Some(owner) = rethrow_owner(i) else {
            continue;
        };
        if rethrow_slots[owner].is_some() {
            continue;
        }
        cell_types.push(MirType::I32);
        mem_elem.push(None);
        let tag_slot = cell_types.len() - 1;
        rethrow_slot_count += 1;
        let payload_slot = with_payload.then(|| {
            cell_types.push(MirType::ObjectRef);
            mem_elem.push(None);
            rethrow_slot_count += 1;
            cell_types.len() - 1
        });
        rethrow_slots[owner] = Some((tag_slot, payload_slot));
    }
    let local_count = local_count + rethrow_slot_count;
    let declared_locals = local_types;
    let local_types: &[MirType] = &cell_types;
    let carried_locals: Vec<usize> = (0..local_count)
        .filter(|&slot| mem_elem[slot].is_none())
        .collect();
    let describe_local = |slot| kind.is_debug() || !is_scalar_local_cell(&mem_elem, slot);

    let mut mem_arg: Vec<Option<MirType>> = alloc::vec![None; arg_count];
    for inst in code.iter() {
        if let (
            Opcode::Ldarga | Opcode::LdargaS | Opcode::Starg | Opcode::StargS,
            Operand::Variable(n),
        ) = (inst.opcode, &inst.operand)
        {
            if let Some(slot) = mem_arg.get_mut(*n as usize) {
                *slot = arg_types.get(*n as usize).copied().filter(|t| match t {
                    MirType::ValueType { .. } => arg_written[*n as usize],
                    MirType::ObjectRef => arg_addr_used[*n as usize],
                    t => is_cell_backable(*t),
                });
            }
        }
    }

    for (n, home) in mem_arg.iter_mut().enumerate() {
        if captures.arg(n).is_some() {
            *home = Some(arg_types[n]);
        }
    }
    let is_merge = |b: usize| preds.get(b).is_some_and(|p| p.len() > 1);

    let mut handler_block_of_clause: Vec<CatchTarget> = catch_clauses
        .iter()
        .map(|clause| CatchTarget {
            block: blocks.iter()
                .position(|&(start, end)| start < end && start == clause.handler_range.start as usize)
                .unwrap_or(0),
            record: None,
        })
        .collect();
    let handler_clause: Vec<Option<usize>> = blocks
        .iter()
        .map(|&(start, end)| {
            catch_clauses
                .iter()
                .position(|clause| start < end && clause.handler_range.start as usize == start)
        })
        .collect();
    let clause_span = |range: lamella_cil::InstructionRange| range.end - range.start;
    let asked_before = |finally: Option<usize>, covers: &dyn Fn(lamella_cil::InstructionRange) -> bool| -> Vec<usize> {
        let limit = finally.map_or(u32::MAX, |clause| clause_span(finally_clauses[clause].try_range));
        let mut asked: Vec<usize> = (0..catch_clauses.len())
            .filter(|&i| covers(catch_clauses[i].try_range) && clause_span(catch_clauses[i].try_range) < limit)
            .collect();
        asked.sort_by_key(|&i| clause_span(catch_clauses[i].try_range));
        asked
    };
    let throw_clauses: Vec<Vec<usize>> = blocks
        .iter()
        .enumerate()
        .map(|(b, &(start, end))| {
            asked_before(finally_protect[b], &|range| {
                start < end && range.start as usize <= start && end <= range.end as usize
            })
        })
        .collect();


    let in_range = |idx: usize, range: lamella_cil::InstructionRange| {
        (range.start as usize) <= idx && idx < (range.end as usize)
    };
    let finally_handler: Vec<Option<usize>> = (0..blocks.len())
        .map(|b| finally_handler_block.iter().position(|&entry| entry == b))
        .collect();
    let finally_continuation: Vec<bool> = (0..blocks.len())
        .map(|b| finally_continuations.iter().any(|t| t.contains(&b)))
        .collect();
    let resume_finally: Vec<Option<usize>> = finally_clauses
        .iter()
        .enumerate()
        .map(|(self_index, clause)| {
            finally_clauses
                .iter()
                .enumerate()
                .filter(|&(index, outer)| {
                    index != self_index
                        && outer.try_range.start <= clause.try_range.start
                        && clause.try_range.end <= outer.try_range.end
                })
                .min_by_key(|(_, outer)| clause_span(outer.try_range))
                .map(|(index, _)| index)
        })
        .collect();
    let resume_catches: Vec<Vec<usize>> = finally_clauses
        .iter()
        .zip(&resume_finally)
        .map(|(clause, &outer)| {
            asked_before(outer, &|range| {
                range.start <= clause.try_range.start && clause.try_range.end <= range.end
            })
        })
        .collect();
    let unwind_finally = |b: usize| finally_protect[b].map(|clause| finally_handler_block[clause]);
    let finally_body: Vec<Option<usize>> = blocks
        .iter()
        .map(|&(start, _)| {
            finally_clauses
                .iter()
                .enumerate()
                .filter(|(_, clause)| in_range(start, clause.handler_range))
                .min_by_key(|(_, clause)| clause_span(clause.handler_range))
                .map(|(index, _)| index)
        })
        .collect();
    // Finally handlers and their continuations receive the current SSA locals on
    // synthesized edges. A merge receives them on ordinary control-flow edges.
    let back_edge_target = |b: usize| {
        b != 0 && preds.get(b).is_some_and(|p| p.iter().any(|&pred| pred >= b))
    };
    let takes_edge_params = |b: usize| is_merge(b) || back_edge_target(b);
    let takes_local_params =
        |b: usize| takes_edge_params(b) || finally_handler[b].is_some() || finally_continuation[b];
    let trap_access: Vec<Option<TrapKind>> = blocks
        .iter()
        .enumerate()
        .map(|(b, &(start, end))| {
            if start == end {
                return None;
            }
            let kind = trap_kind_at(code, start, widths[start], resolver);
            if callback.is_none() && throw_clauses[b].is_empty()
                && finally_protect[b].is_none()
                && !kind
                    .as_ref()
                    .is_some_and(TrapKind::raises_without_local_try)
            {
                return None;
            }
            kind
        })
        .collect();

    let mut value_types: Vec<MirType> = Vec::new();
    let mut strings: Vec<(ValueId, Box<[u16]>)> = Vec::new();
    // Value identities survive the block boundaries at allocation and call checks.
    let mut arrays = Vec::new();
    let args: Vec<ValueId> = (0..arg_count)
        .map(|i| {
            new_value(
                &mut value_types,
                arg_types.get(i).copied().unwrap_or(MirType::I32),
            )
        })
        .collect();
    let arg_values: Vec<Option<ValueId>> = (0..arg_count)
        .map(|n| (!arg_written[n] && !arg_addr_taken[n]).then(|| args[n]))
        .collect();
    let mut arg_cells: Vec<Option<ValueId>> = alloc::vec![None; arg_count];

    // Every path can address the cells defined at entry. Only locals whose SSA value
    // can change across an edge need block parameters.
    let local_homes: Vec<Option<ValueId>> = mem_elem
        .iter()
        .enumerate()
        .map(|(slot, elem)| elem.map(|_| {
            let ty = if callback.is_some() && captures.local(slot).is_some() {
                MirType::NativeInt
            } else {
                local_types[slot]
            };
            new_value(&mut value_types, ty)
        }))
        .collect();
    let locals_from_params = |params: &[ValueId]| {
        let mut locals = local_homes.clone();
        for (&slot, &param) in carried_locals.iter().zip(params) {
            locals[slot] = Some(param);
        }
        locals
    };
    let tag_type = catch_tag_type(resolver);
    let mut block_params: Vec<Vec<ValueId>> = Vec::with_capacity(blocks.len());
    for (b, handler) in handler_clause.iter().enumerate() {
        let params = if b == 0 {
            if callback.is_some() { filters::entry(&mut value_types) } else { args.clone() }
        } else if handler.is_some() || takes_local_params(b) {
            let mut params: Vec<_> = carried_locals
                .iter()
                .map(|&slot| new_value(&mut value_types, local_types[slot]))
                .collect();
            if handler.is_some() {
                params.push(new_value(&mut value_types, tag_type));
            }
            params
        } else {
            Vec::new()
        };
        block_params.push(params);
    }

    let mut heap_catch_bindings = Vec::new();
    let mut mir_blocks: Vec<BasicBlock> = Vec::with_capacity(blocks.len());
    let mut source_map: Vec<(Vec<u32>, Vec<(u32, u16, Option<ValueId>)>)> =
        Vec::with_capacity(blocks.len());
    let mut exit_locals: Vec<Vec<Option<ValueId>>> = vec![Vec::new(); blocks.len()];
    let mut exit_stack: Vec<Vec<ValueId>> = vec![Vec::new(); blocks.len()];
    let original_block_count = blocks.len();
    let mut split_blocks: Vec<BasicBlock> = Vec::new();
    let mut split_source: Vec<(Vec<u32>, Vec<(u32, u16, Option<ValueId>)>)> = Vec::new();
    let mut propagate_fixups: Vec<usize> = Vec::new();
    let mut passing: Vec<Option<PassingException>> = alloc::vec![None; finally_clauses.len()];
    let mut frame: Option<filters::Frame> = None;
    // Limit the space fixed buffers can add to a native frame. Larger requests take
    // the checked local memory pool even when their sizes are known at build time.
    let mut fixed_buffer_budget = 256u32;

    for (b, &(start, end)) in blocks.iter().enumerate() {
        if b != 0
            && preds[b].is_empty()
            && handler_clause[b].is_none()
            && finally_handler[b].is_none()
        {
            exit_locals[b] = alloc::vec![None; local_count];
            mir_blocks.push(BasicBlock {
                params: block_params[b].clone(),
                insts: Vec::new(),
                terminator: Some(Terminator::Unreachable),
            });
            source_map.push((Vec::new(), Vec::new()));
            continue;
        }
        let mut locals: Vec<Option<ValueId>> = if b == 0 {
            vec![None; local_count]
        } else if handler_clause[b].is_some() || takes_local_params(b) {
            locals_from_params(&block_params[b])
        } else {
            let pred = *preds[b]
                .first()
                .ok_or(CilError::UnsupportedControlFlow(
                    ControlFlowGap::NoPredecessor,
                ))?;
            if pred < b {
                exit_locals[pred].clone()
            } else if is_merge(pred) {
                locals_from_params(&block_params[pred])
            } else {
                return Err(CilError::UnsupportedControlFlow(
                    ControlFlowGap::BackEdgeNotHeader,
                ));
            }
        };
        if b == 0 {
            for (n, slot) in promoted_arg.iter().enumerate() {
                if let Some(idx) = *slot {
                    locals[idx] = Some(args[n]);
                }
            }
        }

        // A debug build describes an addressable scalar by its cell. A release
        // build omits that synthetic type from its local descriptions.
        let known_local = |slot: usize, v: Option<ValueId>| -> Option<ValueId> {
            if describe_local(slot) { v } else { None }
        };
        let mut prev_locals: Vec<Option<ValueId>> = locals
            .iter()
            .enumerate()
            .map(|(slot, &v)| known_local(slot, v))
            .collect();
        let mut segment_changes: Vec<(u32, u16, Option<ValueId>)> = prev_locals
            .iter()
            .enumerate()
            .filter_map(|(slot, &v)| Some((0u32, u16::try_from(slot).ok()?, Some(v?))))
            .collect();

        let mut stack: Vec<ValueId> = Vec::new();
        let current_exception =
            handler_clause[b].and(block_params[b].get(carried_locals.len()).copied());
        if let Some(exception) = current_exception {
            stack.push(exception);
        } else if callback.is_some() && b == 0 {
            stack.push(block_params[0][1]);
        }
        // Only a flat image needs to limit uses of a temporary catch object.
        let catch_binding_layout = match handler_clause[b].filter(|_| !exception_objects)
            .and_then(|c| catch_clauses.get(c))
        {
            Some(clause) => {
                match classify_catch_binding(body, clause.handler_range, resolver) {
                    CatchBinding::Escapes => return Err(CilError::ExceptionBindingEscapes),
                    CatchBinding::ReadInPlace => match &clause.kind {
                        EhKind::Catch(token) => {
                            let operand = Operand::Token(*token);
                            let layout = resolver.catch_binding_layout(&operand);
                            if layout.is_some() && resolver.exception_message_offset().is_some()
                                && catches_exhaustion(resolver, &operand)
                                && let Some(tag) = current_exception
                            {
                                heap_catch_bindings.push((b, tag, byte_offsets[start]));
                            }
                            layout
                        }
                        _ => None,
                    },
                    CatchBinding::Unread => None,
                }
            }
            None => None,
        };
        if b != 0
            && handler_clause[b].is_none()
            && finally_handler[b].is_none()
            && !finally_continuation[b]
        {
            if is_merge(b) {
                let height = preds[b]
                    .iter()
                    .copied()
                    .filter(|&p| p < b)
                    .map(|p| exit_stack[p].len())
                    .max()
                    .unwrap_or(0);
                for k in 0..height {
                    let ty = preds[b]
                        .iter()
                        .copied()
                        .filter(|&p| p < b)
                        .find_map(|p| exit_stack[p].get(k).copied())
                        .map(|v| value_types[v.index()])
                        .unwrap_or(MirType::I32);
                    let param = new_value(&mut value_types, ty);
                    block_params[b].push(param);
                    stack.push(param);
                }
            } else if let Some(&pred) = preds[b].first() {
                if pred < b {
                    stack = exit_stack[pred].clone();
                }
            }
        }
        let mut insts: Vec<(ValueId, Inst)> = Vec::new();
        let mut il_index: Vec<u32> = Vec::new();
        if handler_clause[b].is_some() && let Some(frame) = &frame {
            frame.clear(&mut value_types, &mut insts);
            il_index.resize(insts.len(), byte_offsets[start]);
        }
        let input = handler_clause[b].map(|c| (catch_inputs[c], catch_clauses[c]));
        let (caught, accepts_reserve) = match input {
            Some((CatchInput::Object, clause)) => {
                let accepts_reserve = match clause.kind {
                    EhKind::Catch(token) => catches_exhaustion(resolver, &Operand::Token(token)),
                    EhKind::Filter { .. } => true,
                    _ => return Err(CilError::UnmatchableCatchType),
                };
                let payload = load_exception_word(
                    G_EXCEPTION_MESSAGE_OFFSET, MirType::ObjectRef, &mut value_types, &mut insts,
                );
                let accepts = new_value(&mut value_types, MirType::I32);
                insts.push((accepts, Inst::ConstInt { ty: MirType::I32, value: i64::from(accepts_reserve) }));
                let object = new_value(&mut value_types, MirType::ObjectRef);
                insts.push((object, Inst::PInvoke {
                    import: CAUGHT_EXCEPTION.into(), args: alloc::vec![stack[0], payload, accepts],
                }));
                il_index.resize(insts.len(), byte_offsets[start]);
                stack[0] = object;
                (Some(object), accepts_reserve)
            }
            Some((CatchInput::Null, _)) => {
                // The collector can scan the local even if the handler never reads it.
                let null = new_value(&mut value_types, MirType::ObjectRef);
                insts.push((null, zero_inst(MirType::ObjectRef)));
                il_index.push(byte_offsets[start]);
                stack[0] = null;
                (None, false)
            }
            Some((CatchInput::Tag, _)) | None => (None, false),
        };
        if let Some(layout) = &catch_binding_layout {
            let object = materialize_catch_binding(
                layout,
                resolver.exception_message_offset(),
                &mut value_types,
                &mut insts,
            );
            if let Some(slot) = stack.first_mut() {
                *slot = object;
            }
        }
        if let Some(clause) = finally_handler[b].filter(|&clause| keeps_passing[clause]) {
            let choice = frame.as_ref().map(|frame| {
                // A nested try can start at the first instruction of this
                // cleanup. Only catches surrounding the protected region
                // can handle the exception that brought us here.
                let first = filters::first(
                    &catch_clauses, &handler_block_of_clause, finally_clauses[clause].try_range,
                );
                frame.suspend(first, &mut value_types, &mut insts)
            });
            let mut saved = PassingException::take(with_payload, &mut value_types, &mut insts);
            saved.choice = choice;
            passing[clause] = Some(saved);
            il_index.resize(insts.len(), byte_offsets[start]);
        }
        // These saves belong to the innermost handler that owns the rethrow.
        let saves_its_catch = handler_clause[b]
            .and_then(|clause| rethrow_slots.get(clause).copied().flatten())
            .zip(current_exception);
        if let Some(((tag_slot, payload_slot), exception)) = saves_its_catch {
            locals[tag_slot] = Some(if let Some(object) = caught.filter(|_| accepts_reserve) {
                caught_exception_tag(exception, object, &mut value_types, &mut insts)
            } else {
                reinterpret_word(exception, tag_type, &mut value_types, &mut insts)
            });
            if let Some(slot) = payload_slot {
                locals[slot] = Some(caught.unwrap_or_else(|| {
                    load_exception_word(G_EXCEPTION_MESSAGE_OFFSET, MirType::ObjectRef, &mut value_types, &mut insts)
                }));
            }
            while il_index.len() < insts.len() {
                il_index.push(byte_offsets[start]);
            }
        }
        let mut pending_throw = None;
        let mut terminator: Option<Terminator> = None;
        let mut statement: Option<(usize, bool)> = None;
        let mut segment: Option<usize> = None;
        if let Some(object) = caught.filter(|_| !accepts_reserve) {
            // A null result means allocation failed. Unwind from the handler
            // entry with the replacement exception, before running its body.
            let landing = eh_landing(
                &throw_clauses[b], &catch_clauses, &handler_block_of_clause,
                finally_protect[b], &finally_handler_block,
                resolver, &locals, &carried_locals, local_types, &mut value_types,
                &mut split_blocks, original_block_count, &mut propagate_fixups,
            )?;
            let continuation = split_blocks.len();
            split_blocks.push(BasicBlock { params: Vec::new(), insts: Vec::new(), terminator: None });
            let check = Terminator::Branch {
                cond: object,
                if_true: BlockId((original_block_count + continuation) as u32), true_args: Vec::new(),
                if_false: BlockId(landing as u32), false_args: Vec::new(),
            };
            il_index.resize(insts.len(), byte_offsets[start]);
            close_segment_at_check(
                check, continuation, &mut segment, &block_params[b], &locals, &known_local,
                &mut insts, &mut il_index, &mut prev_locals, &mut segment_changes,
                &mut mir_blocks, &mut source_map, &mut split_blocks, &mut split_source,
            );
        }
        let mut last_local_addr: Option<PendingAddr> = None;

        let mut pending_constrained: Option<Operand> = None;

        let mut tested_receivers: Vec<ValueId> = Vec::new();

        if b == 0 {
            for n in 0..arg_count {
                let Some(elem) = mem_arg[n] else { continue };
                if callback.is_some() && let Some(offset) = captures.arg(n) {
                    let cell = new_value(&mut value_types, MirType::NativeInt);
                    insts.push((cell, Inst::FieldLoad { base: block_params[0][0], offset }));
                    arg_cells[n] = Some(cell);
                    continue;
                }
                let cell = new_value(&mut value_types, cell_type(elem));
                insts.push((cell, Inst::InitStruct));
                let placeholder = new_value(&mut value_types, MirType::I32);
                insts.push((
                    placeholder,
                    Inst::FieldStore {
                        base: cell,
                        offset: 0,
                        value: args[n],
                    },
                ));
                arg_cells[n] = Some(cell);
            }
            for (slot, &home) in local_homes.iter().enumerate() {
                if let Some(home) = home {
                    let init = match captures.local(slot).filter(|_| callback.is_some()) {
                        Some(offset) => Inst::FieldLoad { base: block_params[0][0], offset },
                        None => Inst::InitStruct,
                    };
                    insts.push((home, init));
                    locals[slot] = Some(home);
                }
            }
            if let Some(table) = tests {
                frame = Some(filters::Frame::create(
                    table, body, &catch_clauses, &mut handler_block_of_clause, resolver, arg_types,
                    declared_locals, narrowing, captures, &arg_cells, &local_homes,
                    &mut value_types, &mut insts,
                )?);
            }
            while il_index.len() < insts.len() {
                il_index.push(byte_offsets[start]);
            }
        }

        let active = frame.as_ref().and_then(|_| {
            filters::first(
                &catch_clauses, &handler_block_of_clause,
                lamella_cil::InstructionRange { start: start as u32, end: end as u32 },
            )
        });
        // Check the first instruction using the operands on the entry stack.
        // In a catch (T e), csc can put unbox.any here. The check that obtained
        // the exception object may already have ended the entry block. Close
        // its continuation in that case so later blocks keep their indices.
        if let Some(kind) = trap_access[b].clone() {
            let operand_types = trap_operand_types(code, start, widths[start], resolver);
            let first = stack
                .len()
                .checked_sub(operand_types.len())
                .ok_or(CilError::StackUnderflow)?;
            for (operand, declared) in stack[first..].iter_mut().zip(&operand_types) {
                let actual = value_types
                    .get(operand.index())
                    .copied()
                    .unwrap_or(MirType::I32);
                if *declared == MirType::I32
                    && matches!(actual, MirType::NativeInt | MirType::ManagedPtr)
                {
                    *operand = reinterpret_word(*operand, actual, &mut value_types, &mut insts);
                }
            }
            let operands: Vec<ValueId> = stack[first..].to_vec();
            let continuation = split_blocks.len();
            split_blocks.push(BasicBlock {
                params: Vec::new(),
                insts: Vec::new(),
                terminator: None,
            });
            let check = build_trap_access_check(
                original_block_count + continuation,
                kind,
                &operands,
                &throw_clauses[b],
                &catch_clauses,
                &handler_block_of_clause,
                finally_protect[b],
                &finally_handler_block,
                resolver,
                &locals,
                &carried_locals,
                local_types,
                &mut value_types,
                &mut insts,
                &mut split_blocks,
                original_block_count,
                &mut propagate_fixups,
            )?;
            while il_index.len() < insts.len() {
                il_index.push(byte_offsets[start]);
            }
            close_segment_at_check(
                check, continuation, &mut segment, &block_params[b], &locals, &known_local,
                &mut insts, &mut il_index, &mut prev_locals, &mut segment_changes,
                &mut mir_blocks, &mut source_map, &mut split_blocks, &mut split_source,
            );
        }

        // An initializer and the operation it guards can each throw. Both
        // calls unwind from this instruction, using the locals at that call.
        let call_check = |locals: &[Option<ValueId>],
                          value_types: &mut Vec<MirType>,
                          insts: &mut Vec<(ValueId, Inst)>,
                          split_blocks: &mut Vec<BasicBlock>,
                          propagate_fixups: &mut Vec<usize>| -> Result<_, CilError> {
            // Reserve the continuation before the landing allocates its own blocks.
            let continuation = split_blocks.len();
            split_blocks.push(BasicBlock { params: Vec::new(), insts: Vec::new(), terminator: None });
            let landing = eh_landing(
                &throw_clauses[b], &catch_clauses, &handler_block_of_clause,
                finally_protect[b], &finally_handler_block, resolver,
                locals, &carried_locals, local_types, value_types, split_blocks,
                original_block_count, propagate_fixups,
            )?;
            let check = Terminator::Branch {
                cond: load_exception_word(G_EXCEPTION_TAG_OFFSET, MirType::I32, value_types, insts),
                if_true: BlockId(landing as u32),
                true_args: Vec::new(),
                if_false: BlockId((original_block_count + continuation) as u32),
                false_args: Vec::new(),
            };
            Ok((check, continuation))
        };

        let mut next = start;
        for i in start..end {
            if i < next {
                continue;
            }
            let empty = stack.is_empty() && last_local_addr.is_none() && pending_constrained.is_none();
            if kind.is_debug() && (empty || (i == start && current_exception.is_some())) {
                if let Some((at, false)) = statement {
                    let placeholder = new_value(&mut value_types, MirType::I32);
                    insts.push((placeholder, Inst::Nop));
                    il_index.push(byte_offsets[at]);
                }
                statement = Some((i, false));
            }
            // Only combine instructions in one basic block. A branch or
            // exception boundary can never enter the middle of the query.
            let constant;
            let inst = if code[i].opcode == Opcode::Ldtoken
                && let [target, first, source, second, test, ..] = &code[i..end]
                && first.opcode == Opcode::Call && second == first
                && source.opcode == Opcode::Ldtoken && test.opcode == Opcode::Callvirt
                && let Some(answer) = resolver.type_literal_assignability(
                    &target.operand, &source.operand, &first.operand, &test.operand,
                )
            {
                next = i + 5;
                constant = Instruction::simple(if answer { Opcode::LdcI41 } else { Opcode::LdcI40 });
                &constant
            } else {
                &code[i]
            };
            let is_last = i + 1 == end;
            if let Some(operands) = constrained_reference_operands(code, i, resolver) {
                dereference_constrained_receiver(
                    operands,
                    &mut last_local_addr,
                    &mut stack,
                    &mut locals,
                    local_types,
                    &args,
                    &mut value_types,
                    &mut insts,
                )?;
                while il_index.len() < insts.len() {
                    il_index.push(byte_offsets[i]);
                }
            }
            let bound_method = i
                .checked_sub(1)
                .and_then(|p| code.get(p))
                .filter(|previous| inst.opcode == Opcode::Newobj && previous.opcode == Opcode::Ldftn);
            let closed_delegate = bound_method
                .is_some_and(|previous| resolver.delegate_binds_receiver(&previous.operand, &inst.operand));
            if bound_method
                .is_some_and(|previous| resolver.delegate_binds_first_argument(&previous.operand, &inst.operand))
            {
                bind_null_receiver(&mut stack, &mut value_types, &mut insts)?;
                while il_index.len() < insts.len() {
                    il_index.push(byte_offsets[i]);
                }
            }
            let receiver_check = if closed_delegate {
                Some((2, TrapKind::NullDelegateTarget))
            } else {
                null_receiver_operands(code, i, resolver).map(|count| (count, TrapKind::NullRef))
            };
            if let Some((operands, kind)) = receiver_check
                && last_local_addr.map(|held| recorded_slot(&held, stack.len(), operands))
                    != Some(RecordedSlot::Deepest)
            {
                take_recorded_operand(
                    &mut last_local_addr,
                    operands,
                    false,
                    &mut stack,
                    &mut locals,
                    local_types,
                    &args,
                    &mut value_types,
                    &mut insts,
                )?;
                while il_index.len() < insts.len() {
                    il_index.push(byte_offsets[i]);
                }
                let receiver = stack
                    .len()
                    .checked_sub(operands)
                    .and_then(|at| stack.get(at).copied())
                    .ok_or(CilError::StackUnderflow)?;
                let untested = value_types.get(receiver.index()) == Some(&MirType::ObjectRef)
                    && !tested_receivers.contains(&receiver);
                if untested {
                    tested_receivers.push(receiver);
                }
                if untested && matches!(kind, TrapKind::NullRef)
                    && throw_clauses[b].is_empty() && finally_protect[b].is_none()
                {
                    let tested = new_value(&mut value_types, MirType::I32);
                    insts.push((tested, Inst::NullCheck { object: receiver }));
                    while il_index.len() < insts.len() {
                        il_index.push(byte_offsets[i]);
                    }
                } else if untested {
                    let continuation = split_blocks.len();
                    split_blocks.push(BasicBlock {
                        params: Vec::new(),
                        insts: Vec::new(),
                        terminator: None,
                    });
                    let check = build_trap_access_check(
                        original_block_count + continuation,
                        kind,
                        &[receiver],
                        &throw_clauses[b],
                        &catch_clauses,
                        &handler_block_of_clause,
                        finally_protect[b],
                        &finally_handler_block,
                        resolver,
                        &locals,
                        &carried_locals,
                        local_types,
                        &mut value_types,
                        &mut insts,
                        &mut split_blocks,
                        original_block_count,
                        &mut propagate_fixups,
                    )?;
                    while il_index.len() < insts.len() {
                        il_index.push(byte_offsets[i]);
                    }
                    close_segment_at_check(
                        check,
                        continuation,
                        &mut segment,
                        &block_params[b],
                        &locals,
                        &known_local,
                        &mut insts,
                        &mut il_index,
                        &mut prev_locals,
                        &mut segment_changes,
                        &mut mir_blocks,
                        &mut source_map,
                        &mut split_blocks,
                        &mut split_source,
                    );
                }
            }
            // The arguments are already evaluated. Test the initializer before
            // consuming them or doing any part of the access, including allocation.
            // Even an adjacent leave would check too late for this call.
            let (initializer, constrained_direct) =
                instruction_initializer(inst, pending_constrained.as_ref(), resolver);
            if let Some(thunk) = initializer {
                let unused = new_value(&mut value_types, MirType::I32);
                insts.push((unused, thunk.into_call()));
                let (check, continuation) = call_check(
                    &locals, &mut value_types, &mut insts, &mut split_blocks, &mut propagate_fixups,
                )?;
                il_index.resize(insts.len(), byte_offsets[i]);
                close_segment_at_check(
                    check, continuation, &mut segment, &block_params[b], &locals, &known_local,
                    &mut insts, &mut il_index, &mut prev_locals, &mut segment_changes,
                    &mut mir_blocks, &mut source_map, &mut split_blocks, &mut split_source,
                );
                if let Some((_, made)) = statement.as_mut() {
                    *made = true;
                }
            }
            let mut before = insts.len();
            // Check the address before any instruction reads the stack, including a
            // terminator. Calls and constructors use their resolved argument counts.
            let direct_address = if last_local_addr.is_some()
                && !matches!(inst.opcode, Opcode::Call | Opcode::Callvirt | Opcode::Calli | Opcode::Newobj)
            {
                let operands = match inst.opcode {
                    // A return takes only the declared result (ECMA-335 1st ed III.3.57,
                    // ret - return from method). The record already occupies one slot.
                    Opcode::Ret => match returns {
                        Returns::FromBody => return Err(CilError::Unsupported(Opcode::Ret)),
                        Returns::Value(_) | Returns::Pointer if stack.is_empty() => 1,
                        _ => return Err(CilError::BadOperand),
                    },
                    op => pending_operand_reads(op).ok_or(CilError::Unsupported(op))?,
                };
                let direct = matches!(inst.opcode, Opcode::Ldfld | Opcode::Ldflda | Opcode::Stfld | Opcode::Initobj);
                take_recorded_operand(
                    &mut last_local_addr, operands, direct, &mut stack, &mut locals,
                    local_types, &args, &mut value_types, &mut insts,
                )?
            } else {
                None
            };
            let array_length = if inst.opcode == Opcode::Newarr { stack.last().copied() } else { None };
            let mut nullable_box = None;
            if is_last
                && (control_flow::branch_kind(inst.opcode).is_some()
                    || inst.opcode == Opcode::Switch)
                && let Some(pending) = last_local_addr.take()
            {
                materialize_pending(
                    pending,
                    &mut stack,
                    &mut locals,
                    local_types,
                    &args,
                    &mut value_types,
                    &mut insts,
                )?;
            }
            if is_last && inst.opcode == Opcode::Endfilter && callback.is_some() {
                let answer = stack.pop().ok_or(CilError::StackUnderflow)?;
                if !stack.is_empty() || value_types[answer.index()] != MirType::I32 {
                    return Err(CilError::UnsupportedControlFlow(ControlFlowGap::ExceptionFilter));
                }
                terminator = Some(Terminator::Return(Some(answer)));
            } else if is_last && inst.opcode == Opcode::Ret {
                terminator = Some(Terminator::Return(stack.pop()));
            } else if is_last && matches!(inst.opcode, Opcode::Throw | Opcode::Rethrow) {
                let thrown = if inst.opcode == Opcode::Rethrow {
                    // Restore the saved pair (ECMA-335 1st ed III.4.23, rethrow - rethrow the current exception).
                    let (tag, payload) = match rethrow_owner(i).and_then(|clause| rethrow_slots[clause]) {
                        Some((tag, payload)) => (locals[tag], payload.and_then(|slot| locals[slot])),
                        None => (current_exception, None),
                    };
                    let tag = tag.ok_or(CilError::Unsupported(Opcode::Rethrow))?;
                    ThrowOperand::Tagged(ExceptionTag::Value(tag), payload)
                } else if let Some(operand) = pending_throw.take() {
                    operand
                } else {
                    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
                    // In a flat image the catch parameter carries the tag as an ObjectRef.
                    if Some(value) == current_exception
                        || value_types.get(value.index()) != Some(&MirType::ObjectRef)
                    {
                        ThrowOperand::Tagged(ExceptionTag::Value(value), None)
                    } else {
                        ThrowOperand::Object(value)
                    }
                };
                terminator = Some(build_eh_throw(
                    &throw_clauses[b],
                    &catch_clauses,
                    &handler_block_of_clause,
                    finally_protect[b],
                    &finally_handler_block,
                    resolver,
                    thrown,
                    &locals,
                    &carried_locals,
                    local_types,
                    &mut value_types,
                    &mut insts,
                    &mut split_blocks,
                    original_block_count,
                    &mut propagate_fixups,
                )?);
            } else if is_last && inst.opcode == Opcode::Endfinally {
                let clause = finally_body[b].ok_or(CilError::UnsupportedControlFlow(
                    ControlFlowGap::EndfinallyOutsideFinally,
                ))?;
                terminator = Some(build_eh_endfinally(
                    passing[clause],
                    &finally_continuations[clause],
                    continuation_selectors[clause],
                    &resume_catches[clause],
                    resume_finally[clause],
                    &catch_clauses,
                    &handler_block_of_clause,
                    &finally_handler_block,
                    resolver,
                    &locals,
                    &carried_locals,
                    local_types,
                    &mut value_types,
                    &mut insts,
                    &mut split_blocks,
                    original_block_count,
                    &mut propagate_fixups,
                )?);
            } else if is_last && let Some(first) = leave_exits[b].first() {
                for exit in &leave_exits[b] {
                    if let Some(slot) = continuation_selectors[exit.clause] {
                        let index = new_value(&mut value_types, MirType::I32);
                        insts.push((
                            index,
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: exit.continuation_index as i64,
                            },
                        ));
                        locals[slot] = Some(index);
                    }
                }
                terminator = Some(Terminator::Jump {
                    target: BlockId(finally_handler_block[first.clause] as u32),
                    args: merge_args(
                        true, &carried_locals, &locals, local_types, &mut value_types, &mut insts,
                    ),
                });
            } else if is_last
                && matches!(inst.opcode, Opcode::Leave | Opcode::LeaveS)
                && !throw_clauses[b].is_empty()
            {
                let Operand::Target(target_instr) = &inst.operand else {
                    return Err(CilError::BadOperand);
                };
                let leave_target = block_of(*target_instr as usize).ok_or(
                    CilError::UnsupportedControlFlow(ControlFlowGap::TargetNotBlockStart),
                )?;
                terminator = Some(build_eh_leave(
                    leave_target,
                    &throw_clauses[b],
                    &catch_clauses,
                    &handler_block_of_clause,
                    unwind_finally(b),
                    resolver,
                    &takes_edge_params,
                    &args,
                    &locals,
                    &carried_locals,
                    local_types,
                    &mut value_types,
                    &mut insts,
                    &mut split_blocks,
                    original_block_count,
                    &mut propagate_fixups,
                )?);
            } else if is_last && control_flow::branch_kind(inst.opcode).is_some() {
                terminator = Some(build_branch(
                    inst,
                    end,
                    &block_of,
                    &takes_edge_params,
                    &args,
                    &carried_locals,
                    &mut stack,
                    &locals,
                    local_types,
                    &mut value_types,
                    &mut insts,
                    &mut split_blocks,
                    original_block_count,
                )?);
            } else if is_last && inst.opcode == Opcode::Switch {
                terminator = Some(build_switch(
                    inst,
                    end,
                    &block_of,
                    &takes_edge_params,
                    &args,
                    &carried_locals,
                    &mut stack,
                    &locals,
                    local_types,
                    &mut value_types,
                    &mut insts,
                    &mut split_blocks,
                    original_block_count,
                )?);
            } else if inst.opcode == Opcode::Localloc {
                let size = stack.pop().ok_or(CilError::StackUnderflow)?;
                if !stack.is_empty() || last_local_addr.is_some()
                    || !matches!(value_types[size.index()], MirType::NativeInt | MirType::I32)
                    || body.handlers.iter().any(|clause| {
                        let start = match clause.kind {
                            EhKind::Filter { filter_start } => filter_start,
                            _ => clause.handler_range.start,
                        };
                        (start..clause.handler_range.end).contains(&(i as u32))
                    })
                {
                    return Err(CilError::BadOperand);
                }
                // A back edge spanning this site can execute it twice in one invocation.
                // Exception transfers also reach blocks outside the ordinary predecessor graph.
                let single_execution = body.handlers.is_empty()
                    && !preds[..=b].iter().any(|ps| ps.iter().any(|&p| p >= b));
                let bytes = const_value(&insts, &value_types, size).and_then(|n| u32::try_from(n).ok());
                let address = if bytes == Some(0) {
                    let zero = new_value(&mut value_types, MirType::NativeInt);
                    insts.push((zero, zero_inst(MirType::NativeInt)));
                    zero
                } else if single_execution
                    && let Some(bytes) = bytes
                    && let Some(reserved) = bytes.checked_add(7)
                    && reserved <= fixed_buffer_budget
                {
                    fixed_buffer_budget -= reserved.next_multiple_of(4);
                    fixed_buffer_address(reserved, &mut value_types, &mut insts)
                } else {
                    let count = if value_types[size.index()] == MirType::NativeInt {
                        size
                    } else {
                        to_native_int(size, &mut value_types, &mut insts)
                    };
                    let ptr = new_value(&mut value_types, MirType::NativeInt);
                    insts.push((ptr, Inst::LocalAlloc { size: count }));
                    ptr
                };
                stack.push(address);
            } else if matches!(inst.opcode, Opcode::Box | Opcode::Unbox | Opcode::UnboxAny)
                && let Some(layout) = resolver.nullable_layout(&inst.operand)?
            {
                // An immediate ldobj consumes the reconstructed nullable within this frame. A
                // managed pointer that escapes the pair would need storage with a longer lifetime.
                if inst.opcode == Opcode::Unbox && !(i + 1 < end && code[i + 1].opcode == Opcode::Ldobj
                    && code[i + 1].operand == inst.operand)
                {
                    return Err(CilError::Unsupported(inst.opcode));
                }
                let input = stack.pop().ok_or(CilError::StackUnderflow)?;
                let present = split_blocks.len();
                if inst.opcode == Opcode::Box {
                    nullable_box = Some(present);
                }
                let (check, continuation, result) = lower_nullable_conversion(
                    inst.opcode, layout, input, &mut value_types, &mut insts,
                    &mut split_blocks, original_block_count,
                )?;
                il_index.resize(insts.len(), byte_offsets[i]);
                split_source.resize_with(split_blocks.len(), Default::default);
                split_source[present] = (
                    vec![byte_offsets[i]; split_blocks[present].insts.len()],
                    locals.iter().enumerate().filter_map(|(slot, &v)| {
                        Some((0, u16::try_from(slot).ok()?, Some(known_local(slot, v)?)))
                    }).collect(),
                );
                close_segment_at_check(
                    check, continuation, &mut segment, &block_params[b], &locals, &known_local,
                    &mut insts, &mut il_index, &mut prev_locals, &mut segment_changes,
                    &mut mir_blocks, &mut source_map, &mut split_blocks, &mut split_source,
                );
                if inst.opcode == Opcode::Unbox {
                    let address = new_value(&mut value_types, MirType::ManagedPtr);
                    insts.push((address, Inst::FieldAddr { base: result, offset: 0 }));
                    stack.push(address);
                } else {
                    stack.push(result);
                }
                if let Some((_, made)) = statement.as_mut() {
                    *made = true;
                }
                before = 0;
            } else {
                apply_value_op(
                    inst,
                    i + 1 < end && code[i + 1].opcode == Opcode::Throw
                        && (!exception_objects || (
                            inst.opcode == Opcode::Newobj
                            && throw_clauses[b].first().is_some_and(|&c| {
                                matches!(catch_clauses[c].kind, EhKind::Catch(token)
                                    if resolver.is_catch_all_type(&Operand::Token(token)))
                                    && catch_inputs[c] != CatchInput::Object && rethrow_slots[c].is_none()
                            })
                            && resolver.can_omit_exception_ctor(&inst.operand)
                        )),
                    &mut pending_throw,
                    i > start && control_flow::pushes_i4_constant(code[i - 1].opcode),
                    (inst.opcode == Opcode::Call).then(|| array_of_constant_size(code, i, resolver)).flatten(),
                    argument_load_slot(inst).is_some_and(|n| arg_addr_used[n]) && !taken_at_once(code, i, resolver),
                    &mut value_types,
                    &mut stack,
                    &mut locals,
                    local_types,
                    &args,
                    &mut insts,
                    &mut strings,
                    resolver,
                    &mut last_local_addr,
                    direct_address,
                    &mut pending_constrained,
                    constrained_direct,
                    &mem_elem,
                    &arg_cells,
                    &promoted_arg,
                    narrowing,
                )?;
            }
            // Both a dimension check and an allocator failure abandon the instruction before
            // its constructor call or payload copy (ECMA-335 6th ed III.4.20 and III.4.21). A
            // nullable box allocates only when present (III.4.1).
            let emitted = nullable_box.map_or(&insts[before..], |p| &split_blocks[p].insts[..]);
            // An implicit conversion from a vector to a collection interface can omit
            // castclass (ECMA-335 I.8.9.1). The dispatch still requires a method body.
            if let Some((_, Inst::CallInterface { tag, args, .. })) = emitted.last()
                && args.first().is_some_and(|value| arrays.contains(value))
                && !resolver.array_implements(*tag)
            {
                let name = resolver.call_name(&inst.operand).ok_or(CilError::UnresolvedCall)?;
                return Err(CilError::UnresolvedCallTo(alloc::format!("{name} on System.Array")));
            }
            if let Some(offset) = emitted.iter().position(|(_, inst)| inst.is_heap_allocation()) {
                let (object, allocation) = &emitted[offset];
                let object = *object;
                let dims: Vec<ValueId> = match allocation {
                    Inst::AllocArray { .. } => {
                        arrays.push(object);
                        array_length.into_iter().collect()
                    }
                    Inst::AllocArray2D { dim0, dim1, .. } => vec![*dim0, *dim1],
                    Inst::AllocArrayMD { dims, .. } => dims.to_vec(),
                    _ => Vec::new(),
                };
                // `newarr` already tests its count for a negative value (`checked_range`).
                let rectangular = matches!(allocation, Inst::AllocArray2D { .. } | Inst::AllocArrayMD { .. });
                let check_dimensions = !dims.is_empty() && dims.iter().try_fold(1u32, |count, &dim| {
                    let n = const_value(&insts, &value_types, dim)?;
                    (n <= MAX_ARRAY_LENGTH).then_some(())?;
                    count.checked_mul(u32::try_from(n).ok()?)
                }).is_none();
                let protected = !throw_clauses[b].is_empty() || finally_protect[b].is_some();
                if protected || check_dimensions {
                    let landing = eh_landing(
                        &throw_clauses[b], &catch_clauses, &handler_block_of_clause,
                        finally_protect[b], &finally_handler_block,
                        resolver, &locals, &carried_locals, local_types, &mut value_types,
                        &mut split_blocks, original_block_count, &mut propagate_fixups,
                    )?;
                    let mut alloc_pos = before + offset;
                    if check_dimensions {
                        let suffix = insts.split_off(alloc_pos);
                        if rectangular {
                            let negative = array_dimensions_negative(&dims, &mut value_types, &mut insts);
                            let overflow = build_builtin_throw_block(
                                "OverflowException", landing, resolver, &mut value_types, &mut split_blocks,
                                original_block_count,
                            )?;
                            let sized = split_blocks.len();
                            split_blocks.push(BasicBlock { params: Vec::new(), insts: Vec::new(), terminator: None });
                            let check = Terminator::Branch {
                                cond: negative,
                                if_true: BlockId(overflow as u32), true_args: Vec::new(),
                                if_false: BlockId((original_block_count + sized) as u32), false_args: Vec::new(),
                            };
                            il_index.resize(insts.len(), byte_offsets[i]);
                            close_segment_at_check(
                                check, sized, &mut segment, &block_params[b], &locals, &known_local,
                                &mut insts, &mut il_index, &mut prev_locals, &mut segment_changes,
                                &mut mir_blocks, &mut source_map, &mut split_blocks, &mut split_source,
                            );
                        }
                        let too_large = array_dimensions_exceed_limit(&dims, &mut value_types, &mut insts)?;
                        let reject = allocation_throw_block(
                            ImplicitFault::DIMENSION, landing, &mut value_types, &mut split_blocks, original_block_count,
                        );
                        let continuation = split_blocks.len();
                        split_blocks.push(BasicBlock { params: Vec::new(), insts: Vec::new(), terminator: None });
                        let check = Terminator::Branch {
                            cond: too_large,
                            if_true: BlockId(reject as u32), true_args: Vec::new(),
                            if_false: BlockId((original_block_count + continuation) as u32), false_args: Vec::new(),
                        };
                        il_index.resize(insts.len(), byte_offsets[i]);
                        close_segment_at_check(
                            check, continuation, &mut segment, &block_params[b], &locals, &known_local,
                            &mut insts, &mut il_index, &mut prev_locals, &mut segment_changes,
                            &mut mir_blocks, &mut source_map, &mut split_blocks, &mut split_source,
                        );
                        insts = suffix;
                        alloc_pos = 0;
                        before = 0;
                    }
                    if protected {
                        let exhausted = allocation_throw_block(
                            ImplicitFault::HEAP, landing, &mut value_types, &mut split_blocks, original_block_count,
                        );
                        let continuation = split_blocks.len();
                        let check = Terminator::Allocation {
                            object,
                            success: BlockId((original_block_count + continuation) as u32),
                            exhausted: BlockId(exhausted as u32),
                        };
                        if let Some(present) = nullable_box {
                            let suffix = split_blocks[present].insts.split_off(offset + 1);
                            let onward = split_blocks[present].terminator.replace(check);
                            split_blocks.push(BasicBlock { params: Vec::new(), insts: suffix, terminator: onward });
                            let rows = split_source[present].0.split_off(offset + 1);
                            let local_map = split_source[present].1.clone();
                            split_source.resize_with(continuation, Default::default);
                            split_source.push((rows, local_map));
                        } else {
                            let suffix = insts.split_off(alloc_pos + 1);
                            il_index.resize(insts.len(), byte_offsets[i]);
                            split_blocks.push(BasicBlock { params: Vec::new(), insts: Vec::new(), terminator: None });
                            close_segment_at_check(
                                check, continuation, &mut segment, &block_params[b], &locals, &known_local,
                                &mut insts, &mut il_index, &mut prev_locals, &mut segment_changes,
                                &mut mir_blocks, &mut source_map, &mut split_blocks, &mut split_source,
                            );
                            insts = suffix;
                            before = 0;
                        }
                    }
                    if let Some((_, made)) = statement.as_mut() {
                        *made = true;
                    }
                }
            }
            if let (Some(frame), Some(first)) = (&frame, active)
                && insts[before..].iter().any(|(_, inst)| may_leave_exception(inst))
            {
                frame.protect_call(first, before, &mut value_types, &mut insts);
            }
            for _ in before..insts.len() {
                il_index.push(byte_offsets[i]);
            }
            if insts.len() > before {
                if let Some((_, made)) = statement.as_mut() {
                    *made = true;
                }
            }

            for slot in 0..local_count {
                let now = known_local(slot, locals[slot]);
                if prev_locals[slot] == now {
                    continue;
                }
                prev_locals[slot] = now;
                if let Ok(index) = u16::try_from(slot) {
                    segment_changes.push((insts.len() as u32, index, now));
                }
            }

            let leave_covers_it = i + 2 == end
                && matches!(code[end - 1].opcode, Opcode::Leave | Opcode::LeaveS)
                && leave_exits[b].is_empty()
                && !throw_clauses[b].is_empty();
            if !leave_covers_it
                && terminator.is_none()
                && insts[before..].iter().any(|(_, i)| may_leave_exception(i))
            {
                let (check, continuation) = call_check(
                    &locals, &mut value_types, &mut insts, &mut split_blocks, &mut propagate_fixups,
                )?;
                il_index.resize(insts.len(), byte_offsets[i]);
                close_segment_at_check(
                    check, continuation, &mut segment, &block_params[b], &locals, &known_local,
                    &mut insts, &mut il_index, &mut prev_locals, &mut segment_changes,
                    &mut mir_blocks, &mut source_map, &mut split_blocks, &mut split_source,
                );
            }
        }
        if let Some((at, false)) = statement {
            let placeholder = new_value(&mut value_types, MirType::I32);
            insts.push((placeholder, Inst::Nop));
            il_index.push(byte_offsets[at]);
        }

        let terminator = match terminator {
            Some(t) => t,
            None => {
                let next = b + 1;
                if next >= blocks.len() {
                    return Err(CilError::UnsupportedControlFlow(ControlFlowGap::RanOffEnd));
                }
                if let Some(pending) = last_local_addr.take() {
                    materialize_pending(
                        pending,
                        &mut stack,
                        &mut locals,
                        local_types,
                        &args,
                        &mut value_types,
                        &mut insts,
                    )?;
                }
                let mut args = merge_args(
                    takes_edge_params(next),
                    &carried_locals,
                    &locals,
                    local_types,
                    &mut value_types,
                    &mut insts,
                );
                if takes_edge_params(next) {
                    args.extend(stack.iter().copied());
                }
                Terminator::Jump {
                    target: BlockId(next as u32),
                    args,
                }
            }
        };

        while il_index.len() < insts.len() {
            il_index.push(
                byte_offsets
                    .get(end.saturating_sub(1).max(start))
                    .copied()
                    .unwrap_or(0),
            );
        }

        exit_locals[b] = locals.clone();
        exit_stack[b] = stack.clone();
        match segment {
            None => {
                mir_blocks.push(BasicBlock {
                    params: block_params[b].clone(),
                    insts,
                    terminator: Some(terminator),
                });
                source_map.push((il_index, segment_changes));
            }
            Some(slot) => {
                split_blocks[slot].insts = insts;
                split_blocks[slot].terminator = Some(terminator);
                if split_source.len() <= slot {
                    split_source.resize(slot + 1, (Vec::new(), Vec::new()));
                }
                split_source[slot] = (il_index, segment_changes);
            }
        }
    }

    for (slot, split) in split_blocks.into_iter().enumerate() {
        mir_blocks.push(split);
        source_map.push(split_source.get(slot).cloned().unwrap_or_default());
    }
    for (handler, tag, il_offset) in heap_catch_bindings {
        let body = prepend_heap_exception_message(handler, tag, &mut value_types, &mut mir_blocks);
        let body_source = core::mem::take(&mut source_map[handler]);
        let entry_locals: LocalChanges = body_source.1.iter().copied().filter(|&(at, _, _)| at == 0).collect();
        source_map.resize_with(mir_blocks.len(), Default::default);
        for block in core::iter::once(handler).chain(body + 1..mir_blocks.len()) {
            source_map[block] = (vec![il_offset; mir_blocks[block].insts.len()], entry_locals.clone());
        }
        source_map[body] = body_source;
    }
    let (mut rows, local_changes): (Vec<Vec<u32>>, Vec<LocalChanges>) =
        source_map.into_iter().unzip();

    let ret = match returns {
        Returns::FromBody => mir_blocks.iter().find_map(|blk| match &blk.terminator {
            Some(Terminator::Return(Some(v))) => value_types.get(v.index()).copied(),
            _ => None,
        }),
        Returns::Void => None,
        Returns::Value(ty) => Some(ty),
        Returns::Pointer => Some(MirType::NativeInt),
    };

    if let Some(ret_ty) = ret {
        for &block_index in &propagate_fixups {
            let value = new_value(&mut value_types, ret_ty);
            let block = &mut mir_blocks[block_index];
            block.insts.push((value, zero_inst(ret_ty)));
            block.terminator = Some(Terminator::Return(Some(value)));
        }
        for block in mir_blocks.iter_mut() {
            if matches!(block.terminator, Some(Terminator::Return(None))) {
                let value = new_value(&mut value_types, ret_ty);
                block.insts.push((value, zero_inst(ret_ty)));
                block.terminator = Some(Terminator::Return(Some(value)));
            }
        }
    }

    for block in &mir_blocks {
        let edge = |target: BlockId, args: &[ValueId]| -> Result<(), CilError> {
            let takes = mir_blocks.get(target.index()).map_or(0, |t| t.params.len());
            if mir_blocks.get(target.index()).is_some() && takes == args.len() {
                return Ok(());
            }
            let t = target.index();
            let kind = if t < original_block_count && handler_clause[t].is_some() {
                EdgeTarget::CatchHandler
            } else if t < original_block_count && finally_handler[t].is_some() {
                EdgeTarget::FinallyHandler
            } else {
                EdgeTarget::Block
            };
            Err(CilError::UnsupportedControlFlow(ControlFlowGap::EdgeArity {
                target: kind,
                passed: args.len(),
                takes,
            }))
        };
        match &block.terminator {
            Some(Terminator::Jump { target, args }) => edge(*target, args)?,
            Some(Terminator::Allocation { success, exhausted, .. }) => {
                edge(*success, &[])?;
                edge(*exhausted, &[])?;
            }
            Some(Terminator::Branch {
                if_true,
                true_args,
                if_false,
                false_args,
                ..
            }) => {
                edge(*if_true, true_args)?;
                edge(*if_false, false_args)?;
            }
            _ => {}
        }
    }

    if returns == Returns::Pointer && code.iter().any(|i| i.opcode == Opcode::Ldnull) {
        coerce_pointer_null(&mut mir_blocks, &mut value_types, &mut rows);
    }

    let zero_until_stored: Vec<u16> = if body.init_locals {
        (0..described_locals)
            .filter(|&slot| describe_local(slot))
            .filter_map(|slot| u16::try_from(slot).ok())
            .collect()
    } else {
        Vec::new()
    };

    let function = Function {
        params: block_params[0].iter().map(|id| value_types[id.index()]).collect(),
        ret,
        value_types,
        entry: BlockId(0),
        blocks: mir_blocks,
    };
    Ok((
        function,
        CilSourceMap {
            rows,
            local_changes,
            arg_values,
            zero_until_stored,
        },
    ))
}

/// A null literal can supply any pointer result (ECMA-334 2nd ed 25.4, Pointer conversions).
/// The result has all bits clear (ECMA-334 2nd ed 25.2, Pointer types). Keep the original
/// reference for other uses of the same value.
fn coerce_pointer_null(blocks: &mut [BasicBlock], types: &mut Vec<MirType>, rows: &mut [Vec<u32>]) {
    #[derive(Clone, Copy)]
    enum Source {
        Null(u32),
        Local(ValueId),
    }
    let mut sources = vec![None; types.len()];
    let mut incoming = vec![Vec::new(); types.len()];
    let mut pending = Vec::new();
    for (b, block) in blocks.iter().enumerate() {
        for (i, (id, inst)) in block.insts.iter().enumerate() {
            sources[id.index()] = match inst {
                Inst::ConstInt { ty: MirType::ObjectRef, value: 0 } => {
                    Some(Source::Null(rows[b].get(i).copied().unwrap_or(0)))
                }
                // Storing a join into a pointer local can put a conversion between
                // the block parameter and the return.
                Inst::Convert { value, kind: ConvKind::ToNativeInt }
                    if types[value.index()] == MirType::ObjectRef => Some(Source::Local(*value)),
                _ => None,
            };
        }
        // Conditional edges that carry values go through a separate jump block.
        match &block.terminator {
            Some(Terminator::Return(Some(v))) => pending.push((b, None, *v)),
            Some(Terminator::Jump { target, args }) => {
                for (i, (&param, &arg)) in blocks[target.index()].params.iter().zip(args).enumerate() {
                    incoming[param.index()].push((b, Some(i), arg));
                }
            }
            _ => {}
        }
    }

    // Follow the result back through every join, even if the first input already has
    // the native type. Leave any incompatible source for the verifier to diagnose.
    let mut visited = vec![false; types.len()];
    let mut zeros = Vec::new();
    while let Some((b, slot, value)) = pending.pop() {
        let value = match sources[value.index()] {
            Some(Source::Null(offset)) => {
                zeros.push((b, slot, offset));
                continue;
            }
            Some(Source::Local(input)) if !incoming[input.index()].is_empty() => input,
            _ => value,
        };
        let i = value.index();
        if !visited[i] {
            match types[i] {
                MirType::NativeInt => {}
                MirType::ObjectRef if !incoming[i].is_empty() && !blocks[0].params.contains(&value) => {}
                _ => return,
            }
            visited[i] = true;
            pending.append(&mut incoming[i]);
        }
    }
    if zeros.is_empty() {
        return;
    }
    for (ty, on_path) in types.iter_mut().zip(visited) {
        if on_path {
            *ty = MirType::NativeInt;
        }
    }
    for (b, slot, offset) in zeros {
        let block = &mut blocks[b];
        let zero = new_value(types, MirType::NativeInt);
        if rows[b].len() == block.insts.len() {
            rows[b].push(offset);
        }
        block.insts.push((zero, zero_inst(MirType::NativeInt)));
        match (&mut block.terminator, slot) {
            (Some(Terminator::Return(value)), None) => *value = Some(zero),
            (Some(Terminator::Jump { args, .. }), Some(i)) => args[i] = zero,
            _ => unreachable!("only returns and jumps carry a pointer result"),
        }
    }
}

/// What the lowering knows about each MIR block that only the lowering can know: where its
/// instructions came from, and which value each CIL local slot holds when it begins.
///
/// Both are indexed by MIR block, and they are one structure because they are built by the same
/// walk and consumed by the same debug emitter -- a block with a source row and no locals map
/// would describe a position a debugger can stop at and say nothing about what is in scope there.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CilSourceMap {
    /// `rows[block][i]` is the CIL byte offset MIR instruction `i` of that block lowered from --
    /// the lowering's half of the native-to-source mapping. The target lowering pairs these with
    /// native code offsets to build a line table; the compiler's sequence points then carry a CIL
    /// byte offset to a source line.
    pub rows: Vec<Vec<u32>>,
    /// `local_changes[block]` is where each CIL local slot in that block takes a new MIR value:
    /// `(the block-relative MIR instruction index the new value is in force FROM, the slot, the
    /// value)`, in the order the walk found them. An entry at index 0 states what the block was
    /// entered holding.
    ///
    /// **AN INSTRUCTION RATHER THAN A BLOCK, BECAUSE A LOCAL IS REBOUND MID-BLOCK.** An accumulator
    /// assigned three times in one statement run is three MIR values in three places, and a
    /// description keyed to the block would give all three the first one's home -- a confidently
    /// wrong answer at two thirds of the block, which ranks below saying nothing. A consumer turns
    /// each index into a code address (the code generator has labels; this does not) and the pair
    /// of consecutive changes into a range.
    ///
    /// An index of `block.insts.len()` is legal and means "from the terminator onward".
    ///
    /// A `None` value means the location is unknown from this point. A Debug build
    /// describes an addressable scalar or reference local by the frame slot of its
    /// backing cell. A Release build omits that synthetic cell. An addressable struct
    /// retains its declared type and can be described by its storage in both builds.
    pub local_changes: Vec<Vec<(u32, u16, Option<ValueId>)>>,
    /// `arg_values[i]` is the MIR value argument `i` holds for the WHOLE method, or `None` where the
    /// lowering cannot say that.
    ///
    /// An argument arrives in a value of its own and that value's storage is never written again, so
    /// for an argument nobody rebinds it is the answer everywhere -- which is why this needs no
    /// change list the way a local does. `None` is what a `starg` or an `ldarga` produces: the entry
    /// value is then still SITTING there, holding what the caller passed, while the parameter the
    /// program is talking about has moved to a promoted local or into a memory cell. Reporting it
    /// would be a confidently wrong answer rather than a stale one.
    pub arg_values: Vec<Option<ValueId>>,
    /// Local slots whose initial zero the debugger can describe. The method header's
    /// `localsinit` flag initializes locals to zero (ECMA-335 6th ed II.13.2 and
    /// II.25.4.4). A Release build omits the same synthetic cells as [`Self::local_changes`].
    /// A method with the flag clear has no entries.
    ///
    /// A block entered with no value recorded for such a slot -- no entry at index 0 of its
    /// [`Self::local_changes`] -- holds that zero until the slot's first change in the block, which
    /// is what lets a debugger show the zero there instead of nothing.
    pub zero_until_stored: Vec<u16>,
}

impl CilSourceMap {
    /// This map, restated for the same function after a pass rebuilt its blocks' instruction lists:
    /// `origins[block][k]` is the index, in the list this map describes, of the instruction that new
    /// instruction `k` was made from. A pass that expands one instruction into several lists the
    /// original's index once per instruction it made.
    ///
    /// **BOTH HALVES ARE FOUND BY INDEX, SO A PASS THAT INSERTS MOVES BOTH.** Left as they were,
    /// every row behind an expansion names an instruction that many places early, and every local
    /// change takes effect that early too -- so a debugger stops inside the statement before, and
    /// shows a local holding its next value before it is assigned.
    ///
    /// Each new instruction takes the row of the instruction it was made from. A local change in
    /// force from original instruction `i` is in force from the first instruction made from `i` or
    /// later, and one at the old terminator index is at the new one. A block `origins` does not
    /// cover is kept as it was.
    #[must_use]
    pub fn expanded(&self, origins: &[Vec<u32>]) -> CilSourceMap {
        let rows = self
            .rows
            .iter()
            .enumerate()
            .map(|(block, rows)| match origins.get(block) {
                Some(origin) => origin
                    .iter()
                    .map_while(|&from| rows.get(from as usize).copied())
                    .collect(),
                None => rows.clone(),
            })
            .collect();
        let local_changes = self
            .local_changes
            .iter()
            .enumerate()
            .map(|(block, changes)| match origins.get(block) {
                Some(origin) => changes
                    .iter()
                    .map(|&(at, slot, value)| {
                        let moved = origin.iter().position(|&from| from >= at).unwrap_or(origin.len());
                        (moved as u32, slot, value)
                    })
                    .collect(),
                None => changes.clone(),
            })
            .collect();
        CilSourceMap {
            rows,
            local_changes,
            arg_values: self.arg_values.clone(),
            zero_until_stored: self.zero_until_stored.clone(),
        }
    }
}

/// Lowers an integer [`MethodBodyImage`] to a MIR [`Function`]. See
/// [`lower_method_debug`] for the accompanying [`CilSourceMap`].
pub fn lower_method(body: &MethodBodyImage) -> Result<Function, CilError> {
    lower_with_source(body, &NoCalls, &[], &[], Returns::FromBody, Narrowing::default(), crate::BuildKind::Release)
        .map(|(function, _)| function)
}

/// Lowers a method body, also returning the [`CilSourceMap`] tying each MIR
/// instruction back to the CIL instruction it came from.
pub fn lower_method_debug(body: &MethodBodyImage) -> Result<(Function, CilSourceMap), CilError> {
    lower_with_source(body, &NoCalls, &[], &[], Returns::FromBody, Narrowing::default(), crate::BuildKind::Release)
}

/// Lowers a method body that makes calls, using `resolver` to map each `call`'s token to
/// its target -- an internal callee or a recognized [`Intrinsic`] -- and returns the
/// [`CilSourceMap`] as well. See [`CallResolver`].
pub fn lower_method_debug_with(
    body: &MethodBodyImage,
    resolver: &dyn CallResolver,
) -> Result<(Function, CilSourceMap), CilError> {
    lower_with_source(body, resolver, &[], &[], Returns::FromBody, Narrowing::default(), crate::BuildKind::Release)
}

/// Lowers a method body with explicit parameter and local types (mapped from the method's
/// signature and local-variable signature), so `int64`, value-type, and other non-`int32`
/// slots type correctly instead of defaulting to `int32`. A slot with no supplied type
/// defaults to `int32`. The function's result type is `returns`, from the same signature.
///
/// The body is lowered as a Release build lowers it; [`lower_method_typed_as`] takes the kind.
pub fn lower_method_typed(
    body: &MethodBodyImage,
    resolver: &dyn CallResolver,
    arg_types: &[MirType],
    local_types: &[MirType],
    returns: Returns,
    narrowing: Narrowing<'_>,
) -> Result<(Function, CilSourceMap), CilError> {
    lower_method_typed_as(
        body,
        resolver,
        arg_types,
        local_types,
        returns,
        narrowing,
        crate::BuildKind::Release,
    )
}

/// [`lower_method_typed`] for a build of `kind`.
///
/// A [`BuildKind::Debug`](crate::BuildKind::Debug) build gives every statement an instruction of
/// its own, an [`Inst::Nop`] where the statement's IL makes no code (an opening brace's `nop`, a
/// method's closing brace at its `ret`), so each sequence point the compiler wrote has an address.
/// Its source map describes an addressable scalar by its cell. A Release build lowers as
/// [`lower_method_typed`] does.
pub fn lower_method_typed_as(
    body: &MethodBodyImage,
    resolver: &dyn CallResolver,
    arg_types: &[MirType],
    local_types: &[MirType],
    returns: Returns,
    narrowing: Narrowing<'_>,
    kind: crate::BuildKind,
) -> Result<(Function, CilSourceMap), CilError> {
    lower_with_source(body, resolver, arg_types, local_types, returns, narrowing, kind)
}

/// What a method's signature says it returns, which the lowering makes the function's result type.
///
/// **THE SIGNATURE, NOT THE BODY, BECAUSE A BODY CAN HAVE NO `return` TO READ.** A method whose
/// every path throws reaches no `return`, and its callers bind its declared result all the same: a
/// WebAssembly host binds the export's type, a virtual call checks the callee's signature, and on ARM
/// and RISC-V a struct too wide for registers comes back through a pointer the caller passes ahead of
/// the arguments. A REQUIRED PARAMETER of the typed entry, for the reason [`Narrowing`] is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Returns {
    /// No signature is known (the single-method entries above, which pass no slot types either):
    /// the result type is the type of the body's first reachable `return`.
    FromBody,
    /// The signature returns `void`.
    Void,
    /// The signature returns a value of this type.
    Value(MirType),
    /// The signature returns an unmanaged pointer. Its native word can hold a null literal.
    Pointer,
}

impl Returns {
    /// What `signature` declares, typed by `typed` -- the rule the caller types the method's
    /// parameters with, so a result and an argument of one type cannot disagree. No signature
    /// leaves the result type to the body.
    pub fn declared<E>(
        signature: Option<&lamella_metadata::MethodSig>,
        typed: impl Fn(&lamella_metadata::SigType) -> Result<MirType, E>,
    ) -> Result<Self, E> {
        Self::declared_in(signature, &[], &[], typed)
    }

    pub(crate) fn declared_in<E>(
        signature: Option<&lamella_metadata::MethodSig>,
        type_args: &[lamella_metadata::SigType],
        method_args: &[lamella_metadata::SigType],
        typed: impl Fn(&lamella_metadata::SigType) -> Result<MirType, E>,
    ) -> Result<Self, E> {
        use lamella_metadata::SigType;
        Ok(match signature.map(|signature| &signature.return_type) {
            None => Returns::FromBody,
            Some(SigType::Void) => Returns::Void,
            Some(declared) => {
                let ty = typed(declared)?;
                let result = match declared {
                    SigType::Var(i) => type_args.get(*i as usize),
                    SigType::MVar(i) => method_args.get(*i as usize),
                    other => Some(other),
                };
                if ty == MirType::NativeInt && matches!(result, Some(SigType::Pointer(_))) {
                    Returns::Pointer
                } else {
                    Returns::Value(ty)
                }
            }
        })
    }
}

/// The DECLARED short-integer width of each argument and local, as the conversion that realizes it,
/// or `None` for a slot that is not a short integer.
///
/// ECMA-335 III.1.1.1 case (1): assignment to a local or argument declared as a short integer type
/// truncates to that size. `MirType` cannot carry the answer -- it collapses `unsigned int8` to
/// `I32` -- so the width has to arrive beside it, from the signature, which is what this is.
///
/// **A REQUIRED PARAMETER RATHER THAN A DEFAULT, DELIBERATELY.** Four places in this backend build a
/// local-type list, and a rule that has to be remembered at each of them is a rule that goes
/// unimplemented at some of them. Making it part of the signature turns a missed site from
/// a silent wrong answer into a build error.
#[derive(Clone, Copy, Default)]
pub struct Narrowing<'a> {
    /// Per-argument, indexed as `ldarg`/`starg` index them.
    pub args: &'a [Option<ConvKind>],
    /// Per-local, indexed as `ldloc`/`stloc` index them.
    pub locals: &'a [Option<ConvKind>],
    /// Per-argument, indexed as `ldarg` indexes them: the MIR type a BYREF argument points at, from
    /// the signature (`ref long` is `I64`), for the same reason as the widths above -- a
    /// `ManagedPtr` does not say what it addresses. `None` for an argument that is not a byref, and
    /// empty where the caller does not supply them.
    pub pointees: &'a [Option<MirType>],
}

/// Defines a fresh MIR value of `ty` and returns its id.
fn new_value(value_types: &mut Vec<MirType>, ty: MirType) -> ValueId {
    let id = ValueId(value_types.len() as u32);
    value_types.push(ty);
    id
}

/// Negates the float `x` (`ty` is `F32` or `F64`) by reversing its sign bit, and returns the result.
///
/// ECMA-335 4th ed I.12.1.3 says floating-point calculations follow IEC 60559:1989, whose negation
/// reverses the sign; `0 - x` does not, because `0.0 - 0.0` is +0.0 where `-x` of +0.0 is -0.0. .NET
/// reverses a NaN's sign too. MIR has no bitcast, so the bit goes through memory, as
/// `System.BitConverter`'s synthesized bodies reinterpret: `x` is written into a one-cell value type,
/// the 32-bit word holding the sign is read, its top bit flipped and written back, and the cell is read
/// as the float. Every target is little-endian, so that word is the cell's first (`F32`) or second
/// (`F64`), and no step rounds, so every bit but the sign is `x`'s own.
fn negate_float(
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
    x: ValueId,
    ty: MirType,
) -> ValueId {
    let cell = new_value(
        value_types,
        MirType::ValueType {
            handle: TypeHandle(0),
            refs: lamella_ir::RefWords::NONE,
            size: ty.stack_slot_bytes(),
            align: 4,
        },
    );
    insts.push((cell, Inst::InitStruct));
    let stored = new_value(value_types, MirType::I32);
    insts.push((
        stored,
        Inst::FieldStore {
            base: cell,
            offset: 0,
            value: x,
        },
    ));
    let sign_word = if matches!(ty, MirType::F64) { 4 } else { 0 };
    let word = new_value(value_types, MirType::I32);
    insts.push((
        word,
        Inst::FieldLoad {
            base: cell,
            offset: sign_word,
        },
    ));
    let sign = new_value(value_types, MirType::I32);
    insts.push((
        sign,
        Inst::ConstInt {
            ty: MirType::I32,
            value: i64::from(i32::MIN),
        },
    ));
    let flipped = new_value(value_types, MirType::I32);
    insts.push((
        flipped,
        Inst::Binary {
            op: BinOp::Xor,
            lhs: word,
            rhs: sign,
        },
    ));
    let restored = new_value(value_types, MirType::I32);
    insts.push((
        restored,
        Inst::FieldStore {
            base: cell,
            offset: sign_word,
            value: flipped,
        },
    ));
    let result = new_value(value_types, ty);
    insts.push((
        result,
        Inst::FieldLoad {
            base: cell,
            offset: 0,
        },
    ));
    result
}

/// Selects the initializer and any direct target of a constrained call together.
/// A constrained call names a base method, but only an implementation supplied
/// by the value type itself triggers that type's initializer.
fn instruction_initializer(
    inst: &Instruction,
    constrained: Option<&Operand>,
    resolver: &dyn CallResolver,
) -> (Option<TypeInitThunk>, Option<CallInfo>) {
    let trigger = match inst.opcode {
        Opcode::Ldsfld | Opcode::Ldsflda | Opcode::Stsfld => InitTrigger::StaticField,
        Opcode::Newobj => InitTrigger::Method,
        Opcode::Call | Opcode::Callvirt => {
            if let Some(receiver) = constrained {
                let direct = resolver.constrained_call(receiver, &inst.operand);
                if direct.is_some() || resolver.constrained_runs_own_method(receiver, &inst.operand) {
                    return (resolver.type_init_thunk(receiver, InitTrigger::ValueTypeCall), direct);
                }
            }
            InitTrigger::Method
        }
        _ => return (None, None),
    };
    (resolver.type_init_thunk(&inst.operand, trigger), None)
}

/// Folds a block-local integer expression for a fixed buffer or a constant shift count.
/// The result is truncated to the OPERAND's width at every step, because CIL `int32` arithmetic wraps
/// at 32 bits (ECMA-335 6th ed III.3.1, III.1.5): folding in `i64` throughout would answer
/// `0x8000_0000` where the program computes
/// `-2147483648`, which is the shape of silent fold bug this tree has paid for elsewhere.
fn const_value(insts: &[(ValueId, Inst)], value_types: &[MirType], value: ValueId) -> Option<i64> {
    const_fold(insts, value_types, value, 16)
}

/// [`const_value`]'s bounded walk. `fuel` stops a malformed body whose definitions form a cycle.
fn const_fold(
    insts: &[(ValueId, Inst)],
    value_types: &[MirType],
    value: ValueId,
    fuel: u32,
) -> Option<i64> {
    if fuel == 0 {
        return None;
    }
    let defining = insts
        .iter()
        .rev()
        .find_map(|(v, inst)| (*v == value).then_some(inst))?;
    let narrow = |n: i64| match value_types.get(value.index()) {
        Some(MirType::I64) => n,
        _ => i64::from(n as i32),
    };
    match defining {
        Inst::ConstInt { value: n, .. } => Some(*n),
        Inst::Convert {
            value: inner,
            kind: ConvKind::ToNativeInt | ConvKind::RefToInt,
        } => const_fold(insts, value_types, *inner, fuel - 1),
        Inst::Binary { op, lhs, rhs } => {
            let a = const_fold(insts, value_types, *lhs, fuel - 1)?;
            let b = const_fold(insts, value_types, *rhs, fuel - 1)?;
            Some(narrow(match op {
                BinOp::Add => a.wrapping_add(b),
                BinOp::Sub => a.wrapping_sub(b),
                BinOp::Mul => a.wrapping_mul(b),
                BinOp::And => a & b,
                BinOp::Or => a | b,
                BinOp::Xor => a ^ b,
                BinOp::Shl => a.wrapping_shl(b as u32),
                BinOp::ShrSigned => a.wrapping_shr(b as u32),
                BinOp::ShrUnsigned => (a as u64).wrapping_shr(b as u32) as i64,
                _ => return None,
            }))
        }
        _ => None,
    }
}

/// Aligns the start of a fixed frame buffer for every primitive load and store
/// (ECMA-335 6th ed III.3.47). The cell includes the seven bytes alignment can consume.
fn fixed_buffer_address(reserved: u32, types: &mut Vec<MirType>, insts: &mut Vec<(ValueId, Inst)>) -> ValueId {
    let cell = new_value(types, MirType::ValueType {
        handle: TypeHandle(0),
        size: reserved,
        refs: lamella_ir::RefWords::NONE,
        align: 4,
    });
    insts.push((cell, Inst::InitStruct));
    let base = new_value(types, MirType::ManagedPtr);
    insts.push((base, Inst::FieldAddr { base: cell, offset: 0 }));
    let native = to_native_int(base, types, insts);
    let padding = new_value(types, MirType::NativeInt);
    insts.push((padding, Inst::ConstInt { ty: MirType::NativeInt, value: 7 }));
    let upper = new_value(types, MirType::NativeInt);
    insts.push((upper, Inst::Binary { op: BinOp::Add, lhs: native, rhs: padding }));
    let mask = new_value(types, MirType::NativeInt);
    insts.push((mask, Inst::ConstInt { ty: MirType::NativeInt, value: -8 }));
    let aligned = new_value(types, MirType::NativeInt);
    insts.push((aligned, Inst::Binary { op: BinOp::And, lhs: upper, rhs: mask }));
    aligned
}

/// Pushes an integer constant: a new value defined by a `ConstInt`.
fn push_const(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    value: i64,
) {
    let result = new_value(value_types, MirType::I32);
    insts.push((
        result,
        Inst::ConstInt {
            ty: MirType::I32,
            value,
        },
    ));
    stack.push(result);
}

/// Pops two operands (CIL order: the top is the right operand) and pushes a
/// binary operation over them.
fn binary(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    op: BinOp,
) -> Result<(), CilError> {
    let rhs = stack.pop().ok_or(CilError::StackUnderflow)?;
    let lhs = stack.pop().ok_or(CilError::StackUnderflow)?;
    let lty = value_types
        .get(lhs.0 as usize)
        .copied()
        .unwrap_or(MirType::I32);
    let rty = value_types
        .get(rhs.0 as usize)
        .copied()
        .unwrap_or(MirType::I32);
    let rhs = if matches!(op, BinOp::Shl | BinOp::ShrSigned | BinOp::ShrUnsigned) {
        let mask = if matches!(lty, MirType::I64) { 63 } else { 31 };
        match const_value(insts, value_types, rhs) {
            Some(count) if count & !mask != 0 => {
                let masked = new_value(value_types, rty);
                insts.push((
                    masked,
                    Inst::ConstInt {
                        ty: rty,
                        value: count & mask,
                    },
                ));
                masked
            }
            Some(_) => rhs,
            None => {
                let width = new_value(value_types, rty);
                insts.push((
                    width,
                    Inst::ConstInt {
                        ty: rty,
                        value: mask,
                    },
                ));
                let masked = new_value(value_types, rty);
                insts.push((
                    masked,
                    Inst::Binary {
                        op: BinOp::And,
                        lhs: rhs,
                        rhs: width,
                    },
                ));
                masked
            }
        }
    } else {
        rhs
    };
    let is_ptr = |t: MirType| matches!(t, MirType::ManagedPtr | MirType::NativeInt);
    if is_ptr(lty) || is_ptr(rty) {
        let li = reinterpret_word(lhs, lty, value_types, insts);
        let ri = reinterpret_word(rhs, rty, value_types, insts);
        let result = new_value(value_types, MirType::I32);
        insts.push((result, Inst::Binary { op, lhs: li, rhs: ri }));
        let native = lty == MirType::NativeInt || rty == MirType::NativeInt;
        let managed = lty == MirType::ManagedPtr || rty == MirType::ManagedPtr;
        // The difference between two managed pointers is a signed native integer
        // (ECMA-335 6th ed III.1.5, Table III.2).
        let difference = op == BinOp::Sub && lty == MirType::ManagedPtr && rty == MirType::ManagedPtr;
        if difference || (native && !managed) {
            let retyped = new_value(value_types, MirType::NativeInt);
            insts.push((
                retyped,
                Inst::Convert {
                    value: result,
                    kind: ConvKind::ToNativeInt,
                },
            ));
            stack.push(retyped);
            return Ok(());
        }
        stack.push(result);
        return Ok(());
    }
    let result = new_value(value_types, lty);
    insts.push((result, Inst::Binary { op, lhs, rhs }));
    stack.push(result);
    Ok(())
}

/// Puts the address for a null receiver in the place of the method's, on top of the stack, where the target below it is null
/// ([`WITH_NULL_RECEIVER`]). It is settled when the delegate is made, so a call through the delegate costs nothing.
fn bind_null_receiver(
    stack: &mut [ValueId],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<(), CilError> {
    let [.., target, address] = stack else {
        return Err(CilError::StackUnderflow);
    };
    let Some(&(_, Inst::FuncAddr { func })) = insts.iter().rev().find(|(value, _)| value == address) else {
        return Err(CilError::UnresolvedCall);
    };
    if value_types.get(target.index()) != Some(&MirType::ObjectRef) {
        return Ok(());
    }
    let mut emit = |ty: MirType, inst: Inst| {
        let value = new_value(value_types, ty);
        insts.push((value, inst));
        value
    };
    let word = MirType::I32;
    let null = emit(MirType::ObjectRef, Inst::ConstInt { ty: MirType::ObjectRef, value: 0 });
    let is_null = emit(word, Inst::Compare { op: CmpOp::Eq, lhs: *target, rhs: null });
    let for_null = emit(word, Inst::FuncAddr { func: func | WITH_NULL_RECEIVER });
    // `for_null` where `is_null` is 1, and the method's own address where it is 0, without a branch.
    let zero = emit(word, Inst::ConstInt { ty: word, value: 0 });
    let mask = emit(word, Inst::Binary { op: BinOp::Sub, lhs: zero, rhs: is_null });
    let differs = emit(word, Inst::Binary { op: BinOp::Xor, lhs: *address, rhs: for_null });
    let change = emit(word, Inst::Binary { op: BinOp::And, lhs: differs, rhs: mask });
    *address = emit(word, Inst::Binary { op: BinOp::Xor, lhs: *address, rhs: change });
    Ok(())
}

/// Reinterprets a value to a one-word i32 for integer arithmetic: a no-op for an i32, else a `RefToInt`
/// retype of a pointer/reference (same bits, integer type) so a mixed pointer/int `Binary` is well-formed.
fn reinterpret_word(
    value: ValueId,
    ty: MirType,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    if ty == MirType::I32 {
        return value;
    }
    let out = new_value(value_types, MirType::I32);
    insts.push((
        out,
        Inst::Convert {
            kind: ConvKind::RefToInt,
            value,
        },
    ));
    out
}

/// Lowers a `stind.i{1,2,4}`: `*(addr) = value`, a `width`-byte store (the value is on top of the
/// address). The store yields no stack value.
fn stind(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    width: u32,
) -> Result<(), CilError> {
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    let address = stack.pop().ok_or(CilError::StackUnderflow)?;
    let result = new_value(value_types, MirType::I32);
    insts.push((
        result,
        Inst::Store {
            address,
            value,
            width,
        },
    ));
    Ok(())
}

/// The width in bytes and the signedness of an access to a value stored narrower than a word, from
/// the extension a load of it applies; `None` for any other conversion.
///
/// A field access and a token-form access (`ldobj`, `stobj`, `cpobj`) both take their width from
/// here, so the two cannot disagree about how many bytes one type occupies.
pub(crate) fn narrow_access(kind: ConvKind) -> Option<(u8, bool)> {
    match kind {
        ConvKind::SignExtend8 => Some((1, true)),
        ConvKind::ZeroExtend8 => Some((1, false)),
        ConvKind::SignExtend16 => Some((2, true)),
        ConvKind::ZeroExtend16 => Some((2, false)),
        _ => None,
    }
}

/// The refusal for an operand whose type does not lay out: the field that stops it, when the
/// resolver can name one ([`CallResolver::unlaid_field`]), else the unnamed [`CilError::BadOperand`].
fn unlaid(resolver: &dyn CallResolver, operand: &Operand) -> CilError {
    match resolver.unlaid_field(operand) {
        Some((field, field_type)) => CilError::UnlaidField { field, field_type },
        None => CilError::BadOperand,
    }
}

/// The type of the value that an `ldfld` or an `ldsfld` of `operand` loads: the field's, and `int32` where the
/// resolver knows none.
///
/// **A STRUCTURE THAT NO VALUE CAN HAVE THE TYPE OF IS REFUSED BY NAME** ([`CallResolver::unmovable_field`]). As an
/// `int32`, its first word would be moved and the others left behind.
fn loaded_field_type(resolver: &dyn CallResolver, operand: &Operand) -> Result<MirType, CilError> {
    match (resolver.field_type(operand), resolver.unmovable_field(operand)) {
        (None, Some((field, field_type))) => Err(CilError::UnlaidField { field, field_type }),
        (ty, _) => Ok(ty.unwrap_or(MirType::I32)),
    }
}

/// The width and extension a token-form access (`ldobj`, `stobj`, `cpobj`) of `operand` must use,
/// when [`CallResolver::sub_word_scalar`] says the type is narrower than a word; `None` otherwise.
fn sub_word_access(resolver: &dyn CallResolver, operand: &Operand) -> Option<(u32, bool)> {
    let (width, signed) = narrow_access(resolver.sub_word_scalar(operand)?)?;
    Some((u32::from(width), signed))
}

/// Loads a value of the type that `operand` names, which is `ty` on the stack, from `offset` in `base`: an object's payload, or an address. An integer
/// narrower than a word is read by its own width, because another field may stand behind it, or nothing that was ever written.
fn load_value_type(
    resolver: &dyn CallResolver,
    operand: &Operand,
    ty: MirType,
    base: ValueId,
    offset: u32,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let loaded = new_value(value_types, ty);
    let load = match resolver.sub_word_scalar(operand).and_then(narrow_access) {
        Some((size, signed)) => Inst::FieldLoadNarrow { base, offset, size, signed },
        None => Inst::FieldLoad { base, offset },
    };
    insts.push((loaded, load));
    loaded
}

/// Lowers a `ldind.{i,u}{1,2,4}`: `value = *(addr)`, a `width`-byte load sign- or zero-extended to
/// i32 per `signed` (the address is on top; the loaded value replaces it). A `width`-8 load (`ldind.i8`)
/// yields a full i64.
fn ldind(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    width: u32,
    signed: bool,
) -> Result<(), CilError> {
    let address = stack.pop().ok_or(CilError::StackUnderflow)?;
    let result_type = if width == 8 {
        MirType::I64
    } else {
        MirType::I32
    };
    let result = new_value(value_types, result_type);
    insts.push((
        result,
        Inst::Load {
            address,
            width,
            signed,
        },
    ));
    stack.push(result);
    Ok(())
}

/// Lowers an indirect load whose result carries an EXPLICIT type -- `ldind.r{4,8}` (`F32`/`F64`, so an
/// `f64` rides the r0:r1 pair and downstream float ops see the right type), `ldind.ref` (an `ObjectRef`,
/// a GC root), and `ldind.i` (a `NativeInt`). A `width`-byte load, no extension (widths are exact here).
fn ldind_typed(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    result_type: MirType,
    width: u32,
) -> Result<(), CilError> {
    let address = stack.pop().ok_or(CilError::StackUnderflow)?;
    let result = new_value(value_types, result_type);
    insts.push((
        result,
        Inst::Load {
            address,
            width,
            signed: false,
        },
    ));
    stack.push(result);
    Ok(())
}

/// Pops two operands and pushes a comparison yielding 0 or 1.
fn compare(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    op: CmpOp,
) -> Result<(), CilError> {
    let rhs = stack.pop().ok_or(CilError::StackUnderflow)?;
    let lhs = stack.pop().ok_or(CilError::StackUnderflow)?;
    let lty = value_types
        .get(lhs.index())
        .copied()
        .unwrap_or(MirType::I32);
    let rty = value_types
        .get(rhs.index())
        .copied()
        .unwrap_or(MirType::I32);
    let one_word = |t: MirType| {
        matches!(
            t,
            MirType::I32 | MirType::NativeInt | MirType::ObjectRef | MirType::ManagedPtr
        )
    };
    let (lhs, rhs) = if lty != rty && one_word(lty) && one_word(rty) {
        (
            reinterpret_word(lhs, lty, value_types, insts),
            reinterpret_word(rhs, rty, value_types, insts),
        )
    } else {
        (lhs, rhs)
    };
    let result = new_value(value_types, MirType::I32);
    insts.push((result, Inst::Compare { op, lhs, rhs }));
    stack.push(result);
    Ok(())
}

/// Converts the top of stack to `int64` (truncating toward zero, saturating) if it is a float, and
/// leaves any other type alone: the step before `conv.i8` and `conv.u8` widen.
///
/// `signed` is the CLI target's signedness, and it reaches the float helper: `conv.u8` from a float
/// is an unsigned conversion, and taking the signed one instead loses the whole top half of the `u64`
/// range (see [`ConvKind::Float64ToULong`]).
fn float_to_long_first(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    signed: bool,
) -> Result<(), CilError> {
    let top = *stack.last().ok_or(CilError::StackUnderflow)?;
    let kind = match (value_types.get(top.index()), signed) {
        (Some(MirType::F32), true) => ConvKind::Float32ToLong,
        (Some(MirType::F64), true) => ConvKind::Float64ToLong,
        (Some(MirType::F32), false) => ConvKind::Float32ToULong,
        (Some(MirType::F64), false) => ConvKind::Float64ToULong,
        _ => return Ok(()),
    };
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    let result = new_value(value_types, MirType::I64);
    insts.push((result, Inst::Convert { value, kind }));
    stack.push(result);
    Ok(())
}

/// Converts the top of stack to a saturated `int32` (truncating toward zero) if it is a float, and
/// leaves any other type alone: the step before a sub-word narrowing.
///
/// The CLI converts a float to an integer before it narrows (ECMA-335 III.3.27). Without this step
/// the narrow would read the operand's IEEE encoding -- `(byte)255.9` answering 205, the low byte of
/// `0x406FFCCCCCCCCCCD`, rather than 255. Saturating at `int32`'s range and then keeping the low
/// bits gives `(byte)1e10` as 255 and `(short)70000.5` as 4464 (see [`ConvKind`]).
fn float_to_int_first(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<(), CilError> {
    let top = *stack.last().ok_or(CilError::StackUnderflow)?;
    let kind = match value_types.get(top.index()) {
        Some(MirType::F32) => ConvKind::Float32ToInt,
        Some(MirType::F64) => ConvKind::Float64ToInt,
        _ => return Ok(()),
    };
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    let result = new_value(value_types, MirType::I32);
    insts.push((result, Inst::Convert { value, kind }));
    stack.push(result);
    Ok(())
}

/// Converts the top of the stack to a 32-bit integer, as `conv.i4` does when `signed` and `conv.u4` when not.
///
/// From a float both truncate toward zero and saturate: a value past the range's end gives the end, and NaN gives 0. A conv.ovf
/// form has range-checked first, and every value that passes converts exactly. From an integer the word stays as it is, and an
/// int64 gives its low one.
fn to_word(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    signed: bool,
) -> Result<(), CilError> {
    let top = *stack.last().ok_or(CilError::StackUnderflow)?;
    let kind = match (value_types.get(top.index()), signed) {
        (Some(MirType::F32), true) => ConvKind::Float32ToInt,
        (Some(MirType::F64), true) => ConvKind::Float64ToInt,
        (Some(MirType::F32), false) => ConvKind::Float32ToUInt,
        (Some(MirType::F64), false) => ConvKind::Float64ToUInt,
        (Some(MirType::ManagedPtr | MirType::NativeInt | MirType::ObjectRef), _) => ConvKind::RefToInt,
        _ => return narrow_to_i32(value_types, stack, insts),
    };
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    let result = new_value(value_types, MirType::I32);
    insts.push((result, Inst::Convert { value, kind }));
    stack.push(result);
    Ok(())
}

/// Pops one operand and pushes its sub-word width conversion (the CLI's `conv.i1`/
/// `conv.u1`/`conv.i2`/`conv.u2`); the result is `int32`.
fn convert(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    kind: ConvKind,
) -> Result<(), CilError> {
    float_to_int_first(value_types, stack, insts)?;
    narrow_to_i32(value_types, stack, insts)?;
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    let result = new_value(value_types, MirType::I32);
    insts.push((result, Inst::Convert { value, kind }));
    stack.push(result);
    Ok(())
}

/// Widens the top of stack to `int64` (sign- or zero-extended); a no-op if it is already
/// `int64` (the CLI's `conv.i8`/`conv.u8`).
fn widen(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    signed: bool,
) -> Result<(), CilError> {
    float_to_long_first(value_types, stack, insts, signed)?;
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    if value_types.get(value.0 as usize) == Some(&MirType::I64) {
        stack.push(value);
        return Ok(());
    }
    let result = new_value(value_types, MirType::I64);
    insts.push((result, Inst::Widen { value, signed }));
    stack.push(result);
    Ok(())
}

/// Narrows the top of stack to `int32`: truncates an `int64`, or a no-op on a 32-bit value
/// (the CLI's `conv.i4`/`conv.u4`).
fn narrow_to_i32(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<(), CilError> {
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    if value_types.get(value.0 as usize) != Some(&MirType::I64) {
        stack.push(value);
        return Ok(());
    }
    let result = new_value(value_types, MirType::I32);
    insts.push((result, Inst::Truncate { value }));
    stack.push(result);
    Ok(())
}

/// Where a pending `ldloca`/`ldarga` address points -- a local or an argument slot -- which
/// the next field-access or call op resolves to its MIR value.
#[derive(Clone, Copy)]
enum AddrOf {
    /// A local variable, by index.
    Local(usize),
    /// An argument, by index.
    Arg(usize),
}

/// A `ldloca`/`ldarga` address that has been RECORDED rather than pushed, plus the evaluation-stack
/// DEPTH it would have occupied had it been pushed.
///
/// The depth is what makes the record a stack SLOT rather than a side register. CIL puts `&x` on the
/// evaluation stack like any other value, so a second address, or an instruction that reads down to
/// that position, has to see it there. Materializing late without the depth would push the address
/// ABOVE values that were stacked after it and silently reorder the operands.
#[derive(Clone, Copy)]
struct PendingAddr {
    source: AddrOf,
    /// The accumulated `ldflda` field offset -- `&s.inner.f` stays deferred and adds to this.
    offset: u32,
    /// `stack.len()` when the address was recorded: where it belongs if it is materialized.
    depth: usize,
}

/// Count the inputs in each instruction's stack transition (ECMA-335 1st ed III.1.3,
/// Stack Transition Diagram). A signature supplies the count for calls and returns.
/// A recorded address below all the inputs belongs to a later instruction.
fn pending_operand_reads(opcode: Opcode) -> Option<usize> {
    use Opcode::*;
    Some(match opcode {
        Nop | Break | Ldarg0 | Ldarg1 | Ldarg2 | Ldarg3 | LdargS | Ldarg | LdargaS | Ldarga
        | Ldloc0 | Ldloc1 | Ldloc2 | Ldloc3 | LdlocS | Ldloc | LdlocaS | Ldloca | Ldnull
        | LdcI4M1 | LdcI40 | LdcI41 | LdcI42 | LdcI43 | LdcI44 | LdcI45 | LdcI46 | LdcI47
        | LdcI48 | LdcI4S | LdcI4 | LdcI8 | LdcR4 | LdcR8 | Jmp | BrS | Br | Ldstr | Ldsfld
        | Ldsflda | Ldtoken | Endfinally | Leave | LeaveS | Arglist | Ldftn | Unaligned
        | Volatile | Tail | Constrained | Rethrow | Sizeof | Readonly => 0,

        Stloc0 | Stloc1 | Stloc2 | Stloc3 | StlocS | Stloc | StargS | Starg | Dup | Pop
        | BrfalseS | BrtrueS | Brfalse | Brtrue | Switch | LdindI1 | LdindU1 | LdindI2
        | LdindU2 | LdindI4 | LdindU4 | LdindI8 | LdindI | LdindR4 | LdindR8 | LdindRef
        | Neg | Not | ConvI1 | ConvI2 | ConvI4 | ConvI8 | ConvI | ConvU1 | ConvU2 | ConvU4
        | ConvU8 | ConvU | ConvR4 | ConvR8 | ConvRUn | ConvOvfI1Un | ConvOvfI2Un | ConvOvfI4Un
        | ConvOvfI8Un | ConvOvfIUn | ConvOvfU1Un | ConvOvfU2Un | ConvOvfU4Un | ConvOvfU8Un
        | ConvOvfUUn | ConvOvfI1 | ConvOvfI2 | ConvOvfI4 | ConvOvfI8 | ConvOvfI | ConvOvfU1
        | ConvOvfU2 | ConvOvfU4 | ConvOvfU8 | ConvOvfU | Ldobj | Castclass | Isinst | Unbox
        | Throw | Ldfld | Ldflda | Stsfld | Box | Newarr | Ldlen | UnboxAny | Refanyval
        | Ckfinite | Mkrefany | Ldvirtftn | Localloc | Endfilter | Initobj | Refanytype => 1,

        BeqS | BgeS | BgtS | BleS | BltS | BneUnS | BgeUnS | BgtUnS | BleUnS | BltUnS
        | Beq | Bge | Bgt | Ble | Blt | BneUn | BgeUn | BgtUn | BleUn | BltUn | StindRef
        | StindI1 | StindI2 | StindI4 | StindI8 | StindI | StindR4 | StindR8 | Add | Sub
        | Mul | Div | DivUn | Rem | RemUn | And | Or | Xor | Shl | Shr | ShrUn | Cpobj
        | Stfld | Stobj | Ldelema | LdelemI1 | LdelemU1 | LdelemI2 | LdelemU2 | LdelemI4
        | LdelemU4 | LdelemI8 | LdelemI | LdelemR4 | LdelemR8 | LdelemRef | Ldelem | AddOvf
        | AddOvfUn | MulOvf | MulOvfUn | SubOvf | SubOvfUn | Ceq | Cgt | CgtUn | Clt | CltUn => 2,

        StelemI | StelemI1 | StelemI2 | StelemI4 | StelemI8 | StelemR4 | StelemR8 | StelemRef
        | Stelem | Cpblk | Initblk => 3,

        Call | Calli | Callvirt | Newobj | Ret => return None,
    })
}

/// Puts a recorded address on the evaluation stack, at the depth it was recorded, and returns it.
///
/// `addr_base` resolves the record's source to the local's or argument's MIR value -- for a struct
/// that value IS the slot -- and the offset-carrying `FieldAddr` turns it into a real managed
/// pointer. `insert` rather than `push`, because values stacked after the record belong above it.
fn materialize_pending(
    pending: PendingAddr,
    stack: &mut Vec<ValueId>,
    locals: &mut [Option<ValueId>],
    local_types: &[MirType],
    args: &[ValueId],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<ValueId, CilError> {
    let base = addr_base(pending.source, locals, local_types, args, value_types, insts)?;
    let addr = new_value(value_types, MirType::ManagedPtr);
    insts.push((
        addr,
        Inst::FieldAddr {
            base,
            offset: pending.offset,
        },
    ));
    let at = pending.depth.min(stack.len());
    stack.insert(at, addr);
    Ok(addr)
}

/// Where a recorded address sits against the operands of the instruction being lowered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordedSlot {
    /// Below every operand: the address belongs to a later instruction, and this one never reaches it.
    /// `p.X = src.F` is `ldloca p; ldloc src; ldfld F; stfld X`, and `&p` is the `stfld`'s, not the
    /// `ldfld`'s.
    Below,
    /// The deepest operand: an instance call's receiver, the object of `ldfld`, `stfld` or `ldflda`,
    /// the target of `initobj`.
    Deepest,
    /// An operand above the deepest one: an `out` or `ref` argument after the receiver
    /// (`obj.M(out s)` is `ldloc obj; ldloca s; callvirt`), or the value `stfld` stores.
    Above,
}

/// Where a recorded address sits against an instruction that takes `operands` values off a stack
/// `stack_len` values tall.
///
/// Pushed, the address would occupy slot `pending.depth` of a stack one value taller than
/// `stack_len`, and the instruction takes the top `operands` slots of that stack. An instruction that
/// takes more values than that stack holds reads every slot, the address included, so the address
/// counts as an operand above the deepest one and the shortfall is reported where the values are
/// taken off.
fn recorded_slot(pending: &PendingAddr, stack_len: usize, operands: usize) -> RecordedSlot {
    match (stack_len + 1).checked_sub(operands) {
        Some(deepest) if pending.depth < deepest => RecordedSlot::Below,
        Some(deepest) if pending.depth == deepest => RecordedSlot::Deepest,
        _ => RecordedSlot::Above,
    }
}

/// THE ONE RULE FOR A RECORDED ADDRESS, asked by every instruction that takes values off the stack.
///
/// The instruction takes `operands` values. It is handed the record only when the address is its
/// DEEPEST operand and it can use an address there directly (`takes_address`): an instance call's
/// receiver, the object of a field access, the target of `initobj`. When it reads the address's slot
/// any other way, the address is materialized at its depth ([`materialize_pending`]) and taken off
/// with the other values. When the address lies below every operand, it is left recorded for the
/// later instruction it belongs to. A record that an instruction neither takes nor materializes is
/// therefore always one it never reaches.
#[allow(clippy::too_many_arguments)]
fn take_recorded_operand(
    last_local_addr: &mut Option<PendingAddr>,
    operands: usize,
    takes_address: bool,
    stack: &mut Vec<ValueId>,
    locals: &mut [Option<ValueId>],
    local_types: &[MirType],
    args: &[ValueId],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<Option<PendingAddr>, CilError> {
    let Some(pending) = *last_local_addr else {
        return Ok(None);
    };
    match recorded_slot(&pending, stack.len(), operands) {
        RecordedSlot::Below => Ok(None),
        RecordedSlot::Deepest if takes_address => {
            *last_local_addr = None;
            Ok(Some(pending))
        }
        RecordedSlot::Deepest | RecordedSlot::Above => {
            *last_local_addr = None;
            materialize_pending(
                pending,
                stack,
                locals,
                local_types,
                args,
                value_types,
                insts,
            )?;
            Ok(None)
        }
    }
}

/// Records a `ldloca`/`ldarga` address, materializing whatever was already pending.
///
/// TWO ADDRESSES CAN BE LIVE AT ONCE, AND THE OLDER ONE IS DEEPER. A user-defined operator is the
/// ordinary shape: `Vec operator +(Vec a, Vec b)` compiles to `ldloca r; ldarga a; ldfld X;
/// ldarga b; ldfld X; add; stfld X` -- the destination `&r` is recorded first and read last, across
/// two `ldarga`/`ldfld` pairs that each record an address of their own. A single-slot record loses
/// `&r` at the first `ldarga`, and the `stfld` then has no base to store through.
#[allow(clippy::too_many_arguments)]
fn record_pending_addr(
    source: AddrOf,
    last_local_addr: &mut Option<PendingAddr>,
    stack: &mut Vec<ValueId>,
    locals: &mut [Option<ValueId>],
    local_types: &[MirType],
    args: &[ValueId],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<(), CilError> {
    if let Some(previous) = last_local_addr.take() {
        materialize_pending(previous, stack, locals, local_types, args, value_types, insts)?;
    }
    *last_local_addr = Some(PendingAddr {
        source,
        offset: 0,
        depth: stack.len(),
    });
    Ok(())
}

impl AddrOf {
    /// The MIR value of the addressed local or argument, if defined.
    fn value(self, locals: &[Option<ValueId>], args: &[ValueId]) -> Option<ValueId> {
        match self {
            AddrOf::Local(n) => locals.get(n).and_then(|v| *v),
            AddrOf::Arg(n) => args.get(n).copied(),
        }
    }
}

/// Whether a primitive local of this type is memory-backed as a one-cell value type when its address
/// is taken: the scalar numeric and native-integer types. A value type already carries its own address
/// (its slot is the instance), and an object reference / managed pointer / tagged value is a collector
/// root whose address-taking needs GC-map support, so those are excluded. An object reference whose address is needed has
/// a cell that the collector traces ([`cell_type`]).
fn is_cell_backable(ty: MirType) -> bool {
    matches!(
        ty,
        MirType::I32 | MirType::I64 | MirType::NativeInt | MirType::F32 | MirType::F64
    )
}

/// The type of the cell that holds a local or an argument in memory: a structure's own type, or one slot for any other
/// value. The collector traces the slot of a reference.
fn cell_type(held: MirType) -> MirType {
    match held {
        MirType::ValueType { .. } => held,
        MirType::ObjectRef => MirType::ValueType {
            handle: crate::stackmaps::REF_CELL_HANDLE,
            size: held.stack_slot_bytes(),
            refs: lamella_ir::RefWords::at_word(0),
            align: 4,
        },
        _ => MirType::ValueType {
            handle: TypeHandle(0),
            size: held.stack_slot_bytes(),
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        },
    }
}

/// Resolves a pending address source to the MIR value it points at, allocating an
/// uninitialized struct local's zeroed slot on demand: `Point a; a.X = 1;` (definite
/// assignment, no `initobj`) writes through `&a` before `a` is ever stored, and an in-place
/// `new A(...)` constructs into one. Arguments are always defined on entry, so the fill-in
/// is locals-only.
///
/// The value of a structure is its storage. An argument of any other type is refused here: one whose address is needed has a
/// cell, and the address of that cell is never pending.
fn addr_base(
    source: AddrOf,
    locals: &mut [Option<ValueId>],
    local_types: &[MirType],
    args: &[ValueId],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<ValueId, CilError> {
    if let Some(base) = source.value(locals, args) {
        if matches!(source, AddrOf::Arg(_)) && !matches!(value_types[base.index()], MirType::ValueType { .. }) {
            return Err(CilError::Unsupported(Opcode::Ldarga));
        }
        return Ok(base);
    }
    let AddrOf::Local(n) = source else {
        return Err(CilError::BadOperand);
    };
    let ty = local_types.get(n).copied().unwrap_or(MirType::I32);
    let slot = new_value(value_types, ty);
    let init = if matches!(ty, MirType::ValueType { .. }) {
        Inst::InitStruct
    } else {
        Inst::ConstInt { ty, value: 0 }
    };
    insts.push((slot, init));
    *locals.get_mut(n).ok_or(CilError::BadOperand)? = Some(slot);
    Ok(slot)
}

/// ECMA-335 III.2.1's second case for `constrained. T` + `callvirt`: T does NOT provide the method,
/// so the byref receiver is dereferenced, the value BOXED, and the boxed object passed as `this`.
///
/// The box is not an optimization the prefix lets us skip -- it is what the standard requires, and
/// for the same reason on this tier as on a JIT: the callee is a base-class body reached through the
/// object's TypeDesc (`object::ToString` answers the descriptor's name word), and a bare `&T` carries
/// no header to read one from. On .NET, `constrained.` on an inherited `ToString()` allocates the
/// same box an explicit `box` does, so the prefix buys no allocation either.
///
/// The emitted pair is exactly [`Opcode::Box`]'s -- an `Alloc` plus a `FieldStore` of the value at
/// offset 0 -- so a call spelled `ldloc; box; callvirt` and one spelled
/// `ldloca; constrained.; callvirt` lower identically.
#[allow(clippy::too_many_arguments)]
fn box_constrained_receiver(
    constrained: &Operand,
    resolver: &dyn CallResolver,
    pending: Option<PendingAddr>,
    stack: &mut Vec<ValueId>,
    locals: &mut [Option<ValueId>],
    local_types: &[MirType],
    args: &[ValueId],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<ValueId, CilError> {
    let layout = resolver
        .boxed_layout(constrained)
        .ok_or(CilError::BadOperand)?;
    let value = match pending {
        Some(PendingAddr { source, offset: 0, .. }) => {
            addr_base(source, locals, local_types, args, value_types, insts)?
        }
        Some(PendingAddr { source, offset, .. }) => {
            let base = addr_base(source, locals, local_types, args, value_types, insts)?;
            let ty = resolver
                .boxed_value_type(constrained)
                .unwrap_or(MirType::I32);
            load_value_type(resolver, constrained, ty, base, offset, value_types, insts)
        }
        None => {
            let address = stack.pop().ok_or(CilError::StackUnderflow)?;
            let ty = resolver
                .boxed_value_type(constrained)
                .unwrap_or(MirType::I32);
            load_value_type(resolver, constrained, ty, address, 0, value_types, insts)
        }
    };
    let obj = new_value(value_types, MirType::ObjectRef);
    insts.push((
        obj,
        Inst::Alloc {
            handle: layout.handle,
            payload_size: layout.size,
            ref_offsets: layout.reference_offsets.into_boxed_slice(),
        },
    ));
    let placeholder = new_value(value_types, MirType::I32);
    insts.push((
        placeholder,
        Inst::FieldStore {
            base: obj,
            offset: 0,
            value,
        },
    ));
    Ok(obj)
}

/// Where the elements start, and how many bytes they take, in the array that the instructions directly before `code[call]` make: a constant for each
/// length, `newarr` or the constructor of a rectangular array, and then the `dup` and the `ldtoken` that stand before a call of `InitializeArray`.
/// A C# compiler writes an array of constants so. `None` for any other code, and where a jump goes into the middle of it.
fn array_of_constant_size(code: &[Instruction], call: usize, resolver: &dyn CallResolver) -> Option<(u32, u32)> {
    let [lengths @ .., allocation, copy, token] = &code[..call] else {
        return None;
    };
    if copy.opcode != Opcode::Dup || token.opcode != Opcode::Ldtoken {
        return None;
    }
    let (rank, element_size) = match allocation.opcode {
        Opcode::Newarr => (1, resolver.array_element(&allocation.operand)?.element_size),
        Opcode::Newobj => match (resolver.array_2d_op(&allocation.operand), resolver.array_md_op(&allocation.operand)) {
            (Some(Array2DOp::New { element_size, .. }), _) => (2, element_size),
            (_, Some(ArrayMDOp::New { element_size, rank, .. })) => (rank, element_size),
            _ => return None,
        },
        _ => return None,
    };
    let first = lengths.len().checked_sub(rank)?;
    let bytes = lengths[first..]
        .iter()
        .try_fold(element_size, |all, length| all.checked_mul(constant_length(length)?))?;
    let enters = |target: u32| (first + 1..=call).contains(&(target as usize));
    let entered = code.iter().any(|inst| match &inst.operand {
        Operand::Target(target) => enters(*target),
        Operand::Switch(targets) => targets.iter().any(|&target| enters(target)),
        _ => false,
    });
    (!entered).then_some((4 * rank as u32, bytes))
}

/// The length that an instruction of the `ldc.i4` family pushes.
fn constant_length(inst: &Instruction) -> Option<u32> {
    match (inst.opcode, &inst.operand) {
        (Opcode::LdcI40, _) => Some(0),
        (Opcode::LdcI41, _) => Some(1),
        (Opcode::LdcI42, _) => Some(2),
        (Opcode::LdcI43, _) => Some(3),
        (Opcode::LdcI44, _) => Some(4),
        (Opcode::LdcI45, _) => Some(5),
        (Opcode::LdcI46, _) => Some(6),
        (Opcode::LdcI47, _) => Some(7),
        (Opcode::LdcI48, _) => Some(8),
        (Opcode::LdcI4S, Operand::Int8(n)) => u32::try_from(*n).ok(),
        (Opcode::LdcI4, Operand::Int32(n)) => u32::try_from(*n).ok(),
        _ => None,
    }
}

/// Applies one value-producing CIL instruction to the abstract state. Control-flow
/// terminators (`ret` and the branches) are handled by the caller, not here.
#[allow(clippy::too_many_arguments)]
fn apply_value_op(
    inst: &Instruction,
    can_throw_tag: bool,
    pending_throw: &mut Option<ThrowOperand>,
    after_a_constant: bool,
    filled: Option<(u32, u32)>,
    copies_argument: bool,
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    locals: &mut [Option<ValueId>],
    local_types: &[MirType],
    args: &[ValueId],
    insts: &mut Vec<(ValueId, Inst)>,
    strings: &mut Vec<(ValueId, Box<[u16]>)>,
    resolver: &dyn CallResolver,
    last_local_addr: &mut Option<PendingAddr>,
    direct_address: Option<PendingAddr>,
    pending_constrained: &mut Option<Operand>,
    constrained_direct: Option<CallInfo>,
    mem_elem: &[Option<MirType>],
    arg_cells: &[Option<ValueId>],
    promoted_arg: &[Option<usize>],
    narrowing: Narrowing<'_>,
) -> Result<(), CilError> {
    match inst.opcode {
        Opcode::Nop => {}
        Opcode::Constrained => {
            if !matches!(inst.operand, Operand::Token(_)) {
                return Err(CilError::BadOperand);
            }
            *pending_constrained = Some(inst.operand.clone());
        }
        Opcode::Ldarg0 => read_arg(arg_cells, promoted_arg, copies_argument, value_types, args, locals, stack, insts, 0)?,
        Opcode::Ldarg1 => read_arg(arg_cells, promoted_arg, copies_argument, value_types, args, locals, stack, insts, 1)?,
        Opcode::Ldarg2 => read_arg(arg_cells, promoted_arg, copies_argument, value_types, args, locals, stack, insts, 2)?,
        Opcode::Ldarg3 => read_arg(arg_cells, promoted_arg, copies_argument, value_types, args, locals, stack, insts, 3)?,
        Opcode::LdargS | Opcode::Ldarg => {
            let Operand::Variable(n) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            read_arg(arg_cells, promoted_arg, copies_argument, value_types, args, locals, stack, insts, *n as usize)?;
        }
        Opcode::StargS | Opcode::Starg => {
            let Operand::Variable(n) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            write_arg(
                arg_cells,
                promoted_arg,
                value_types,
                locals,
                stack,
                local_types,
                insts,
                *n as usize,
                narrowing.args.get(*n as usize).copied().flatten(),
            )?;
        }
        Opcode::Ldloc0 => read_local(
            mem_elem,
            value_types,
            locals,
            local_types,
            args,
            stack,
            insts,
            0,
        )?,
        Opcode::Ldloc1 => read_local(
            mem_elem,
            value_types,
            locals,
            local_types,
            args,
            stack,
            insts,
            1,
        )?,
        Opcode::Ldloc2 => read_local(
            mem_elem,
            value_types,
            locals,
            local_types,
            args,
            stack,
            insts,
            2,
        )?,
        Opcode::Ldloc3 => read_local(
            mem_elem,
            value_types,
            locals,
            local_types,
            args,
            stack,
            insts,
            3,
        )?,
        Opcode::LdlocS | Opcode::Ldloc => {
            let Operand::Variable(n) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            read_local(
                mem_elem,
                value_types,
                locals,
                local_types,
                args,
                stack,
                insts,
                *n as usize,
            )?;
        }
        Opcode::Stloc0 => write_local(
            mem_elem,
            value_types,
            locals,
            local_types,
            args,
            stack,
            insts,
            0,
            narrowing.locals.get(0).copied().flatten(),
        )?,
        Opcode::Stloc1 => write_local(
            mem_elem,
            value_types,
            locals,
            local_types,
            args,
            stack,
            insts,
            1,
            narrowing.locals.get(1).copied().flatten(),
        )?,
        Opcode::Stloc2 => write_local(
            mem_elem,
            value_types,
            locals,
            local_types,
            args,
            stack,
            insts,
            2,
            narrowing.locals.get(2).copied().flatten(),
        )?,
        Opcode::Stloc3 => write_local(
            mem_elem,
            value_types,
            locals,
            local_types,
            args,
            stack,
            insts,
            3,
            narrowing.locals.get(3).copied().flatten(),
        )?,
        Opcode::StlocS | Opcode::Stloc => {
            let Operand::Variable(n) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            write_local(
                mem_elem,
                value_types,
                locals,
                local_types,
                args,
                stack,
                insts,
                *n as usize,
                narrowing.locals.get(*n as usize).copied().flatten(),
            )?;
        }
        Opcode::Ldnull => {
            let result = new_value(value_types, MirType::ObjectRef);
            insts.push((
                result,
                Inst::ConstInt {
                    ty: MirType::ObjectRef,
                    value: 0,
                },
            ));
            stack.push(result);
        }
        Opcode::Calli => {
            // The pointer sits above the arguments (ECMA-335 1st ed III.3.20,
            // calli - indirect method call). The selected entry checks its type.
            let (count, result_type) = resolver.static_calli_signature(&inst.operand)
                .ok_or(CilError::Unsupported(Opcode::Calli))?;
            take_recorded_operand(
                last_local_addr, count + 1, false, stack, locals, local_types, args, value_types, insts,
            )?;
            let target = stack.pop().ok_or(CilError::StackUnderflow)?;
            let start = stack.len().checked_sub(count).ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, result_type.unwrap_or(MirType::I32));
            insts.push((result, Inst::CallIndirect {
                target, args: stack.split_off(start), returns_value: result_type.is_some(),
            }));
            if result_type.is_some() {
                stack.push(result);
            }
        }
        Opcode::Ldftn => {
            let info = resolver
                .resolve(&inst.operand)
                .ok_or_else(|| unresolved_call(resolver, &inst.operand))?;
            let CallTarget::Internal(func) = info.target else {
                return Err(CilError::UnresolvedCall);
            };
            let result = new_value(value_types, MirType::I32);
            insts.push((result, Inst::FuncAddr { func }));
            stack.push(result);
        }
        Opcode::Ldvirtftn => {
            let object = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::I32);
            if let Some(tag) = resolver.interface_call_tag(&inst.operand) {
                insts.push((result, Inst::InterfaceFuncAddr { object, tag }));
            } else if let Some(slot) = resolver.virtual_slot(&inst.operand) {
                insts.push((
                    result,
                    Inst::VirtualFuncAddr {
                        object,
                        slot: slot as u32,
                        declaring_type: resolver.virtual_declaring_type(&inst.operand),
                    },
                ));
            } else {
                let info = resolver
                    .resolve(&inst.operand)
                    .ok_or_else(|| unresolved_call(resolver, &inst.operand))?;
                let CallTarget::Internal(func) = info.target else {
                    return Err(CilError::UnresolvedCall);
                };
                insts.push((result, Inst::FuncAddr { func }));
            }
            stack.push(result);
        }
        Opcode::LdcI4M1 => push_const(value_types, stack, insts, -1),
        Opcode::LdcI40 => push_const(value_types, stack, insts, 0),
        Opcode::LdcI41 => push_const(value_types, stack, insts, 1),
        Opcode::LdcI42 => push_const(value_types, stack, insts, 2),
        Opcode::LdcI43 => push_const(value_types, stack, insts, 3),
        Opcode::LdcI44 => push_const(value_types, stack, insts, 4),
        Opcode::LdcI45 => push_const(value_types, stack, insts, 5),
        Opcode::LdcI46 => push_const(value_types, stack, insts, 6),
        Opcode::LdcI47 => push_const(value_types, stack, insts, 7),
        Opcode::LdcI48 => push_const(value_types, stack, insts, 8),
        Opcode::LdcI4S => {
            let Operand::Int8(v) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            push_const(value_types, stack, insts, i64::from(*v));
        }
        Opcode::LdcI4 => {
            let Operand::Int32(v) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            push_const(value_types, stack, insts, i64::from(*v));
        }
        Opcode::LdcI8 => {
            let Operand::Int64(v) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            let result = new_value(value_types, MirType::I64);
            insts.push((
                result,
                Inst::ConstInt {
                    ty: MirType::I64,
                    value: *v,
                },
            ));
            stack.push(result);
        }
        Opcode::Sizeof => {
            // Push the variable's size in bytes (ECMA-334 2nd ed 25.5.8, The sizeof operator).
            // When there is no local layout, ask the resolver for the storage width of the
            // primitive or pointer. A stack slot can be wider than the variable it holds.
            let size = resolver
                .value_type_cell(&inst.operand)
                .map(|(size, ..)| size)
                .or_else(|| resolver.primitive_sizeof(&inst.operand))
                .ok_or(CilError::Unsupported(inst.opcode))?;
            push_const(value_types, stack, insts, i64::from(size));
        }
        Opcode::Ldtoken => {
            if let Some(array) = resolver.runtime_array_type(&inst.operand) {
                let result = emit_array_components(Some(&array), value_types, insts)
                    .ok_or(CilError::Unsupported(inst.opcode))?;
                stack.push(result);
                return Ok(());
            }
            let handle = match resolver.field_data(&inst.operand) {
                Some(bytes) => Inst::DataAddr { bytes },
                None => Inst::TypeDescAddr {
                    handle: resolver
                        .runtime_type_handle(&inst.operand)
                        .ok_or(CilError::Unsupported(inst.opcode))?,
                },
            };
            let result = new_value(value_types, MirType::I32);
            insts.push((result, handle));
            stack.push(result);
        }
        Opcode::LdcR4 => {
            let Operand::Float32(v) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            let result = new_value(value_types, MirType::F32);
            insts.push((
                result,
                Inst::ConstInt {
                    ty: MirType::F32,
                    value: i64::from(v.to_bits()),
                },
            ));
            stack.push(result);
        }
        Opcode::LdcR8 => {
            let Operand::Float64(v) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            let result = new_value(value_types, MirType::F64);
            insts.push((
                result,
                Inst::ConstInt {
                    ty: MirType::F64,
                    value: v.to_bits() as i64,
                },
            ));
            stack.push(result);
        }
        Opcode::Volatile | Opcode::Unaligned | Opcode::Tail | Opcode::Readonly => {}
        Opcode::Add | Opcode::AddOvf | Opcode::AddOvfUn => {
            binary(value_types, stack, insts, BinOp::Add)?
        }
        Opcode::Sub | Opcode::SubOvf | Opcode::SubOvfUn => {
            binary(value_types, stack, insts, BinOp::Sub)?
        }
        Opcode::Mul | Opcode::MulOvf | Opcode::MulOvfUn => {
            binary(value_types, stack, insts, BinOp::Mul)?
        }
        Opcode::And => binary(value_types, stack, insts, BinOp::And)?,
        Opcode::Or => binary(value_types, stack, insts, BinOp::Or)?,
        Opcode::Xor => binary(value_types, stack, insts, BinOp::Xor)?,
        Opcode::Shl => binary(value_types, stack, insts, BinOp::Shl)?,
        Opcode::Shr => binary(value_types, stack, insts, BinOp::ShrSigned)?,
        Opcode::ShrUn => binary(value_types, stack, insts, BinOp::ShrUnsigned)?,
        Opcode::Div => binary(value_types, stack, insts, BinOp::DivSigned)?,
        Opcode::DivUn => binary(value_types, stack, insts, BinOp::DivUnsigned)?,
        Opcode::Rem => binary(value_types, stack, insts, BinOp::RemSigned)?,
        Opcode::RemUn => binary(value_types, stack, insts, BinOp::RemUnsigned)?,
        Opcode::Ceq => compare(value_types, stack, insts, CmpOp::Eq)?,
        Opcode::Cgt => compare(value_types, stack, insts, CmpOp::SignedGt)?,
        Opcode::CgtUn => compare(value_types, stack, insts, CmpOp::UnsignedGt)?,
        Opcode::Clt => compare(value_types, stack, insts, CmpOp::SignedLt)?,
        Opcode::CltUn => compare(value_types, stack, insts, CmpOp::UnsignedLt)?,
        Opcode::Neg => {
            let x = stack.pop().ok_or(CilError::StackUnderflow)?;
            let ty = value_types.get(x.index()).copied().unwrap_or(MirType::I32);
            let result = if matches!(ty, MirType::F32 | MirType::F64) {
                negate_float(value_types, insts, x, ty)
            } else {
                let zero = new_value(value_types, ty);
                insts.push((zero, Inst::ConstInt { ty, value: 0 }));
                let result = new_value(value_types, ty);
                insts.push((
                    result,
                    Inst::Binary {
                        op: BinOp::Sub,
                        lhs: zero,
                        rhs: x,
                    },
                ));
                result
            };
            stack.push(result);
        }
        Opcode::Not => {
            let x = stack.pop().ok_or(CilError::StackUnderflow)?;
            let ty = value_types[x.index()];
            if !matches!(ty, MirType::I32 | MirType::I64 | MirType::NativeInt) {
                return Err(CilError::Unsupported(Opcode::Not));
            }
            // Complement every bit of the operand at its own width (ECMA-335 6th ed III.3.52).
            let ones = new_value(value_types, ty);
            insts.push((ones, Inst::ConstInt { ty, value: -1 }));
            let result = new_value(value_types, ty);
            insts.push((
                result,
                Inst::Binary {
                    op: BinOp::Xor,
                    lhs: x,
                    rhs: ones,
                },
            ));
            stack.push(result);
        }
        Opcode::ConvI1 => convert(value_types, stack, insts, ConvKind::SignExtend8)?,
        Opcode::ConvU1 => convert(value_types, stack, insts, ConvKind::ZeroExtend8)?,
        Opcode::ConvI2 => convert(value_types, stack, insts, ConvKind::SignExtend16)?,
        Opcode::ConvU2 => convert(value_types, stack, insts, ConvKind::ZeroExtend16)?,
        Opcode::ConvOvfI1 => convert(value_types, stack, insts, ConvKind::SignExtend8)?,
        Opcode::ConvOvfU1 => convert(value_types, stack, insts, ConvKind::ZeroExtend8)?,
        Opcode::ConvOvfI2 => convert(value_types, stack, insts, ConvKind::SignExtend16)?,
        Opcode::ConvOvfU2 => convert(value_types, stack, insts, ConvKind::ZeroExtend16)?,
        Opcode::ConvOvfI1Un => convert(value_types, stack, insts, ConvKind::SignExtend8)?,
        Opcode::ConvOvfU1Un => convert(value_types, stack, insts, ConvKind::ZeroExtend8)?,
        Opcode::ConvOvfI2Un => convert(value_types, stack, insts, ConvKind::SignExtend16)?,
        Opcode::ConvOvfU2Un => convert(value_types, stack, insts, ConvKind::ZeroExtend16)?,
        Opcode::ConvI8 | Opcode::ConvOvfI8 => widen(value_types, stack, insts, true)?,
        Opcode::ConvU8 | Opcode::ConvOvfU8 => widen(value_types, stack, insts, false)?,
        Opcode::ConvOvfI8Un | Opcode::ConvOvfU8Un => widen(value_types, stack, insts, false)?,
        Opcode::ConvI4 | Opcode::ConvOvfI4 | Opcode::ConvOvfI4Un => to_word(value_types, stack, insts, true)?,
        Opcode::ConvU4 | Opcode::ConvOvfU4 | Opcode::ConvOvfU4Un => to_word(value_types, stack, insts, false)?,
        Opcode::ConvOvfI | Opcode::ConvOvfIUn | Opcode::ConvOvfU | Opcode::ConvOvfUUn => {
            let signed = matches!(inst.opcode, Opcode::ConvOvfI | Opcode::ConvOvfIUn);
            to_word(value_types, stack, insts, signed)?;
            let word = stack.pop().ok_or(CilError::StackUnderflow)?;
            stack.push(to_native_int(word, value_types, insts));
        }
        Opcode::ConvR4 => {
            let top = *stack.last().ok_or(CilError::StackUnderflow)?;
            let kind = match value_types.get(top.index()) {
                Some(MirType::I32 | MirType::NativeInt) => Some(ConvKind::IntToFloat32),
                Some(MirType::I64) => Some(ConvKind::LongToFloat32),
                Some(MirType::F64) => Some(ConvKind::Float64ToFloat32),
                Some(MirType::F32) => None,
                _ => return Err(CilError::Unsupported(inst.opcode)),
            };
            if let Some(kind) = kind {
                let value = stack.pop().ok_or(CilError::StackUnderflow)?;
                let result = new_value(value_types, MirType::F32);
                insts.push((result, Inst::Convert { value, kind }));
                stack.push(result);
            }
        }
        Opcode::ConvR8 => {
            let top = *stack.last().ok_or(CilError::StackUnderflow)?;
            let kind = match value_types.get(top.index()) {
                Some(MirType::I32 | MirType::NativeInt) => Some(ConvKind::IntToFloat64),
                Some(MirType::I64) => Some(ConvKind::LongToFloat64),
                Some(MirType::F32) => Some(ConvKind::Float32ToFloat64),
                Some(MirType::F64) => None,
                _ => return Err(CilError::Unsupported(inst.opcode)),
            };
            if let Some(kind) = kind {
                let value = stack.pop().ok_or(CilError::StackUnderflow)?;
                let result = new_value(value_types, MirType::F64);
                insts.push((result, Inst::Convert { value, kind }));
                stack.push(result);
            }
        }
        Opcode::ConvRUn => {
            let top = *stack.last().ok_or(CilError::StackUnderflow)?;
            let kind = match value_types.get(top.index()) {
                Some(MirType::I32 | MirType::NativeInt) => ConvKind::UIntToFloat64,
                Some(MirType::I64) => ConvKind::ULongToFloat64,
                _ => return Err(CilError::Unsupported(inst.opcode)),
            };
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::F64);
            insts.push((result, Inst::Convert { value, kind }));
            stack.push(result);
        }
        Opcode::Pop => {
            stack.pop().ok_or(CilError::StackUnderflow)?;
        }
        Opcode::Dup => {
            let top = *stack.last().ok_or(CilError::StackUnderflow)?;
            stack.push(top);
        }
        Opcode::ConvI | Opcode::ConvU => {
            let top = *stack.last().ok_or(CilError::StackUnderflow)?;
            if value_types.get(top.index()).is_some_and(|ty| ty.is_float()) {
                to_word(value_types, stack, insts, inst.opcode == Opcode::ConvI)?;
            }
            let value = *stack.last().ok_or(CilError::StackUnderflow)?;
            if value_types.get(value.index()) != Some(&MirType::NativeInt) {
                stack.pop();
                let native = to_native_int(value, value_types, insts);
                stack.push(native);
            }
        }
        Opcode::StindI1 => stind(value_types, stack, insts, 1)?,
        Opcode::StindI2 => stind(value_types, stack, insts, 2)?,
        Opcode::StindI4 => stind(value_types, stack, insts, 4)?,
        Opcode::StindI8 => stind(value_types, stack, insts, 8)?,
        Opcode::StindR4 => stind(value_types, stack, insts, 4)?,
        Opcode::StindR8 => stind(value_types, stack, insts, 8)?,
        Opcode::StindRef => {
            let value = *stack.last().ok_or(CilError::StackUnderflow)?;
            if value_types.get(value.index()) != Some(&MirType::ObjectRef) {
                return Err(CilError::NonReferenceIndirect(Opcode::StindRef));
            }
            stind(value_types, stack, insts, 4)?
        }
        Opcode::StindI => stind(value_types, stack, insts, 4)?,
        Opcode::LdindI1 => ldind(value_types, stack, insts, 1, true)?,
        Opcode::LdindU1 => ldind(value_types, stack, insts, 1, false)?,
        Opcode::LdindI2 => ldind(value_types, stack, insts, 2, true)?,
        Opcode::LdindU2 => ldind(value_types, stack, insts, 2, false)?,
        Opcode::LdindI4 | Opcode::LdindU4 => ldind(value_types, stack, insts, 4, false)?,
        Opcode::LdindI8 => ldind(value_types, stack, insts, 8, false)?,
        Opcode::LdindR4 => ldind_typed(value_types, stack, insts, MirType::F32, 4)?,
        Opcode::LdindR8 => ldind_typed(value_types, stack, insts, MirType::F64, 8)?,
        Opcode::LdindRef => ldind_typed(value_types, stack, insts, MirType::ObjectRef, 4)?,
        Opcode::LdindI => ldind_typed(value_types, stack, insts, MirType::NativeInt, 4)?,
        Opcode::Cpblk => {
            let size = stack.pop().ok_or(CilError::StackUnderflow)?;
            let src = stack.pop().ok_or(CilError::StackUnderflow)?;
            let dst = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::I32);
            insts.push((result, Inst::CopyBlock { dst, src, size }));
        }
        Opcode::Initblk => {
            let size = stack.pop().ok_or(CilError::StackUnderflow)?;
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let dst = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::I32);
            insts.push((result, Inst::FillBlock { dst, value, size }));
        }
        Opcode::Ldstr => {
            let utf16 = resolver
                .user_string(&inst.operand)
                .ok_or(CilError::UnresolvedCall)?;
            let value = new_value(value_types, MirType::ObjectRef);
            insts.push((value, Inst::StringLiteral {
                utf16: utf16.clone(),
            }));
            strings.push((value, utf16));
            stack.push(value);
        }
        Opcode::Call | Opcode::Callvirt => {
            let constrained = pending_constrained.take();
            let mut take_arguments = |count| {
                take_recorded_operand(
                    last_local_addr, count, false, stack, locals, local_types, args, value_types, insts,
                ).map(|_| ())
            };
            if let Some((arg_count, result_type)) = resolver.delegate_invoke_args(&inst.operand) {
                take_arguments(arg_count + 1)?;
                let mut args = Vec::with_capacity(arg_count);
                for _ in 0..arg_count {
                    args.push(stack.pop().ok_or(CilError::StackUnderflow)?);
                }
                args.reverse();
                let delegate = stack.pop().ok_or(CilError::StackUnderflow)?;
                let result = new_value(value_types, result_type.unwrap_or(MirType::I32));
                insts.push((
                    result,
                    Inst::InvokeDelegate {
                        delegate,
                        args,
                        returns_value: result_type.is_some(),
                    },
                ));
                if result_type.is_some() {
                    stack.push(result);
                }
                return Ok(());
            }
            if let Some(call) = resolver.pinvoke_call(&inst.operand) {
                let PInvokeCall {
                    import,
                    param_is_string,
                    result_type,
                    result_is_bool,
                    charset,
                } = call;
                let arg_count = param_is_string.len();
                take_arguments(arg_count)?;
                let mut args = Vec::with_capacity(arg_count);
                for _ in 0..arg_count {
                    args.push(stack.pop().ok_or(CilError::StackUnderflow)?);
                }
                args.reverse();
                let mut marshaled_a_string = false;
                for (slot, &is_string) in args.iter_mut().zip(param_is_string.iter()) {
                    if is_string {
                        let charset_arg = new_value(value_types, MirType::I32);
                        insts.push((
                            charset_arg,
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: i64::from(charset),
                            },
                        ));
                        let native = new_value(value_types, MirType::I32);
                        insts.push((
                            native,
                            Inst::PInvoke {
                                import: PINVOKE_STR_TO_NATIVE.into(),
                                args: alloc::vec![*slot, charset_arg],
                            },
                        ));
                        *slot = native;
                        marshaled_a_string = true;
                    }
                }
                let result = new_value(value_types, result_type.unwrap_or(MirType::I32));
                insts.push((result, Inst::PInvoke { import, args }));
                if marshaled_a_string {
                    let freed = new_value(value_types, MirType::I32);
                    insts.push((
                        freed,
                        Inst::PInvoke {
                            import: PINVOKE_FRAME_END.into(),
                            args: Vec::new(),
                        },
                    ));
                }
                if result_is_bool {
                    let zero = new_value(value_types, MirType::I32);
                    insts.push((
                        zero,
                        Inst::ConstInt {
                            ty: MirType::I32,
                            value: 0,
                        },
                    ));
                    let normalized = new_value(value_types, MirType::I32);
                    insts.push((
                        normalized,
                        Inst::Compare {
                            op: CmpOp::Ne,
                            lhs: result,
                            rhs: zero,
                        },
                    ));
                    stack.push(normalized);
                } else if result_type.is_some() {
                    stack.push(result);
                }
                return Ok(());
            }
            // Each call takes the array and one index per dimension. Set also takes
            // the value to store (ECMA-335 1st ed II.13.2, Arrays).
            match resolver.array_2d_op(&inst.operand) {
                Some(Array2DOp::Get {
                    element_size,
                    signed,
                    element_type,
                }) => {
                    take_arguments(3)?;
                    let index1 = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let index0 = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let array = stack.pop().ok_or(CilError::StackUnderflow)?;
                    if matches!(element_type, MirType::ValueType { .. }) {
                        let address = new_value(value_types, MirType::ManagedPtr);
                        insts.push((
                            address,
                            Inst::Array2DElemAddr {
                                array,
                                index0,
                                index1,
                                element_size,
                            },
                        ));
                        let result = new_value(value_types, element_type);
                        insts.push((result, Inst::FieldLoad { base: address, offset: 0 }));
                        stack.push(result);
                        return Ok(());
                    }
                    let result = new_value(value_types, element_type);
                    insts.push((
                        result,
                        Inst::Array2DLoad {
                            array,
                            index0,
                            index1,
                            element_size,
                            signed,
                        },
                    ));
                    stack.push(result);
                    return Ok(());
                }
                Some(Array2DOp::Address { element_size }) => {
                    take_arguments(3)?;
                    let index1 = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let index0 = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let array = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let result = new_value(value_types, MirType::ManagedPtr);
                    insts.push((
                        result,
                        Inst::Array2DElemAddr {
                            array,
                            index0,
                            index1,
                            element_size,
                        },
                    ));
                    stack.push(result);
                    return Ok(());
                }
                Some(Array2DOp::Set { element_size, .. }) => {
                    take_arguments(4)?;
                    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let index1 = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let index0 = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let array = stack.pop().ok_or(CilError::StackUnderflow)?;
                    if matches!(value_types.get(value.index()), Some(MirType::ValueType { .. })) {
                        let address = new_value(value_types, MirType::ManagedPtr);
                        insts.push((
                            address,
                            Inst::Array2DElemAddr {
                                array,
                                index0,
                                index1,
                                element_size,
                            },
                        ));
                        let result = new_value(value_types, MirType::I32);
                        insts.push((
                            result,
                            Inst::FieldStore {
                                base: address,
                                offset: 0,
                                value,
                            },
                        ));
                        return Ok(());
                    }
                    let result = new_value(value_types, MirType::I32);
                    insts.push((
                        result,
                        Inst::Array2DStore {
                            array,
                            index0,
                            index1,
                            value,
                            element_size,
                        },
                    ));
                    return Ok(());
                }
                _ => {}
            }
            match resolver.array_md_op(&inst.operand) {
                Some(ArrayMDOp::Get {
                    element_size,
                    signed,
                    element_type,
                    rank,
                }) => {
                    take_arguments(rank + 1)?;
                    let mut indices = Vec::with_capacity(rank);
                    for _ in 0..rank {
                        indices.push(stack.pop().ok_or(CilError::StackUnderflow)?);
                    }
                    indices.reverse();
                    let array = stack.pop().ok_or(CilError::StackUnderflow)?;
                    if matches!(element_type, MirType::ValueType { .. }) {
                        let address = new_value(value_types, MirType::ManagedPtr);
                        insts.push((
                            address,
                            Inst::ArrayMDElemAddr {
                                array,
                                indices: indices.into_boxed_slice(),
                                element_size,
                            },
                        ));
                        let result = new_value(value_types, element_type);
                        insts.push((result, Inst::FieldLoad { base: address, offset: 0 }));
                        stack.push(result);
                        return Ok(());
                    }
                    let result = new_value(value_types, element_type);
                    insts.push((
                        result,
                        Inst::ArrayMDLoad {
                            array,
                            indices: indices.into_boxed_slice(),
                            element_size,
                            signed,
                        },
                    ));
                    stack.push(result);
                    return Ok(());
                }
                Some(ArrayMDOp::Address { element_size, rank }) => {
                    take_arguments(rank + 1)?;
                    let mut indices = Vec::with_capacity(rank);
                    for _ in 0..rank {
                        indices.push(stack.pop().ok_or(CilError::StackUnderflow)?);
                    }
                    indices.reverse();
                    let array = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let result = new_value(value_types, MirType::ManagedPtr);
                    insts.push((
                        result,
                        Inst::ArrayMDElemAddr {
                            array,
                            indices: indices.into_boxed_slice(),
                            element_size,
                        },
                    ));
                    stack.push(result);
                    return Ok(());
                }
                Some(ArrayMDOp::Set {
                    element_size, rank, ..
                }) => {
                    take_arguments(rank + 2)?;
                    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let mut indices = Vec::with_capacity(rank);
                    for _ in 0..rank {
                        indices.push(stack.pop().ok_or(CilError::StackUnderflow)?);
                    }
                    indices.reverse();
                    let array = stack.pop().ok_or(CilError::StackUnderflow)?;
                    if matches!(value_types.get(value.index()), Some(MirType::ValueType { .. })) {
                        let address = new_value(value_types, MirType::ManagedPtr);
                        insts.push((
                            address,
                            Inst::ArrayMDElemAddr {
                                array,
                                indices: indices.into_boxed_slice(),
                                element_size,
                            },
                        ));
                        let result = new_value(value_types, MirType::I32);
                        insts.push((
                            result,
                            Inst::FieldStore {
                                base: address,
                                offset: 0,
                                value,
                            },
                        ));
                        return Ok(());
                    }
                    let result = new_value(value_types, MirType::I32);
                    insts.push((
                        result,
                        Inst::ArrayMDStore {
                            array,
                            indices: indices.into_boxed_slice(),
                            value,
                            element_size,
                        },
                    ));
                    return Ok(());
                }
                _ => {}
            }
            let direct = constrained_direct.is_some();
            let info = match constrained_direct {
                Some(info) => info,
                None => called(resolver, inst).ok_or_else(|| unresolved_call(resolver, &inst.operand))?,
            };
            if matches!(info.target, CallTarget::Intrinsic(Intrinsic::IntToString)) {
                let receiver = take_recorded_operand(
                    last_local_addr,
                    info.args,
                    info.has_this,
                    stack,
                    locals,
                    local_types,
                    args,
                    value_types,
                    insts,
                )?;
                let value = match receiver {
                    Some(PendingAddr { source, offset, .. }) => {
                        let base =
                            addr_base(source, locals, local_types, args, value_types, insts)?;
                        if matches!(value_types[base.index()], MirType::ValueType { .. }) {
                            let field = new_value(value_types, MirType::I32);
                            insts.push((field, Inst::FieldLoad { base, offset }));
                            field
                        } else {
                            base
                        }
                    }
                    None => {
                        let ptr = stack.pop().ok_or(CilError::StackUnderflow)?;
                        let loaded = new_value(value_types, MirType::I32);
                        insts.push((
                            loaded,
                            Inst::Load {
                                address: ptr,
                                width: 4,
                                signed: true,
                            },
                        ));
                        loaded
                    }
                };
                let result = new_value(value_types, MirType::ObjectRef);
                insts.push((result, Inst::IntToString { value }));
                stack.push(result);
                return Ok(());
            }
            let pending = take_recorded_operand(
                last_local_addr,
                info.args,
                info.has_this,
                stack,
                locals,
                local_types,
                args,
                value_types,
                insts,
            )?;
            let off_stack = pending.is_some() || constrained.is_some();
            let explicit = info.args.saturating_sub(off_stack as usize);
            let mut call_args = Vec::with_capacity(info.args);
            for _ in 0..explicit {
                call_args.push(stack.pop().ok_or(CilError::StackUnderflow)?);
            }
            call_args.reverse();
            let this = match (&constrained, direct) {
                (Some(token), false) if resolver.box_is_noop(token) => match pending {
                    Some(PendingAddr { source, offset: 0, .. }) => Some(addr_base(
                        source,
                        locals,
                        local_types,
                        args,
                        value_types,
                        insts,
                    )?),
                    _ => stack.pop(),
                },
                (Some(token), false)
                    if resolver.constrained_implementation_unbound(token, &inst.operand) =>
                {
                    return Err(CilError::UnresolvedCall);
                }
                (Some(token), false) => Some(box_constrained_receiver(
                    token,
                    resolver,
                    pending,
                    stack,
                    locals,
                    local_types,
                    args,
                    value_types,
                    insts,
                )?),
                _ => match pending {
                    Some(PendingAddr { source, offset, .. }) => {
                        let base =
                            addr_base(source, locals, local_types, args, value_types, insts)?;
                        let ptr = new_value(value_types, MirType::ManagedPtr);
                        insts.push((ptr, Inst::FieldAddr { base, offset }));
                        Some(ptr)
                    }
                    None if constrained.is_some() => {
                        Some(stack.pop().ok_or(CilError::StackUnderflow)?)
                    }
                    None => None,
                },
            };
            if let Some(this) = this {
                call_args.insert(0, this);
            }
            if inst.opcode == Opcode::Call && info.has_this
                && call_args.first().is_some_and(|arg| value_types[arg.index()] != MirType::ObjectRef)
                && resolver.calls_value_type_equals(&inst.operand)
            {
                return Err(CilError::BadOperand);
            }
            match info.target {
                CallTarget::Internal(callee) => {
                    let result = new_value(value_types, info.result_type.unwrap_or(MirType::I32));
                    let is_callvirt = inst.opcode == Opcode::Callvirt && !direct;
                    let interface_tag = is_callvirt
                        .then(|| resolver.interface_call_tag(&inst.operand))
                        .flatten();
                    let slot = is_callvirt
                        .then(|| resolver.virtual_slot(&inst.operand))
                        .flatten();
                    let call_inst = match (interface_tag, slot) {
                        (Some(tag), _) => Inst::CallInterface {
                            tag,
                            args: call_args,
                            returns_value: info.has_result,
                        },
                        (_, Some(slot)) => Inst::CallVirtual {
                            slot: slot as u32,
                            declaring_type: resolver.virtual_declaring_type(&inst.operand),
                            args: call_args,
                            returns_value: info.has_result,
                        },
                        (None, None) => Inst::Call {
                            callee,
                            args: call_args,
                        },
                    };
                    insts.push((result, call_inst));
                    if info.has_result {
                        stack.push(result);
                    }
                }
                CallTarget::External(symbol) => {
                    let result = new_value(value_types, info.result_type.unwrap_or(MirType::I32));
                    let is_callvirt = inst.opcode == Opcode::Callvirt && !direct;
                    let interface_tag = is_callvirt
                        .then(|| resolver.interface_call_tag(&inst.operand))
                        .flatten();
                    let slot = is_callvirt
                        .then(|| resolver.virtual_slot(&inst.operand))
                        .flatten();
                    let call_inst = match (interface_tag, slot) {
                        (Some(tag), _) => Inst::CallInterface {
                            tag,
                            args: call_args,
                            returns_value: info.has_result,
                        },
                        (_, Some(slot)) => Inst::CallVirtual {
                            slot: slot as u32,
                            declaring_type: resolver.virtual_declaring_type(&inst.operand),
                            args: call_args,
                            returns_value: info.has_result,
                        },
                        (None, None) => Inst::PInvoke {
                            import: symbol,
                            args: call_args,
                        },
                    };
                    insts.push((result, call_inst));
                    if info.has_result {
                        stack.push(result);
                    }
                }
                CallTarget::Intrinsic(Intrinsic::DebugWriteLine) => {
                    let string_value = *call_args.first().ok_or(CilError::StackUnderflow)?;
                    let units = strings
                        .iter()
                        .rev()
                        .find(|(v, _)| *v == string_value)
                        .map(|(_, b)| b.clone())
                        .ok_or(CilError::UnresolvedCall)?;
                    let mut text = alloc::string::String::from_utf16_lossy(&units).into_bytes();
                    text.push(b'\n');
                    text.push(0);
                    let result = new_value(value_types, MirType::I32);
                    insts.push((
                        result,
                        Inst::SemihostWrite {
                            text: text.into_boxed_slice(),
                        },
                    ));
                }
                CallTarget::Intrinsic(Intrinsic::ConsoleWriteLineInt) => {
                    let value = *call_args.first().ok_or(CilError::StackUnderflow)?;
                    let result = new_value(value_types, MirType::I32);
                    insts.push((result, Inst::WriteInt { value }));
                }
                CallTarget::Intrinsic(Intrinsic::StringEquals) => {
                    let lhs = *call_args.first().ok_or(CilError::StackUnderflow)?;
                    let rhs = *call_args.get(1).ok_or(CilError::StackUnderflow)?;
                    let result = new_value(value_types, MirType::I32);
                    insts.push((result, Inst::StringEquals { lhs, rhs }));
                    stack.push(result);
                }
                CallTarget::Intrinsic(Intrinsic::StringConcat) => {
                    let mut acc = *call_args.first().ok_or(CilError::StackUnderflow)?;
                    for &next in &call_args[1..] {
                        let result = new_value(value_types, MirType::ObjectRef);
                        insts.push((
                            result,
                            Inst::StringConcat {
                                lhs: acc,
                                rhs: next,
                            },
                        ));
                        acc = result;
                    }
                    stack.push(acc);
                }
                CallTarget::Intrinsic(Intrinsic::IntToString) => {
                    unreachable!(
                        "Int32.ToString() is intercepted before the call-argument handling"
                    );
                }
                CallTarget::Intrinsic(Intrinsic::ObjectCtor) => {
                }
                CallTarget::Intrinsic(Intrinsic::ArrayGetLength) => {
                    let array = *call_args.first().ok_or(CilError::StackUnderflow)?;
                    let dim = *call_args.get(1).ok_or(CilError::StackUnderflow)?;
                    let dim_const = insts
                        .iter()
                        .rev()
                        .find(|(v, _)| *v == dim)
                        .and_then(|(_, i)| match i {
                            Inst::ConstInt { value, .. } => u32::try_from(*value).ok().filter(|&dim| dim < 32),
                            _ => None,
                        });
                    let method = match dim_const {
                        Some(_) if after_a_constant => None,
                        _ => resolver.array_length_method(&inst.operand),
                    };
                    let read = match (method, dim_const) {
                        (Some(import), _) => Inst::PInvoke {
                            import,
                            args: call_args,
                        },
                        (None, Some(dim)) => Inst::FieldLoad {
                            base: array,
                            offset: dim * 4,
                        },
                        (None, None) => return Err(CilError::Unsupported(inst.opcode)),
                    };
                    let result = new_value(value_types, MirType::I32);
                    insts.push((result, read));
                    stack.push(result);
                }
                CallTarget::Intrinsic(Intrinsic::InitializeArray) => {
                    let array = *call_args.first().ok_or(CilError::StackUnderflow)?;
                    let field = *call_args.get(1).ok_or(CilError::StackUnderflow)?;
                    let given = insts.iter().rev().find_map(|(value, i)| match i {
                        Inst::DataAddr { bytes } if *value == field => u32::try_from(bytes.len()).ok(),
                        _ => None,
                    });
                    let (start, length) = match (filled, given) {
                        (Some((start, length)), Some(given)) if length <= given => (start, length),
                        _ => return Err(CilError::Unsupported(inst.opcode)),
                    };
                    if length > 0 {
                        let first = new_value(value_types, MirType::ManagedPtr);
                        insts.push((first, Inst::FieldAddr { base: array, offset: start }));
                        let size = new_value(value_types, MirType::I32);
                        insts.push((size, Inst::ConstInt { ty: MirType::I32, value: i64::from(length) }));
                        let copied = new_value(value_types, MirType::I32);
                        insts.push((copied, Inst::CopyBlock { dst: first, src: field, size }));
                    }
                }
            }
        }
        Opcode::LdlocaS | Opcode::Ldloca => {
            let Operand::Variable(n) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            let n = *n as usize;
            if is_scalar_local_cell(mem_elem, n) {
                let cell = addr_base(
                    AddrOf::Local(n),
                    locals,
                    local_types,
                    args,
                    value_types,
                    insts,
                )?;
                let ptr = new_value(value_types, MirType::ManagedPtr);
                insts.push((
                    ptr,
                    Inst::FieldAddr {
                        base: cell,
                        offset: 0,
                    },
                ));
                stack.push(ptr);
            } else {
                record_pending_addr(
                    AddrOf::Local(n),
                    last_local_addr,
                    stack,
                    locals,
                    local_types,
                    args,
                    value_types,
                    insts,
                )?;
            }
        }
        Opcode::LdargaS | Opcode::Ldarga => {
            let Operand::Variable(n) = &inst.operand else {
                return Err(CilError::BadOperand);
            };
            let n = *n as usize;
            if let Some(cell) = arg_cells.get(n).copied().flatten() {
                let ptr = new_value(value_types, MirType::ManagedPtr);
                insts.push((
                    ptr,
                    Inst::FieldAddr {
                        base: cell,
                        offset: 0,
                    },
                ));
                stack.push(ptr);
            } else {
                record_pending_addr(
                    AddrOf::Arg(n),
                    last_local_addr,
                    stack,
                    locals,
                    local_types,
                    args,
                    value_types,
                    insts,
                )?;
            }
        }
        Opcode::Ldflda => {
            let field = resolver
                .field_offset(&inst.operand)
                .ok_or_else(|| unlaid(resolver, &inst.operand))?;
            match direct_address {
                Some(pending) => {
                    *last_local_addr = Some(PendingAddr {
                        offset: pending.offset + field,
                        ..pending
                    });
                }
                None => {
                    let base = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let addr = new_value(value_types, MirType::ManagedPtr);
                    insts.push((addr, Inst::FieldAddr { base, offset: field }));
                    stack.push(addr);
                }
            }
        }
        Opcode::Initobj => {
            let without_a_cell = match direct_address {
                Some(PendingAddr { source: AddrOf::Local(slot), offset: 0, .. })
                    if mem_elem.get(slot).copied().flatten().is_none() =>
                {
                    Some(slot)
                }
                // Clear the addressed bytes in place (ECMA-335 6th ed III.4.5). A field at offset
                // zero can be smaller than the enclosing local. An argument is cleared in the storage it has.
                Some(held) => {
                    materialize_pending(
                        held,
                        stack,
                        locals,
                        local_types,
                        args,
                        value_types,
                        insts,
                    )?;
                    None
                }
                None => None,
            };
            match without_a_cell {
                Some(n) => {
                    let (handle, size, refs, align) = match resolver.type_operand_mir(&inst.operand) {
                        Some(MirType::ValueType { handle, size, refs, align }) => (handle, size, refs, align),
                        _ => {
                            let (size, refs, align) = resolver
                                .value_type_cell(&inst.operand)
                                .ok_or(CilError::BadOperand)?;
                            let handle = match &inst.operand {
                                Operand::Token(token) => lamella_ir::TypeHandle(token.0),
                                _ => lamella_ir::TypeHandle(0),
                            };
                            (handle, size, refs, align)
                        }
                    };
                    let zeroed = new_value(value_types, MirType::ValueType { handle, size, refs, align });
                    insts.push((zeroed, Inst::InitStruct));
                    *locals.get_mut(n).ok_or(CilError::BadOperand)? = Some(zeroed);
                }
                None => {
                    let addr = stack.pop().ok_or(CilError::StackUnderflow)?;
                    let size = resolver
                        .value_type_cell(&inst.operand)
                        .map(|(size, ..)| size)
                        .or_else(|| {
                            resolver
                                .type_operand_mir(&inst.operand)
                                .map(MirType::stack_slot_bytes)
                        })
                        .ok_or(CilError::BadOperand)?;
                    let zero = new_value(value_types, MirType::I32);
                    insts.push((
                        zero,
                        Inst::ConstInt {
                            ty: MirType::I32,
                            value: 0,
                        },
                    ));
                    let sz = new_value(value_types, MirType::I32);
                    insts.push((
                        sz,
                        Inst::ConstInt {
                            ty: MirType::I32,
                            value: i64::from(size),
                        },
                    ));
                    let result = new_value(value_types, MirType::I32);
                    insts.push((
                        result,
                        Inst::FillBlock {
                            dst: addr,
                            value: zero,
                            size: sz,
                        },
                    ));
                }
            }
        }
        Opcode::Ldfld => {
            let (base, base_offset) = match direct_address {
                Some(PendingAddr { source, offset, .. }) => (
                    addr_base(source, locals, local_types, args, value_types, insts)?,
                    offset,
                ),
                None => (stack.pop().ok_or(CilError::StackUnderflow)?, 0),
            };
            let offset = base_offset
                + resolver
                    .field_offset(&inst.operand)
                    .ok_or_else(|| unlaid(resolver, &inst.operand))?;
            let field_ty = loaded_field_type(resolver, &inst.operand)?;
            let result = new_value(value_types, field_ty);
            match resolver.field_narrow(&inst.operand).and_then(narrow_access) {
                Some((size, signed)) => insts.push((
                    result,
                    Inst::FieldLoadNarrow {
                        base,
                        offset,
                        size,
                        signed,
                    },
                )),
                None => insts.push((result, Inst::FieldLoad { base, offset })),
            }
            stack.push(result);
        }
        Opcode::Stfld => {
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let (base, base_offset) = match direct_address {
                Some(PendingAddr { source, offset, .. }) => (
                    addr_base(source, locals, local_types, args, value_types, insts)?,
                    offset,
                ),
                None => (stack.pop().ok_or(CilError::StackUnderflow)?, 0),
            };
            let offset = base_offset
                + resolver
                    .field_offset(&inst.operand)
                    .ok_or_else(|| unlaid(resolver, &inst.operand))?;
            let placeholder = new_value(value_types, MirType::I32);
            match resolver.field_narrow(&inst.operand).and_then(narrow_access) {
                Some((size, _)) => insts.push((
                    placeholder,
                    Inst::FieldStoreNarrow {
                        base,
                        offset,
                        value,
                        size,
                    },
                )),
                None => insts.push((
                    placeholder,
                    Inst::FieldStore {
                        base,
                        offset,
                        value,
                    },
                )),
            }
            // The managed setter rejects stopped threads before this store.
            // A live worker's flag also determines when the process may exit
            // (ECMA-335 6th ed IV.5.3, System.Threading.Thread.IsBackground).
            if resolver.is_thread_background(&inst.operand) {
                let unused = new_value(value_types, MirType::I32);
                insts.push((unused, Inst::PInvoke {
                    import: "lamella_thread_set_background".into(),
                    args: alloc::vec![base, value],
                }));
            }
        }
        Opcode::Newarr => {
            let element = resolver
                .array_element(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let length = stack.pop().ok_or(CilError::StackUnderflow)?;
            let length = sizable_length(length, element.element_size, value_types, insts);
            emit_array_components(element.component.as_deref(), value_types, insts);
            let array = new_value(value_types, MirType::ObjectRef);
            insts.push((
                array,
                Inst::AllocArray {
                    handle: element.handle,
                    element: element.element,
                    length,
                    element_cast_class: element.element_cast_class,
                    element_size: element.element_size,
                    element_kind: element.element_kind,
                },
            ));
            stack.push(array);
        }
        Opcode::LdelemI8 => {
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::I64);
            insts.push((
                result,
                Inst::ArrayLoad {
                    array,
                    index,
                    element_size: 8,
                    signed: true,
                },
            ));
            stack.push(result);
        }
        Opcode::StelemI8 => {
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let placeholder = new_value(value_types, MirType::I32);
            insts.push((
                placeholder,
                Inst::ArrayStore {
                    array,
                    index,
                    value,
                    element_size: 8,
                },
            ));
        }
        Opcode::LdelemI1
        | Opcode::LdelemU1
        | Opcode::LdelemI2
        | Opcode::LdelemU2
        | Opcode::LdelemI4
        | Opcode::LdelemU4 => {
            let (element_size, signed) = match inst.opcode {
                Opcode::LdelemI1 => (1, true),
                Opcode::LdelemU1 => (1, false),
                Opcode::LdelemI2 => (2, true),
                Opcode::LdelemU2 => (2, false),
                _ => (4, false),
            };
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::I32);
            insts.push((
                result,
                Inst::ArrayLoad {
                    array,
                    index,
                    element_size,
                    signed,
                },
            ));
            stack.push(result);
        }
        Opcode::StelemI1 | Opcode::StelemI2 | Opcode::StelemI4 => {
            let element_size = match inst.opcode {
                Opcode::StelemI1 => 1,
                Opcode::StelemI2 => 2,
                _ => 4,
            };
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let placeholder = new_value(value_types, MirType::I32);
            insts.push((
                placeholder,
                Inst::ArrayStore {
                    array,
                    index,
                    value,
                    element_size,
                },
            ));
        }
        Opcode::LdelemRef => {
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::ObjectRef);
            insts.push((
                result,
                Inst::ArrayLoad {
                    array,
                    index,
                    element_size: 4,
                    signed: false,
                },
            ));
            stack.push(result);
        }
        Opcode::StelemRef => {
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let placeholder = new_value(value_types, MirType::I32);
            insts.push((
                placeholder,
                Inst::ArrayStore {
                    array,
                    index,
                    value,
                    element_size: 4,
                },
            ));
        }
        Opcode::LdelemR8 => {
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::F64);
            insts.push((
                result,
                Inst::ArrayLoad {
                    array,
                    index,
                    element_size: 8,
                    signed: false,
                },
            ));
            stack.push(result);
        }
        Opcode::LdelemR4 => {
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::F32);
            insts.push((
                result,
                Inst::ArrayLoad {
                    array,
                    index,
                    element_size: 4,
                    signed: false,
                },
            ));
            stack.push(result);
        }
        Opcode::LdelemI => {
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::NativeInt);
            insts.push((
                result,
                Inst::ArrayLoad {
                    array,
                    index,
                    element_size: 4,
                    signed: false,
                },
            ));
            stack.push(result);
        }
        Opcode::StelemR8 => {
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let placeholder = new_value(value_types, MirType::I32);
            insts.push((
                placeholder,
                Inst::ArrayStore {
                    array,
                    index,
                    value,
                    element_size: 8,
                },
            ));
        }
        Opcode::StelemR4 => {
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let placeholder = new_value(value_types, MirType::I32);
            insts.push((
                placeholder,
                Inst::ArrayStore {
                    array,
                    index,
                    value,
                    element_size: 4,
                },
            ));
        }
        Opcode::StelemI => {
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let placeholder = new_value(value_types, MirType::I32);
            insts.push((
                placeholder,
                Inst::ArrayStore {
                    array,
                    index,
                    value,
                    element_size: 4,
                },
            ));
        }
        Opcode::Ldelema => {
            let element = resolver
                .array_element(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::ManagedPtr);
            insts.push((
                result,
                Inst::ArrayElemAddr {
                    array,
                    index,
                    element_size: element.element_size,
                },
            ));
            stack.push(result);
        }
        Opcode::Ldobj => {
            let ty = resolver
                .type_operand_mir(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let address = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = match sub_word_access(resolver, &inst.operand) {
                Some((width, signed)) => {
                    let result = new_value(value_types, MirType::I32);
                    insts.push((
                        result,
                        Inst::Load {
                            address,
                            width,
                            signed,
                        },
                    ));
                    result
                }
                None => {
                    let result = new_value(value_types, ty);
                    insts.push((
                        result,
                        Inst::FieldLoad {
                            base: address,
                            offset: 0,
                        },
                    ));
                    result
                }
            };
            stack.push(result);
        }
        Opcode::Stobj => {
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let address = stack.pop().ok_or(CilError::StackUnderflow)?;
            let placeholder = new_value(value_types, MirType::I32);
            let store = match sub_word_access(resolver, &inst.operand) {
                Some((width, _)) => Inst::Store {
                    address,
                    value,
                    width,
                },
                None => Inst::FieldStore {
                    base: address,
                    offset: 0,
                    value,
                },
            };
            insts.push((placeholder, store));
        }
        Opcode::Cpobj => {
            let ty = resolver
                .type_operand_mir(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let src = stack.pop().ok_or(CilError::StackUnderflow)?;
            let dst = stack.pop().ok_or(CilError::StackUnderflow)?;
            if let Some((width, signed)) = sub_word_access(resolver, &inst.operand) {
                let temp = new_value(value_types, MirType::I32);
                insts.push((
                    temp,
                    Inst::Load {
                        address: src,
                        width,
                        signed,
                    },
                ));
                let placeholder = new_value(value_types, MirType::I32);
                insts.push((
                    placeholder,
                    Inst::Store {
                        address: dst,
                        value: temp,
                        width,
                    },
                ));
                return Ok(());
            }
            let temp = new_value(value_types, ty);
            insts.push((temp, Inst::FieldLoad { base: src, offset: 0 }));
            let placeholder = new_value(value_types, MirType::I32);
            insts.push((
                placeholder,
                Inst::FieldStore {
                    base: dst,
                    offset: 0,
                    value: temp,
                },
            ));
        }
        Opcode::Ldelem => {
            let ty = resolver
                .type_operand_mir(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let element = resolver
                .array_element(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            if matches!(ty, MirType::ValueType { .. }) {
                let addr = new_value(value_types, MirType::ManagedPtr);
                insts.push((
                    addr,
                    Inst::ArrayElemAddr {
                        array,
                        index,
                        element_size: element.element_size,
                    },
                ));
                let result = new_value(value_types, ty);
                insts.push((result, Inst::FieldLoad { base: addr, offset: 0 }));
                stack.push(result);
            } else {
                let signed = matches!(sub_word_access(resolver, &inst.operand), Some((_, true)));
                let result = new_value(value_types, ty);
                insts.push((
                    result,
                    Inst::ArrayLoad {
                        array,
                        index,
                        element_size: element.element_size,
                        signed,
                    },
                ));
                stack.push(result);
            }
        }
        Opcode::Stelem => {
            let element = resolver
                .array_element(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let index = stack.pop().ok_or(CilError::StackUnderflow)?;
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            if matches!(
                value_types.get(value.index()),
                Some(MirType::ValueType { .. })
            ) {
                let addr = new_value(value_types, MirType::ManagedPtr);
                insts.push((
                    addr,
                    Inst::ArrayElemAddr {
                        array,
                        index,
                        element_size: element.element_size,
                    },
                ));
                let placeholder = new_value(value_types, MirType::I32);
                insts.push((
                    placeholder,
                    Inst::FieldStore {
                        base: addr,
                        offset: 0,
                        value,
                    },
                ));
            } else {
                let placeholder = new_value(value_types, MirType::I32);
                insts.push((
                    placeholder,
                    Inst::ArrayStore {
                        array,
                        index,
                        value,
                        element_size: element.element_size,
                    },
                ));
            }
        }
        Opcode::Ldlen => {
            let array = stack.pop().ok_or(CilError::StackUnderflow)?;
            let result = new_value(value_types, MirType::I32);
            insts.push((
                result,
                Inst::FieldLoad {
                    base: array,
                    offset: 0,
                },
            ));
            stack.push(result);
        }
        Opcode::Ldsfld => {
            let (owner, offset) = resolver
                .static_field_offset(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let field_ty = loaded_field_type(resolver, &inst.operand)?;
            let word = new_value(value_types, field_ty);
            insts.push((word, Inst::StaticLoad { owner, offset }));
            let value = match resolver.field_narrow(&inst.operand) {
                Some(kind) => {
                    let extended = new_value(value_types, MirType::I32);
                    insts.push((extended, Inst::Convert { value: word, kind }));
                    extended
                }
                None => word,
            };
            stack.push(value);
        }
        Opcode::Ldsflda => {
            let data = resolver
                .field_data(&inst.operand)
                .filter(|_| resolver.field_is_init_only(&inst.operand));
            let address = match data {
                Some(bytes) => Inst::DataAddr { bytes },
                None => {
                    let (owner, offset) = resolver
                        .static_field_offset(&inst.operand)
                        .ok_or(CilError::BadOperand)?;
                    Inst::StaticAddr { owner, offset }
                }
            };
            let result = new_value(value_types, MirType::ManagedPtr);
            insts.push((result, address));
            stack.push(result);
        }
        Opcode::Stsfld => {
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let (owner, offset) = resolver
                .static_field_offset(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let placeholder = new_value(value_types, MirType::I32);
            insts.push((placeholder, Inst::StaticStore { owner, offset, value }));
        }
        Opcode::Newobj => {
            let recorded = last_local_addr.is_some();
            let mut take_arguments = |count| {
                take_recorded_operand(
                    last_local_addr, count, false, stack, locals, local_types, args, value_types, insts,
                ).map(|_| ())
            };
            // Only an adjacent throw can consume a tag in place of an object.
            // A native throw that can reach a reader needs the ordinary allocation
            // and constructor (ECMA-335 1st ed III.4.20, newobj - create a new object).
            if can_throw_tag
                && let Some(tag) = resolver.exception_tag(&inst.operand)
                && (Some(tag) != resolver.builtin_exception_tag("System", "OutOfMemoryException")
                    || resolver.resolve(&inst.operand).is_none_or(|ctor| ctor.args != 1))
            {
                if recorded {
                    let explicit = resolver.resolve(&inst.operand)
                        .and_then(|ctor| ctor.args.checked_sub(1))
                        .ok_or(CilError::UnresolvedCall)?;
                    take_arguments(explicit)?;
                }
                let payload = if resolver.carries_exception_objects() {
                    None
                } else {
                    resolver.exception_message_argument(&inst.operand)
                        .and_then(|depth| stack.get(stack.len().wrapping_sub(depth as usize)).copied())
                };
                *pending_throw = Some(ThrowOperand::Tagged(ExceptionTag::Literal(tag), payload));
                return Ok(());
            }
            if let Some(form) = resolver.newobj_string_ctor(&inst.operand) {
                let (chars, start, length) = match form {
                    // The synthesized constructor checks the count and returns the string.
                    // It consumes just the two explicit arguments, without a receiver.
                    StringCtorForm::Repeat => {
                        take_arguments(2)?;
                        let count = stack.pop().ok_or(CilError::StackUnderflow)?;
                        let unit = stack.pop().ok_or(CilError::StackUnderflow)?;
                        let args = vec![unit, count];
                        let info = resolver.resolve(&inst.operand)
                            .ok_or_else(|| unresolved_call(resolver, &inst.operand))?;
                        let call = match info.target {
                            CallTarget::Internal(callee) => Inst::Call { callee, args },
                            CallTarget::External(import) => Inst::PInvoke { import, args },
                            CallTarget::Intrinsic(_) => return Err(CilError::UnresolvedCall),
                        };
                        let result = new_value(value_types, MirType::ObjectRef);
                        insts.push((result, call));
                        stack.push(result);
                        return Ok(());
                    }
                    // An array has the same length word and code units as a string,
                    // so Substring can copy either the requested window or all units.
                    StringCtorForm::Window => {
                        take_arguments(3)?;
                        let length = stack.pop().ok_or(CilError::StackUnderflow)?;
                        let start = stack.pop().ok_or(CilError::StackUnderflow)?;
                        let chars = stack.pop().ok_or(CilError::StackUnderflow)?;
                        (chars, Some(start), Some(length))
                    }
                    StringCtorForm::WholeArray => {
                        take_arguments(1)?;
                        (stack.pop().ok_or(CilError::StackUnderflow)?, None, None)
                    }
                };
                let data = new_value(value_types, MirType::I32);
                insts.push((
                    data,
                    Inst::Convert {
                        value: chars,
                        kind: ConvKind::RefToInt,
                    },
                ));
                let start = match start {
                    Some(start) => start,
                    None => {
                        let zero = new_value(value_types, MirType::I32);
                        insts.push((
                            zero,
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: 0,
                            },
                        ));
                        zero
                    }
                };
                let length = match length {
                    Some(length) => length,
                    None => {
                        let len = new_value(value_types, MirType::I32);
                        insts.push((
                            len,
                            Inst::Load {
                                address: data,
                                width: 4,
                                signed: false,
                            },
                        ));
                        len
                    }
                };
                let result = new_value(value_types, MirType::ObjectRef);
                insts.push((
                    result,
                    Inst::PInvoke {
                        import: "lamella_string_substring".into(),
                        args: vec![data, start, length],
                    },
                ));
                stack.push(result);
                return Ok(());
            }
            if let Some(layout) = resolver.delegate_allocation(&inst.operand)? {
                take_arguments(2)?;
                let method_ptr = stack.pop().ok_or(CilError::StackUnderflow)?;
                let target = stack.pop().ok_or(CilError::StackUnderflow)?;
                let obj = new_value(value_types, MirType::ObjectRef);
                insts.push((
                    obj,
                    Inst::Alloc {
                        handle: layout.handle,
                        payload_size: layout.size,
                        ref_offsets: layout.reference_offsets.into_boxed_slice(),
                    },
                ));
                let store =
                    |insts: &mut Vec<(ValueId, Inst)>, vts: &mut Vec<MirType>, offset, value| {
                        let placeholder = new_value(vts, MirType::I32);
                        insts.push((
                            placeholder,
                            Inst::FieldStore {
                                base: obj,
                                offset,
                                value,
                            },
                        ));
                    };
                store(insts, value_types, DELEGATE_TARGET_OFFSET, target);
                store(insts, value_types, DELEGATE_METHODPTR_OFFSET, method_ptr);
                let null_list = new_value(value_types, MirType::ObjectRef);
                insts.push((
                    null_list,
                    Inst::ConstInt {
                        ty: MirType::ObjectRef,
                        value: 0,
                    },
                ));
                store(insts, value_types, DELEGATE_INVOCATION_LIST_OFFSET, null_list);
                stack.push(obj);
                return Ok(());
            }
            if let Some(Array2DOp::New {
                handle,
                element_size,
                element_kind,
                element,
                component,
                element_cast_class,
            }) = resolver.array_2d_op(&inst.operand)
            {
                take_arguments(2)?;
                let dim1 = stack.pop().ok_or(CilError::StackUnderflow)?;
                let dim0 = stack.pop().ok_or(CilError::StackUnderflow)?;
                emit_array_components(component.as_deref(), value_types, insts);
                let array = new_value(value_types, MirType::ObjectRef);
                insts.push((
                    array,
                    Inst::AllocArray2D {
                        handle,
                        dim0,
                        dim1,
                        element_size,
                        element_kind,
                        element,
                        element_cast_class,
                    },
                ));
                stack.push(array);
                return Ok(());
            }
            if let Some(ArrayMDOp::New {
                handle,
                element_size,
                element_kind,
                element,
                component,
                element_cast_class,
                rank,
            }) = resolver.array_md_op(&inst.operand)
            {
                take_arguments(rank)?;
                let mut dims = Vec::with_capacity(rank);
                for _ in 0..rank {
                    dims.push(stack.pop().ok_or(CilError::StackUnderflow)?);
                }
                dims.reverse();
                emit_array_components(component.as_deref(), value_types, insts);
                let array = new_value(value_types, MirType::ObjectRef);
                insts.push((
                    array,
                    Inst::AllocArrayMD {
                        handle,
                        dims: dims.into_boxed_slice(),
                        element_size,
                        element_kind,
                        element,
                        element_cast_class,
                    },
                ));
                stack.push(array);
                return Ok(());
            }
            let info = resolver
                .resolve(&inst.operand)
                .ok_or_else(|| unresolved_call(resolver, &inst.operand))?;
            let (this, result_value) = match resolver.newobj_value_type(&inst.operand) {
                Some(ty) => {
                    let temp = new_value(value_types, ty);
                    insts.push((temp, Inst::InitStruct));
                    let this = new_value(value_types, MirType::ManagedPtr);
                    insts.push((
                        this,
                        Inst::FieldAddr {
                            base: temp,
                            offset: 0,
                        },
                    ));
                    (this, temp)
                }
                None => {
                    let layout = resolver
                        .newobj_reference_layout(&inst.operand)
                        .ok_or_else(|| unlaid(resolver, &inst.operand))?;
                    let obj = new_value(value_types, MirType::ObjectRef);
                    insts.push((
                        obj,
                        Inst::Alloc {
                            handle: layout.handle,
                            payload_size: layout.size,
                            ref_offsets: layout.reference_offsets.into_boxed_slice(),
                        },
                    ));
                    (obj, obj)
                }
            };
            let explicit = info.args.saturating_sub(1);
            take_recorded_operand(
                last_local_addr,
                explicit,
                false,
                stack,
                locals,
                local_types,
                args,
                value_types,
                insts,
            )?;
            let mut call_args = Vec::with_capacity(info.args);
            for _ in 0..explicit {
                call_args.push(stack.pop().ok_or(CilError::StackUnderflow)?);
            }
            call_args.reverse();
            call_args.insert(0, this);
            match info.target {
                CallTarget::Internal(callee) => {
                    let result = new_value(value_types, MirType::I32);
                    insts.push((
                        result,
                        Inst::Call {
                            callee,
                            args: call_args,
                        },
                    ));
                }
                CallTarget::External(symbol) => {
                    let result = new_value(value_types, MirType::I32);
                    insts.push((
                        result,
                        Inst::PInvoke {
                            import: symbol,
                            args: call_args,
                        },
                    ));
                }
                CallTarget::Intrinsic(Intrinsic::ObjectCtor) => {}
                CallTarget::Intrinsic(_) => {
                    return Err(CilError::UnresolvedCall);
                }
            }
            let result_value = match resolver.newobj_scalar(&inst.operand) {
                Some(ty) => {
                    let scalar = new_value(value_types, ty);
                    insts.push((
                        scalar,
                        Inst::FieldLoad {
                            base: result_value,
                            offset: 0,
                        },
                    ));
                    scalar
                }
                None => result_value,
            };
            stack.push(result_value);
        }
        Opcode::Box => {
            if resolver.box_is_noop(&inst.operand) {
                return Ok(());
            }
            let layout = resolver
                .boxed_layout(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let value = stack.pop().ok_or(CilError::StackUnderflow)?;
            let obj = new_value(value_types, MirType::ObjectRef);
            insts.push((
                obj,
                Inst::Alloc {
                    handle: layout.handle,
                    payload_size: layout.size,
                    ref_offsets: layout.reference_offsets.into_boxed_slice(),
                },
            ));
            let placeholder = new_value(value_types, MirType::I32);
            insts.push((
                placeholder,
                Inst::FieldStore {
                    base: obj,
                    offset: 0,
                    value,
                },
            ));
            stack.push(obj);
        }
        Opcode::UnboxAny => {
            if resolver.unbox_is_castclass(&inst.operand) {
                let object = stack.pop().ok_or(CilError::StackUnderflow)?;
                stack.push(object);
                return Ok(());
            }
            let result_ty = resolver
                .boxed_value_type(&inst.operand)
                .ok_or(CilError::BadOperand)?;
            let obj = stack.pop().ok_or(CilError::StackUnderflow)?;
            stack.push(load_value_type(resolver, &inst.operand, result_ty, obj, 0, value_types, insts));
        }
        Opcode::Unbox => {
            let object = stack.pop().ok_or(CilError::StackUnderflow)?;
            stack.push(object);
        }
        Opcode::Castclass | Opcode::Isinst if resolver.variant_marker_cast(&inst.operand) => {
            return Err(CilError::Unsupported(inst.opcode));
        }
        Opcode::Castclass => {
            resolver.nullable_layout(&inst.operand)?;
            let object = stack.pop().ok_or(CilError::StackUnderflow)?;
            stack.push(object);
        }
        Opcode::Isinst => {
            let object = stack.pop().ok_or(CilError::StackUnderflow)?;
            // Resolve !n and !!n as castclass does. Testing for object
            // returns the original reference, including null.
            let closed = resolver.closed_cast_target(&inst.operand);
            let named;
            let operand = match closed {
                Some(ClosedCastTarget::Anything) => {
                    stack.push(object);
                    return Ok(());
                }
                Some(ClosedCastTarget::Token(token)) => {
                    named = Operand::Token(token);
                    &named
                }
                _ => &inst.operand,
            };
            let object_desc = new_value(value_types, MirType::I32);
            insts.push((object_desc, Inst::LoadTypeDesc { object }));
            let chain_target = match closed {
                Some(ClosedCastTarget::Chain(target)) => Some(target),
                None | Some(ClosedCastTarget::Token(_)) => resolver
                    .cast_target_chain(operand)
                    .filter(|target| {
                        crate::resolver::reference_handle_parts(*target).is_some()
                            || resolver.cast_target_may_be_extended_elsewhere(operand)
                    })
                    .or_else(|| resolver.constructed_cast_chain(operand)),
                _ => None,
            };
            let matched = if let Some(nullable) = resolver.nullable_layout(operand)? {
                // A nullable type test asks whether the object is a boxed T (ECMA-335 6th ed III.4.6).
                let descriptor = new_value(value_types, MirType::I32);
                insts.push((descriptor, Inst::TypeDescAddr { handle: nullable.boxed.handle }));
                cmp_value(CmpOp::Eq, object_desc, descriptor, value_types, insts)
            } else if let Some(test) = resolver.array_cast_test(operand) {
                array_cast_match(&test, object_desc, value_types, insts)
            } else if let Some(ClosedCastTarget::Interface(tag)) = closed {
                interface_match(tag, None, object_desc, value_types, insts)
            } else if let Some(tag) = resolver.cast_interface_tag(operand) {
                let vector = resolver.vector_interface_test(operand);
                interface_match(tag, vector.as_ref(), object_desc, value_types, insts)
            } else if let Some(target) = chain_target {
                let target_desc = new_value(value_types, MirType::I32);
                insts.push((target_desc, Inst::TypeDescAddr { handle: target }));
                let scanned = new_value(value_types, MirType::I32);
                insts.push((
                    scanned,
                    Inst::CastClassScan {
                        args: alloc::vec![object_desc, target_desc],
                    },
                ));
                scanned
            } else {
                let handles = match closed {
                    Some(ClosedCastTarget::Exactly(handles)) => handles,
                    _ => resolver.cast_subtype_handles(operand),
                };
                if handles.is_empty() {
                    return Err(CilError::Unsupported(inst.opcode));
                }
                let mut matched = new_value(value_types, MirType::I32);
                insts.push((
                    matched,
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value: 0,
                    },
                ));
                for handle in handles {
                    let subtype_desc = new_value(value_types, MirType::I32);
                    insts.push((subtype_desc, Inst::TypeDescAddr { handle }));
                    let eq = new_value(value_types, MirType::I32);
                    insts.push((
                        eq,
                        Inst::Compare {
                            op: CmpOp::Eq,
                            lhs: object_desc,
                            rhs: subtype_desc,
                        },
                    ));
                    let acc = new_value(value_types, MirType::I32);
                    insts.push((
                        acc,
                        Inst::Binary {
                            op: BinOp::Or,
                            lhs: matched,
                            rhs: eq,
                        },
                    ));
                    matched = acc;
                }
                matched
            };
            let zero = new_value(value_types, MirType::I32);
            insts.push((
                zero,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: 0,
                },
            ));
            let mask = new_value(value_types, MirType::I32);
            insts.push((
                mask,
                Inst::Binary {
                    op: BinOp::Sub,
                    lhs: zero,
                    rhs: matched,
                },
            ));
            let object_int = new_value(value_types, MirType::I32);
            insts.push((
                object_int,
                Inst::Convert {
                    value: object,
                    kind: ConvKind::RefToInt,
                },
            ));
            let masked = new_value(value_types, MirType::I32);
            insts.push((
                masked,
                Inst::Binary {
                    op: BinOp::And,
                    lhs: object_int,
                    rhs: mask,
                },
            ));
            let result = new_value(value_types, MirType::ObjectRef);
            insts.push((
                result,
                Inst::Convert {
                    value: masked,
                    kind: ConvKind::IntToRef,
                },
            ));
            stack.push(result);
        }
        other => return Err(CilError::Unsupported(other)),
    }
    Ok(())
}

/// Pass the current values of SSA locals to a merge in slot order. An unwritten
/// local contributes its initial zero (ECMA-335 6th ed I.12.3.2, the `localsinit` flag). Locals
/// with an entry cell use it on both paths.
fn merge_args(
    target_is_merge: bool,
    carried_locals: &[usize],
    locals: &[Option<ValueId>],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Vec<ValueId> {
    if !target_is_merge {
        return Vec::new();
    }
    carried_locals
        .iter()
        .map(|&slot| match locals[slot] {
            Some(value) => value,
            None => {
                let ty = local_types[slot];
                let zero = new_value(value_types, ty);
                insts.push((zero, zero_inst(ty)));
                zero
            }
        })
        .collect()
}

/// The instruction that zero-initializes a value of `ty`: a zeroed struct for a value type, a
/// zero constant otherwise -- how an unwritten local or a propagation placeholder defaults.
pub(crate) fn zero_inst(ty: MirType) -> Inst {
    if matches!(ty, MirType::ValueType { .. }) {
        Inst::InitStruct
    } else {
        Inst::ConstInt { ty, value: 0 }
    }
}

/// Boxing an empty nullable yields null. Unboxing null yields the zero-initialized nullable.
/// Only the present path allocates a box or reads its payload (ECMA-335 6th ed III.4.1 and III.4.33).
fn lower_nullable_conversion(
    opcode: Opcode,
    layout: NullableLayout,
    input: ValueId,
    types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
    blocks: &mut Vec<BasicBlock>,
    block_count: usize,
) -> Result<(Terminator, usize, ValueId), CilError> {
    let boxing = opcode == Opcode::Box;
    let (source_ty, result_ty) = if boxing {
        (layout.slot, MirType::ObjectRef)
    } else {
        (MirType::ObjectRef, layout.slot)
    };
    if types.get(input.index()) != Some(&source_ty) {
        return Err(CilError::BadOperand);
    }
    let absent = new_value(types, result_ty);
    insts.push((absent, zero_inst(result_ty)));
    let cond = new_value(types, MirType::I32);
    let mut present = Vec::new();
    let (nullable, object) = if boxing {
        insts.push((cond, Inst::FieldLoadNarrow {
            base: input, offset: layout.has_value, size: 1, signed: false,
        }));
        let object = new_value(types, MirType::ObjectRef);
        present.push((object, Inst::Alloc {
            handle: layout.boxed.handle,
            payload_size: layout.boxed.size,
            ref_offsets: layout.boxed.reference_offsets.into_boxed_slice(),
        }));
        (input, object)
    } else {
        insts.push((cond, Inst::Convert { value: input, kind: ConvKind::RefToInt }));
        let one = new_value(types, MirType::I32);
        present.push((one, Inst::ConstInt { ty: MirType::I32, value: 1 }));
        present.push((new_value(types, MirType::I32), Inst::FieldStoreNarrow {
            base: absent, offset: layout.has_value, value: one, size: 1,
        }));
        (absent, input)
    };
    if layout.boxed.size != 0 {
        let field = new_value(types, MirType::ManagedPtr);
        present.push((field, Inst::FieldAddr { base: nullable, offset: layout.value }));
        let size = new_value(types, MirType::I32);
        present.push((size, Inst::ConstInt { ty: MirType::I32, value: i64::from(layout.boxed.size) }));
        let (dst, src) = if boxing { (object, field) } else { (field, object) };
        present.push((new_value(types, MirType::I32), Inst::CopyBlock { dst, src, size }));
    }
    let present_id = BlockId((block_count + blocks.len()) as u32);
    let continuation = blocks.len() + 1 + usize::from(boxing);
    let join = BlockId((block_count + continuation) as u32);
    let result = if boxing { new_value(types, result_ty) } else { absent };
    blocks.push(BasicBlock {
        params: Vec::new(),
        insts: present,
        terminator: Some(Terminator::Jump {
            target: join, args: if boxing { vec![object] } else { Vec::new() },
        }),
    });
    let empty_path = if boxing {
        let block = BlockId((block_count + blocks.len()) as u32);
        blocks.push(BasicBlock {
            params: Vec::new(),
            insts: Vec::new(),
            terminator: Some(Terminator::Jump { target: join, args: vec![absent] }),
        });
        block
    } else {
        join
    };
    blocks.push(BasicBlock {
        params: if boxing { vec![result] } else { Vec::new() },
        insts: Vec::new(),
        terminator: None,
    });
    Ok((Terminator::Branch {
        cond, if_true: present_id, true_args: Vec::new(), if_false: empty_path, false_args: Vec::new(),
    }, continuation, result))
}

/// How a synthesized dispatch decides a catch clause matches the in-flight exception.
#[derive(Clone)]
enum DispatchMatch {
    /// `catch (System.Exception)` / `catch {}`: any in-flight exception (a nonzero tag) matches.
    CatchAll,
    /// `catch (T)`: the in-flight tag matches any tag in this set -- `T`'s own tag (exact match)
    /// plus the tags of every in-program subtype of `T` (so a thrown subtype is caught). A single
    /// element is the plain exact-match case.
    Tags(Vec<u32>),
    /// `catch (T)` that calls the matcher for `T` ([`catch_matcher_symbol`]) with the tag in flight, and takes the
    /// handler when it answers 1: in a library's own code, for a class `T` that another assembly can derive from,
    /// since the library is lowered without those assemblies in sight; and in a program's own code, for a class `T`
    /// whose list is long, so that one matcher serves every clause that names it. The program's object lays each
    /// matcher, from every assembly of the image.
    Matcher(u32),
    /// Address of this invocation's clause record.
    Filter(ValueId),
}

struct CatchTarget {
    block: usize,
    record: Option<ValueId>,
}

/// The symbol of the matcher for the class whose exception tag is `tag`: a function of the program's object that
/// takes a tag and answers 1 when it is `tag` or the tag of a class below that class, in any assembly of the image.
pub(crate) fn catch_matcher_symbol(tag: u32) -> alloc::string::String {
    alloc::format!("__lamella_catch_{tag:08x}")
}

/// The match rule and handler block for the catch clause at `clause_index`.
fn catch_dispatch(
    resolver: &dyn CallResolver,
    catch_clauses: &[&EhClause],
    handler_block_of_clause: &[CatchTarget],
    clause_index: usize,
) -> Result<(DispatchMatch, usize), CilError> {
    let target = &handler_block_of_clause[clause_index];
    if let EhKind::Filter { .. } = catch_clauses[clause_index].kind {
        let record = target.record.ok_or(CilError::UnsupportedControlFlow(ControlFlowGap::ExceptionFilter))?;
        return Ok((DispatchMatch::Filter(record), target.block));
    }
    let EhKind::Catch(catch_token) = &catch_clauses[clause_index].kind else {
        return Err(CilError::Unsupported(Opcode::Throw));
    };
    let operand = Operand::Token(*catch_token);
    let match_kind = if resolver.is_catch_all_type(&operand) {
        DispatchMatch::CatchAll
    } else if let Some(tag) = resolver.catch_matcher(&operand) {
        DispatchMatch::Matcher(tag)
    } else {
        let tags = resolver.subtype_tags(&operand);
        if tags.is_empty() {
            return Err(CilError::UnmatchableCatchType);
        }
        DispatchMatch::Tags(tags)
    };
    Ok((match_kind, target.block))
}

/// Maps catch clause indices (in first-match order) to their (match rule, handler block) pairs, for
/// a dispatch cascade.
fn catch_dispatch_list(
    clause_indices: &[usize],
    resolver: &dyn CallResolver,
    catch_clauses: &[&EhClause],
    handler_block_of_clause: &[CatchTarget],
) -> Result<Vec<(DispatchMatch, usize)>, CilError> {
    clause_indices
        .iter()
        .map(|&c| catch_dispatch(resolver, catch_clauses, handler_block_of_clause, c))
        .collect()
}

/// Native stack maps must exclude the tag because its bits can match a heap address.
/// Flat images use the reference slot for the tag until they build a temporary object.
fn catch_tag_type(resolver: &dyn CallResolver) -> MirType {
    if resolver.carries_exception_objects() { MirType::I32 } else { MirType::ObjectRef }
}

fn match_tag(
    match_kind: &DispatchMatch,
    loaded: ValueId,
    value_types: &mut Vec<MirType>,
    dispatch_insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    match match_kind {
        DispatchMatch::Filter(record) => {
            let selected = filters::search(*record, value_types, dispatch_insts);
            cmp_value(CmpOp::Eq, selected, *record, value_types, dispatch_insts)
        }
        DispatchMatch::CatchAll => loaded,
        DispatchMatch::Tags(tags) => {
            let mut cond: Option<ValueId> = None;
            for &tag in tags {
                let expected = new_value(value_types, MirType::I32);
                dispatch_insts.push((
                    expected,
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value: i64::from(tag),
                    },
                ));
                let matched = new_value(value_types, MirType::I32);
                dispatch_insts.push((
                    matched,
                    Inst::Compare {
                        op: CmpOp::Eq,
                        lhs: loaded,
                        rhs: expected,
                    },
                ));
                cond = Some(match cond {
                    None => matched,
                    Some(prev) => {
                        let combined = new_value(value_types, MirType::I32);
                        dispatch_insts.push((
                            combined,
                            Inst::Binary {
                                op: BinOp::Or,
                                lhs: prev,
                                rhs: matched,
                            },
                        ));
                        combined
                    }
                });
            }
            cond.unwrap_or(loaded)
        }
        DispatchMatch::Matcher(tag) => {
            let answer = new_value(value_types, MirType::I32);
            dispatch_insts.push((
                answer,
                Inst::PInvoke {
                    import: catch_matcher_symbol(*tag).into_boxed_str(),
                    args: alloc::vec![loaded],
                },
            ));
            answer
        }
    }
}

/// Tests the catch clauses in order. The first match saves the tag, clears
/// it in the shared pair and jumps to the handler with the throw site's
/// locals. The last block passes an unmatched exception to an enclosing
/// cleanup or returns with the pair still in flight. The result is the
/// first dispatch block's index.
#[allow(clippy::too_many_arguments)]
fn synthesize_dispatch(
    catches: &[(DispatchMatch, usize)],
    tag_type: MirType,
    unwind: Option<usize>,
    locals: &[Option<ValueId>],
    carried_locals: &[usize],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
    propagate_fixups: &mut Vec<usize>,
) -> usize {
    let base = block_count + split_blocks.len();
    let no_match_block = match (unwind, propagate_fixups.first()) {
        (None, Some(&shared)) => shared,
        _ => base + 2 * catches.len(),
    };

    for (i, (match_kind, handler_block)) in catches.iter().enumerate() {
        let clear = base + 2 * i + 1;
        let next = if i + 1 < catches.len() {
            base + 2 * (i + 1)
        } else {
            no_match_block
        };

        let mut dispatch_insts: Vec<(ValueId, Inst)> = Vec::new();
        let loaded = new_value(value_types, MirType::I32);
        dispatch_insts.push((
            loaded,
            Inst::StaticLoad {
                owner: StaticOwner::Own,
                offset: G_EXCEPTION_TAG_OFFSET,
            },
        ));
        let cond = match_tag(match_kind, loaded, value_types, &mut dispatch_insts);
        split_blocks.push(BasicBlock {
            params: Vec::new(),
            insts: dispatch_insts,
            terminator: Some(Terminator::Branch {
                cond,
                if_true: BlockId(clear as u32),
                true_args: Vec::new(),
                if_false: BlockId(next as u32),
                false_args: Vec::new(),
            }),
        });

        // The handler entry parameter occupies the exception's stack slot.
        // It carries the tag until the handler loads the reference for a read.
        let mut clear_insts: Vec<(ValueId, Inst)> = Vec::new();
        let tag = load_exception_word(G_EXCEPTION_TAG_OFFSET, tag_type, value_types, &mut clear_insts);
        let zero = new_value(value_types, MirType::I32);
        clear_insts.push((
            zero,
            Inst::ConstInt {
                ty: MirType::I32,
                value: 0,
            },
        ));
        let cleared = new_value(value_types, MirType::I32);
        clear_insts.push((
            cleared,
            Inst::StaticStore {
                owner: StaticOwner::Own,
                offset: G_EXCEPTION_TAG_OFFSET,
                value: zero,
            },
        ));
        let mut handler_args = merge_args(
            true,
            carried_locals,
            locals,
            local_types,
            value_types,
            &mut clear_insts,
        );
        handler_args.push(tag);
        split_blocks.push(BasicBlock {
            params: Vec::new(),
            insts: clear_insts,
            terminator: Some(Terminator::Jump {
                target: BlockId(*handler_block as u32),
                args: handler_args,
            }),
        });
    }

    let no_match = match unwind {
        Some(finally) => {
            let mut landing_insts: Vec<(ValueId, Inst)> = Vec::new();
            let args = merge_args(
                true,
                carried_locals,
                locals,
                local_types,
                value_types,
                &mut landing_insts,
            );
            let index = block_count + split_blocks.len();
            split_blocks.push(BasicBlock {
                params: Vec::new(),
                insts: landing_insts,
                terminator: Some(Terminator::Jump {
                    target: BlockId(finally as u32),
                    args,
                }),
            });
            index
        }
        None => push_propagate(split_blocks, block_count, propagate_fixups),
    };
    debug_assert_eq!(no_match, no_match_block);

    base
}

/// The local slot a load-ish opcode reads (`ldloc`/`ldloca` in all their spellings), or `None` for
/// any other opcode. `ldloca` counts: taking a binding's ADDRESS is a read that can outlive it.
fn local_load_slot(inst: &Instruction) -> Option<usize> {
    match (inst.opcode, &inst.operand) {
        (Opcode::Ldloc0, _) => Some(0),
        (Opcode::Ldloc1, _) => Some(1),
        (Opcode::Ldloc2, _) => Some(2),
        (Opcode::Ldloc3, _) => Some(3),
        (
            Opcode::LdlocS | Opcode::Ldloc | Opcode::LdlocaS | Opcode::Ldloca,
            Operand::Variable(n),
        ) => Some(*n as usize),
        _ => None,
    }
}

/// The argument slot that an `ldarg` in any of its spellings reads, or `None` for any other opcode.
fn argument_load_slot(inst: &Instruction) -> Option<usize> {
    match (inst.opcode, &inst.operand) {
        (Opcode::Ldarg0, _) => Some(0),
        (Opcode::Ldarg1, _) => Some(1),
        (Opcode::Ldarg2, _) => Some(2),
        (Opcode::Ldarg3, _) => Some(3),
        (Opcode::LdargS | Opcode::Ldarg, Operand::Variable(n)) => Some(usize::from(*n)),
        _ => None,
    }
}

/// Whether the instruction behind `code[at]` takes the value that `code[at]` pushes, so that nothing runs while it waits.
fn taken_at_once(code: &[Instruction], at: usize, resolver: &dyn CallResolver) -> bool {
    let Some(next) = code.get(at + 1) else {
        return false;
    };
    match next.opcode {
        Opcode::Dup => false,
        Opcode::Ret => true,
        Opcode::Call | Opcode::Callvirt => called(resolver, next).is_some_and(|info| info.args > 0),
        Opcode::Newobj => called(resolver, next).is_some_and(|info| info.args > usize::from(info.has_this)),
        opcode => pending_operand_reads(opcode).is_some_and(|taken| taken > 0),
    }
}

/// Whether the address of a structure, taken by the instruction before `behind`, is only used to read a field, of the
/// structure or of one inside it.
fn only_reads_a_field(behind: &[Instruction]) -> bool {
    behind
        .iter()
        .find(|inst| inst.opcode != Opcode::Ldflda)
        .is_some_and(|inst| inst.opcode == Opcode::Ldfld)
}

/// The local slot a store-ish opcode writes (`stloc` in all its spellings), or `None` otherwise.
fn local_store_slot(inst: &Instruction) -> Option<usize> {
    match (inst.opcode, &inst.operand) {
        (Opcode::Stloc0, _) => Some(0),
        (Opcode::Stloc1, _) => Some(1),
        (Opcode::Stloc2, _) => Some(2),
        (Opcode::Stloc3, _) => Some(3),
        (Opcode::StlocS | Opcode::Stloc, Operand::Variable(n)) => Some(*n as usize),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatchInput {
    Tag,
    Null,
    Object,
}

fn catches_exhaustion(resolver: &dyn CallResolver, operand: &Operand) -> bool {
    resolver.is_catch_all_type(operand) || resolver.subtype_tags(operand).contains(&HEAP_EXHAUSTED_TAG)
}

/// A bare rethrow must use the exception that reached the handler
/// (ECMA-334 2nd ed 15.10, The try statement). If the factory had to
/// substitute a memory fault, only the returned object knows its type.
pub(crate) fn caught_exception_tag(
    original: ValueId,
    object: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let descriptor = new_value(value_types, MirType::I32);
    insts.push((descriptor, Inst::LoadTypeDesc { object }));
    let actual = descriptor_word(descriptor, TYPE_DESC_TAG_OFFSET as i32, value_types, insts);

    // A named tag has its high bit set. Keep the two special memory tags
    // unchanged so startup can still distinguish a failed heap request.
    let shift = new_value(value_types, MirType::I32);
    insts.push((shift, Inst::ConstInt { ty: MirType::I32, value: 31 }));
    let mut binary = |op, lhs, rhs| {
        let id = new_value(value_types, MirType::I32);
        insts.push((id, Inst::Binary { op, lhs, rhs }));
        id
    };
    let named = binary(BinOp::ShrSigned, original, shift);
    let changed = binary(BinOp::Xor, original, actual);
    let replace = binary(BinOp::And, named, changed);
    binary(BinOp::Xor, original, replace)
}

/// A native handler can discard the tag directly. A store to a reference local
/// needs a valid reference even when no instruction reads the stored value.
fn catch_input(body: &MethodBodyImage, clause: &EhClause, exception_objects: bool) -> CatchInput {
    if !exception_objects {
        return CatchInput::Tag;
    }
    let code = &body.code;
    let Some((entry, first)) = code.iter().enumerate()
        .take(clause.handler_range.end as usize)
        .skip(clause.handler_range.start as usize)
        .find(|(_, inst)| inst.opcode != Opcode::Nop)
    else {
        return CatchInput::Object;
    };
    match local_store_slot(first) {
        None if first.opcode == Opcode::Pop => CatchInput::Tag,
        Some(slot) if !reads_caught_local(body, entry, slot) => CatchInput::Null,
        _ => CatchInput::Object,
    }
}

/// Follow each branch until it overwrites the local, including paths out of the
/// handler. An address can be taken even before the catch stores the reference.
fn reads_caught_local(body: &MethodBodyImage, entry: usize, slot: usize) -> bool {
    let code = &body.code;
    if code.iter().any(|inst| matches!(inst.opcode, Opcode::Ldloca | Opcode::LdlocaS)
        && local_load_slot(inst) == Some(slot))
    {
        return true;
    }
    let mut seen = vec![false; code.len()];
    let mut pending = vec![entry + 1];
    while let Some(i) = pending.pop() {
        let Some(inst) = code.get(i) else { return true };
        if seen[i] || local_store_slot(inst) == Some(slot) {
            continue;
        }
        seen[i] = true;
        if local_load_slot(inst) == Some(slot) {
            return true;
        }
        pending.extend(control_flow::successors(inst, i));
        for region in &body.handlers {
            // Include exceptional exits and the cleanup on a normal leave.
            let protected = region.try_range.start as usize..region.try_range.end as usize;
            if protected.contains(&i) {
                pending.push(region.handler_range.start as usize);
            }
            // The catch can itself be inside a cleanup. Its local can reach
            // any continuation of a leave that runs that cleanup.
            if inst.opcode == Opcode::Endfinally
                && (region.handler_range.start as usize..region.handler_range.end as usize).contains(&i)
            {
                for j in protected {
                    let Some(exit) = code.get(j) else { return true };
                    if matches!(exit.opcode, Opcode::Leave | Opcode::LeaveS) {
                        pending.extend(control_flow::successors(exit, j));
                    }
                }
            }
        }
    }
    false
}

/// How a handler uses its catch variable determines whether it can retain the object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatchBinding {
    /// No binding, or a binding never read: `catch (T)` (whose handler entry `pop`s the exception),
    /// `catch (T e)` with `e` unused, and a handler that only throws it again. The exception stays
    /// a TAG -- exactly today's lowering, and the reason a handler that ignores `e` costs nothing.
    Unread,
    /// A binding that is read, and every read is a use that CANNOT retain the reference past the
    /// handler -- so a frame-materialized object is safe.
    ReadInPlace,
    /// A binding that is read somewhere a frame object could OUTLIVE its frame: stored to a field or
    /// another local, returned, thrown, or passed as a call ARGUMENT (a callee may keep it). Refused
    /// at compile time rather than compiled into a dangling pointer.
    Escapes,
}

/// Classifies a catch handler's exception binding by walking the handler's instruction range.
///
/// A flat image keeps the object in the handler's frame. Native handlers
/// that use the exception receive a traced reference from the factory.
///
/// The handler starts with the exception on the stack (ECMA-335 1st ed I.11.4.2.5, Overview of Exception Handling).
/// Its first instruction says what becomes of it. `stloc n`
/// is the store of `catch (T e)`, and `pop` drops the exception of `catch (T)`. Any other one is its use: a compiler that
/// optimizes gives a variable that is used once no store, and `catch (T e) { return e.Message; }` begins with the call. Such a use is
/// judged as one behind a store is.
///
/// A STORED EXCEPTION CAN BE READ BEHIND THE HANDLER TOO. `catch (T e) { saved = e; }` has one variable for both then. The object is in
/// this method's frame for its handler, so a use of it there is refused, and a test for null is answered by the tag as by the object
/// ([`loads_behind`]).
///
/// WHY THE SAFE SET IS AN ALLOWLIST AND NOT A BLOCKLIST. A frame object dangles the moment the
/// reference outlives the frame, and the ways a reference can escape are open-ended (a field, an
/// array element, a call argument whose callee stores it, a return). Enumerating the ESCAPES would
/// make every unlisted opcode silently safe; enumerating the SAFE uses makes every unlisted opcode a
/// refusal. The allowlist is deliberately small -- a nullary instance call on the binding, a field
/// read, a null test, a discard -- which is every use the corpus and `libs/` actually make of a
/// caught exception, and it grows by measurement rather than by guess.
///
/// **A CALL IS RECEIVER-POSITION ONLY WHEN THE CALLEE IS NULLARY.** `ldloc e; callvirt get_Message()`
/// reads `e` as the receiver; `ldloc e; call Console.WriteLine(object)` passes it as an ARGUMENT, and
/// the two are indistinguishable by adjacency alone. So the arity comes from the resolved callee
/// ([`CallInfo::args`] counts the receiver), never from the instruction's position. A `box` before a
/// `callvirt` reads as a receiver under the same mistake, where it is in fact the last argument.
fn classify_catch_binding(
    body: &MethodBodyImage,
    handler: lamella_cil::InstructionRange,
    resolver: &dyn CallResolver,
) -> CatchBinding {
    let code = &body.code;
    let (start, end) = (handler.start as usize, handler.end as usize);
    if start >= end || end > code.len() {
        return CatchBinding::Unread;
    }
    let Some(entry) = (start..end).find(|&at| code[at].opcode != Opcode::Nop) else {
        return CatchBinding::Unread;
    };
    let Some(slot) = local_store_slot(&code[entry]) else {
        return match code[entry].opcode {
            Opcode::Pop | Opcode::Throw | Opcode::Rethrow | Opcode::Leave | Opcode::LeaveS => CatchBinding::Unread,
            _ if keeps_nothing(code, entry, resolver) => CatchBinding::ReadInPlace,
            _ => CatchBinding::Escapes,
        };
    };
    if loads_behind(body, handler, entry, slot).into_iter().any(|at| !tests_for_null(code, at + 1)) {
        return CatchBinding::Escapes;
    }
    let mut read = false;
    for i in (entry + 1)..end {
        if local_store_slot(&code[i]) == Some(slot) {
            break;
        }
        if local_load_slot(&code[i]) != Some(slot) {
            continue;
        }
        read = true;
        if matches!(code[i].opcode, Opcode::Ldloca | Opcode::LdlocaS) {
            return CatchBinding::Escapes;
        }
        if !keeps_nothing(code, i + 1, resolver) {
            return CatchBinding::Escapes;
        }
    }
    if read {
        CatchBinding::ReadInPlace
    } else {
        CatchBinding::Unread
    }
}

/// Whether the instruction at `at`, which takes a caught exception from the top of the stack, is one of the uses that a handler has the
/// object for: a test for null, a field read off it, or a call that takes nothing else.
fn keeps_nothing(code: &[Instruction], at: usize, resolver: &dyn CallResolver) -> bool {
    let Some(next) = code.get(at) else {
        return false;
    };
    match next.opcode {
        Opcode::Ldfld => true,
        Opcode::Call | Opcode::Callvirt => {
            resolver.resolve(&next.operand).is_some_and(|info| info.args == 1)
        }
        _ => tests_for_null(code, at),
    }
}

/// Whether the instruction at `at`, which takes a caught exception from the top of the stack, asks only whether it is null, or drops it.
fn tests_for_null(code: &[Instruction], at: usize) -> bool {
    let opcode = |at: usize| code.get(at).map(|inst| inst.opcode);
    match opcode(at) {
        Some(Opcode::Pop | Opcode::Brtrue | Opcode::BrtrueS | Opcode::Brfalse | Opcode::BrfalseS) => true,
        Some(Opcode::Ldnull) => matches!(
            opcode(at + 1),
            Some(Opcode::Ceq | Opcode::CgtUn | Opcode::Beq | Opcode::BeqS | Opcode::BneUn | Opcode::BneUnS)
        ),
        _ => false,
    }
}

/// The instructions outside `handler` that load local `slot` as the store at `entry`, in the handler, left it: each one that is
/// reached from there with no other store to the local before it.
fn loads_behind(
    body: &MethodBodyImage,
    handler: lamella_cil::InstructionRange,
    entry: usize,
    slot: usize,
) -> Vec<usize> {
    let code = &body.code;
    let within = |range: &lamella_cil::InstructionRange, at: usize| (range.start as usize..range.end as usize).contains(&at);
    let mut found = Vec::new();
    let mut seen = alloc::vec![false; code.len()];
    let mut waiting = alloc::vec![entry + 1];
    while let Some(at) = waiting.pop() {
        if at >= code.len() || seen[at] || local_store_slot(&code[at]) == Some(slot) {
            continue;
        }
        seen[at] = true;
        if local_load_slot(&code[at]) == Some(slot) && !within(&handler, at) {
            found.push(at);
        }
        waiting.extend(control_flow::successors(&code[at], at));
        for clause in body.handlers.iter() {
            if within(&clause.try_range, at) {
                waiting.push(clause.handler_range.start as usize);
                if let EhKind::Filter { filter_start } = clause.kind {
                    waiting.push(filter_start as usize);
                }
            }
            if code[at].opcode == Opcode::Endfinally && within(&clause.handler_range, at) {
                for leave in clause.try_range.start as usize..clause.try_range.end as usize {
                    if matches!(code[leave].opcode, Opcode::Leave | Opcode::LeaveS) {
                        waiting.extend(control_flow::successors(&code[leave], leave));
                    }
                }
            }
        }
    }
    found
}

/// Builds the temporary catch object for a flat image. Its header holds
/// the descriptor of the catch type. With only a tag and message in flight,
/// the handler has no descriptor for a more specific runtime type.
///
/// The frame cell starts with the descriptor and a zeroed payload follows.
/// Only the message field can hold a heap reference. The collector must
/// update that field if it moves the string and leave the descriptor alone.
/// A reference to the cell is valid only in the frame that owns it.
fn materialize_catch_binding(
    layout: &ReferenceLayout,
    message_offset: Option<u32>,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let cell = new_value(
        value_types,
        MirType::ValueType {
            handle: crate::stackmaps::EXCEPTION_CELL_HANDLE,
            size: layout.size + 4,
            refs: match message_offset {
                Some(offset) => lamella_ir::RefWords::at_word((4 + offset) / 4),
                None => lamella_ir::RefWords::NONE,
            },
            align: 4,
        },
    );
    insts.push((cell, Inst::InitStruct));
    let header = new_value(value_types, MirType::ManagedPtr);
    insts.push((header, Inst::FieldAddr { base: cell, offset: 0 }));
    let descriptor = new_value(value_types, MirType::I32);
    insts.push((
        descriptor,
        Inst::TypeDescAddr {
            handle: layout.handle,
        },
    ));
    let stored = new_value(value_types, MirType::I32);
    insts.push((
        stored,
        Inst::Store {
            address: header,
            value: descriptor,
            width: 4,
        },
    ));
    if let Some(offset) = message_offset {
        let message = new_value(value_types, MirType::ObjectRef);
        insts.push((
            message,
            Inst::StaticLoad {
                owner: StaticOwner::Own,
                offset: G_EXCEPTION_MESSAGE_OFFSET,
            },
        ));
        let stored = new_value(value_types, MirType::I32);
        insts.push((
            stored,
            Inst::FieldStore {
                base: cell,
                offset: 4 + offset,
                value: message,
            },
        ));
    }
    let object = new_value(value_types, MirType::ObjectRef);
    insts.push((object, Inst::FieldAddr { base: cell, offset: 4 }));
    object
}

enum ExceptionTag {
    Literal(u32),
    Value(ValueId),
}

enum ThrowOperand {
    Object(ValueId),
    Tagged(ExceptionTag, Option<ValueId>),
}

/// Routes a thrown object or an in-flight exception tag to the enclosing handler.
#[allow(clippy::too_many_arguments)]
fn build_eh_throw(
    throw_clauses: &[usize],
    catch_clauses: &[&EhClause],
    handler_block_of_clause: &[CatchTarget],
    finally_protect: Option<usize>,
    finally_handler_block: &[usize],
    resolver: &dyn CallResolver,
    thrown: ThrowOperand,
    locals: &[Option<ValueId>],
    carried_locals: &[usize],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
    propagate_fixups: &mut Vec<usize>,
) -> Result<Terminator, CilError> {
    let mut build_landing = |types: &mut Vec<MirType>| eh_landing(
        throw_clauses,
        catch_clauses,
        handler_block_of_clause,
        finally_protect,
        finally_handler_block,
        resolver,
        locals,
        carried_locals,
        local_types,
        types,
        split_blocks,
        block_count,
        propagate_fixups,
    );
    let jump = |landing: usize| Terminator::Jump {
        target: BlockId(landing as u32),
        args: Vec::new(),
    };
    let thrown = match thrown {
        ThrowOperand::Tagged(tag, payload) => {
            let landing = publish_with_landing(tag, payload, value_types, insts, build_landing)?;
            return Ok(jump(landing));
        }
        ThrowOperand::Object(object) => object,
    };
    let landing = build_landing(value_types)?;
    let jump = jump(landing);

    // A null throw raises NullReferenceException (ECMA-335 1st ed III.4.29, throw - throw an exception).
    if const_value(insts, value_types, thrown) == Some(0) {
        emit_builtin_exception("NullReferenceException", resolver, value_types, insts)?;
        return Ok(jump);
    }
    let null = build_builtin_throw_block(
        "NullReferenceException", landing, resolver, value_types, split_blocks, block_count,
    )?;

    let mut object_insts = Vec::new();
    let descriptor = new_value(value_types, MirType::I32);
    object_insts.push((descriptor, Inst::LoadTypeDesc { object: thrown }));
    let offset = new_value(value_types, MirType::I32);
    object_insts.push((
        offset,
        Inst::ConstInt {
            ty: MirType::I32,
            value: TYPE_DESC_TAG_OFFSET,
        },
    ));
    let address = new_value(value_types, MirType::I32);
    object_insts.push((
        address,
        Inst::Binary {
            op: BinOp::Add,
            lhs: descriptor,
            rhs: offset,
        },
    ));
    let tag = new_value(value_types, MirType::I32);
    object_insts.push((
        tag,
        Inst::Load {
            address,
            width: 4,
            signed: false,
        },
    ));
    let payload = if resolver.carries_exception_objects() {
        Some(thrown)
    } else {
        resolver.exception_message_offset().map(|offset| {
            let message = new_value(value_types, MirType::ObjectRef);
            object_insts.push((message, Inst::FieldLoad { base: thrown, offset }));
            message
        })
    };
    publish_exception(tag, payload, value_types, &mut object_insts);
    let object = block_count + split_blocks.len();
    split_blocks.push(BasicBlock {
        params: Vec::new(),
        insts: object_insts,
        terminator: Some(jump),
    });
    Ok(Terminator::Branch {
        cond: object_is_null(thrown, value_types, insts),
        if_true: BlockId(null as u32),
        true_args: Vec::new(),
        if_false: BlockId(object as u32),
        false_args: Vec::new(),
    })
}

/// A cleanup that calls managed code saves the pending tag and reference.
/// The callee sees a clear tag and can use the pair for its own exception.
/// A new exception that leaves the cleanup replaces the saved one
/// (ECMA-334 2nd ed 15.9.5, The throw statement).
#[derive(Clone, Copy)]
pub(crate) struct PassingException {
    choice: Option<(ValueId, ValueId)>,
    tag: ValueId,
    payload: Option<ValueId>,
}

impl PassingException {
    /// Takes the passing exception, if there is one, out of flight at a handler's entry.
    ///
    /// A collection during the cleanup finds the saved reference in the handler's frame.
    pub(crate) fn take(
        with_payload: bool,
        value_types: &mut Vec<MirType>,
        insts: &mut Vec<(ValueId, Inst)>,
    ) -> Self {
        let tag = load_exception_word(G_EXCEPTION_TAG_OFFSET, MirType::I32, value_types, insts);
        let none = new_value(value_types, MirType::I32);
        insts.push((none, zero_inst(MirType::I32)));
        let payload = with_payload.then(|| {
            // A catch clears only the tag. A normal entry to a cleanup must not turn the
            // previous payload into a live root. Mask it before making a traced reference.
            let raw = load_exception_word(G_EXCEPTION_MESSAGE_OFFSET, MirType::I32, value_types, insts);
            let active = cmp_value(CmpOp::Ne, tag, none, value_types, insts);
            let mask = new_value(value_types, MirType::I32);
            insts.push((mask, Inst::Binary { op: BinOp::Sub, lhs: none, rhs: active }));
            let bits = new_value(value_types, MirType::I32);
            insts.push((bits, Inst::Binary { op: BinOp::And, lhs: raw, rhs: mask }));
            let saved = new_value(value_types, MirType::ObjectRef);
            insts.push((saved, Inst::Convert { value: bits, kind: ConvKind::IntToRef }));
            saved
        });
        store_exception_word(G_EXCEPTION_TAG_OFFSET, none, value_types, insts);
        Self { tag, payload, choice: None }
    }

    /// Puts the exception back in flight, where the search for its handler goes on.
    pub(crate) fn put_back(self, value_types: &mut Vec<MirType>, insts: &mut Vec<(ValueId, Inst)>) {
        if let Some((state, choice)) = self.choice {
            filters::store(state, filters::CHOICE, choice, value_types, insts);
        }
        publish_exception(self.tag, self.payload, value_types, insts);
    }
}

/// Store the payload before the tag that makes it visible to a handler. No call or
/// collection can separate the two stores. A fault without a payload writes null so
/// the next handler cannot see a reference from an earlier throw.
pub(crate) fn publish_exception(
    tag: ValueId,
    payload: Option<ValueId>,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) {
    publish_with_landing(ExceptionTag::Value(tag), payload, value_types, insts, |_| ());
}

/// Assign value IDs in the dispatch blocks after numbering the payload store
/// and any tag literal. This keeps spill addresses stable in handlers that
/// ignore the object. The builder can add blocks but cannot insert instructions
/// between the stores here.
fn publish_with_landing<T>(
    tag: ExceptionTag,
    payload: Option<ValueId>,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
    build_landing: impl FnOnce(&mut Vec<MirType>) -> T,
) -> T {
    let payload = payload.unwrap_or_else(|| {
        let empty = new_value(value_types, MirType::ObjectRef);
        insts.push((empty, zero_inst(MirType::ObjectRef)));
        empty
    });
    store_exception_word(G_EXCEPTION_MESSAGE_OFFSET, payload, value_types, insts);
    let tag = match tag {
        ExceptionTag::Literal(tag) => {
            let id = new_value(value_types, MirType::I32);
            insts.push((id, Inst::ConstInt { ty: MirType::I32, value: i64::from(tag) }));
            id
        }
        ExceptionTag::Value(id) => id,
    };
    let landing = build_landing(value_types);
    store_exception_word(G_EXCEPTION_TAG_OFFSET, tag, value_types, insts);
    landing
}

/// Whether the handler of a `finally` or `fault` clause can run other managed code, or has a protected region of its own, whose
/// `leave` and `endfinally` ask the word in flight. Such a handler keeps the passing exception aside ([`PassingException`]).
fn handler_keeps_the_passing_exception(
    code: &[Instruction],
    clause: &EhClause,
    clauses: &[EhClause],
    resolver: &dyn CallResolver,
) -> bool {
    let handler = clause.handler_range.start as usize..clause.handler_range.end as usize;
    clauses.iter().any(|inner| handler.contains(&(inner.try_range.start as usize)))
        || code
            .get(handler)
            .is_none_or(|body| !body.iter().all(|inst| runs_no_managed_code(inst, resolver)))
}

/// Whether an instruction is one of those that certainly run no other managed code. An opcode that is not named here counts as one
/// that may, which costs its handler a few instructions and never an answer.
fn runs_no_managed_code(inst: &Instruction, resolver: &dyn CallResolver) -> bool {
    match inst.opcode {
        Opcode::Ldsfld | Opcode::Ldsflda | Opcode::Stsfld => {
            resolver.type_init_thunk(&inst.operand, InitTrigger::StaticField).is_none()
        }
        Opcode::Nop | Opcode::Dup | Opcode::Pop | Opcode::Endfinally | Opcode::Switch | Opcode::Volatile
        | Opcode::Ldarg0 | Opcode::Ldarg1 | Opcode::Ldarg2 | Opcode::Ldarg3 | Opcode::LdargS | Opcode::Ldarg
        | Opcode::LdargaS | Opcode::Ldarga | Opcode::StargS | Opcode::Starg
        | Opcode::Ldloc0 | Opcode::Ldloc1 | Opcode::Ldloc2 | Opcode::Ldloc3 | Opcode::LdlocS | Opcode::Ldloc
        | Opcode::LdlocaS | Opcode::Ldloca
        | Opcode::Stloc0 | Opcode::Stloc1 | Opcode::Stloc2 | Opcode::Stloc3 | Opcode::StlocS | Opcode::Stloc
        | Opcode::Ldnull | Opcode::LdcI8 | Opcode::LdcR4 | Opcode::LdcR8
        | Opcode::Ldfld | Opcode::Ldflda | Opcode::Stfld
        | Opcode::Add | Opcode::Sub | Opcode::Mul | Opcode::And | Opcode::Or | Opcode::Xor | Opcode::Neg | Opcode::Not
        | Opcode::Shl | Opcode::Shr | Opcode::ShrUn
        | Opcode::Ceq | Opcode::Cgt | Opcode::CgtUn | Opcode::Clt | Opcode::CltUn => true,
        op => control_flow::pushes_i4_constant(op) || control_flow::branch_kind(op).is_some(),
    }
}

fn load_exception_word(
    offset: u32,
    ty: MirType,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let loaded = new_value(value_types, ty);
    insts.push((loaded, Inst::StaticLoad { owner: StaticOwner::Own, offset }));
    loaded
}

fn store_exception_word(
    offset: u32,
    value: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) {
    let stored = new_value(value_types, MirType::I32);
    insts.push((stored, Inst::StaticStore { owner: StaticOwner::Own, offset, value }));
}

/// Builds the terminator for a try-body block ending in `leave` that exits a caught try
/// (`throw_clause` names the catch): the cross-call propagation check. A may-throw call in the
/// body left `g_exception_tag` set if it propagated, so the leave loads the tag and, when it is
/// nonzero, branches to the catch's dispatch instead of leaving normally; when it is zero the try
/// completed, so it leaves to `leave_target` (through a landing block when that is a merge, since a
/// `Branch` edge carries no arguments). Scoped to one may-throw call per try body checked at the
/// exit -- a side effect between a throwing call and the leave is not yet modeled.
#[allow(clippy::too_many_arguments)]
fn build_eh_leave(
    leave_target: usize,
    throw_clauses: &[usize],
    catch_clauses: &[&EhClause],
    handler_block_of_clause: &[CatchTarget],
    unwind: Option<usize>,
    resolver: &dyn CallResolver,
    takes_edge_params: &impl Fn(usize) -> bool,
    entry_args: &[ValueId],
    locals: &[Option<ValueId>],
    carried_locals: &[usize],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
    propagate_fixups: &mut Vec<usize>,
) -> Result<Terminator, CilError> {
    let catches = catch_dispatch_list(
        throw_clauses,
        resolver,
        catch_clauses,
        handler_block_of_clause,
    )?;
    let in_flight = new_value(value_types, MirType::I32);
    insts.push((
        in_flight,
        Inst::StaticLoad {
            owner: StaticOwner::Own,
            offset: G_EXCEPTION_TAG_OFFSET,
        },
    ));
    let dispatch = synthesize_dispatch(
        &catches,
        catch_tag_type(resolver),
        unwind,
        locals,
        carried_locals,
        local_types,
        value_types,
        split_blocks,
        block_count,
        propagate_fixups,
    );
    let landing = split_edge_to_merge(
        leave_target,
        takes_edge_params,
        entry_args,
        carried_locals,
        locals,
        local_types,
        &[],
        value_types,
        split_blocks,
        block_count,
    );
    Ok(Terminator::Branch {
        cond: in_flight,
        if_true: BlockId(dispatch as u32),
        true_args: Vec::new(),
        if_false: BlockId(landing as u32),
        false_args: Vec::new(),
    })
}

/// Tests whether a call can leave an exception in flight. A throwing method
/// returns to its caller with a nonzero tag. The caller must check that tag
/// before executing the next instruction. A cross-assembly managed call uses
/// [`Inst::PInvoke`], so it needs the same check as an internal call.
fn may_leave_exception(inst: &Inst) -> bool {
    matches!(
        inst,
        Inst::Call { .. }
            | Inst::CallVirtual { .. }
            | Inst::CallInterface { .. }
            | Inst::CallIndirect { .. }
            | Inst::InvokeDelegate { .. }
            | Inst::PInvoke { .. }
    )
}

/// The block an exception a CALL left in flight must reach, given the clauses that enclose the call:
/// the enclosing catches' dispatch cascade, else a landing that runs the enclosing `finally` first
/// (whose `endfinally` then propagates), else a direct propagation exit. Exactly the routing
/// [`build_eh_throw`] performs, minus the tag store -- a throwing callee has already written it.
///
/// Every target is PARAMETER-LESS, because the post-call test is a `Branch` and a `Branch` edge
/// carries no arguments: the dispatch cascade and the propagation exit take none by construction,
/// and the finally arm gets a landing block that supplies the locals through a `Jump`.
///
/// THE INNERMOST REGION WINS. `throw_clauses` holds the catches inside the innermost `finally` around the call and no
/// others: every finally between the fault site and a handler has to complete first, so a catch further out is asked by
/// the end of that finally ([`build_eh_endfinally`]). Entering it from here would skip a C# `using`'s `Dispose` or a
/// `lock`'s release.
///
/// TOTAL over the three routings on purpose. WHICH call sites are worth testing is a code-size
/// question the caller answers (it tests inside a protected region, so the propagation arm is the
/// one no post-call test reaches); WHICH handler an in-flight exception belongs to is not, and is
/// answered here.
#[allow(clippy::too_many_arguments)]
fn eh_landing(
    throw_clauses: &[usize],
    catch_clauses: &[&EhClause],
    handler_block_of_clause: &[CatchTarget],
    finally_protect: Option<usize>,
    finally_handler_block: &[usize],
    resolver: &dyn CallResolver,
    locals: &[Option<ValueId>],
    carried_locals: &[usize],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
    propagate_fixups: &mut Vec<usize>,
) -> Result<usize, CilError> {
    if !throw_clauses.is_empty() {
        let catches = catch_dispatch_list(
            throw_clauses,
            resolver,
            catch_clauses,
            handler_block_of_clause,
        )?;
        let unwind = finally_protect.map(|clause| finally_handler_block[clause]);
        return Ok(synthesize_dispatch(
            &catches,
            catch_tag_type(resolver),
            unwind,
            locals,
            carried_locals,
            local_types,
            value_types,
            split_blocks,
            block_count,
            propagate_fixups,
        ));
    }
    if let Some(clause) = finally_protect {
        let mut landing_insts: Vec<(ValueId, Inst)> = Vec::new();
        let args = merge_args(
            true,
            carried_locals,
            locals,
            local_types,
            value_types,
            &mut landing_insts,
        );
        let index = block_count + split_blocks.len();
        split_blocks.push(BasicBlock {
            params: Vec::new(),
            insts: landing_insts,
            terminator: Some(Terminator::Jump {
                target: BlockId(finally_handler_block[clause] as u32),
                args,
            }),
        });
        return Ok(index);
    }
    Ok(push_propagate(split_blocks, block_count, propagate_fixups))
}

/// The kind of runtime check a may-trap access needs, and the builtin exception it raises.
#[derive(Clone)]
enum TrapKind {
    /// An array element access: `index >= length` (unsigned) -> `IndexOutOfRangeException`.
    Bounds,
    /// `stelem.ref`: the bounds check above, and THEN the covariant-store type check III.4.28
    /// requires -> `ArrayTypeMismatchException`. Two checks with two different exceptions, so they
    /// cannot fold into one condition -- the bounds check's in-range edge runs the store check, and
    /// only its pass edge reaches the store.
    ///
    /// Array covariance makes `object[] o = new string[2]` legal, so the element type the store must
    /// satisfy is the array's RUNTIME one and is not knowable at compile time. It is read from the
    /// array's own descriptor (`element_desc@16`) and the stored value's type is walked up its
    /// base-pointer chain against it -- the same scan `castclass` uses.
    ///
    /// An element that is an interface is on no value's chain, so when the walk finds nothing the
    /// value's itable is asked for the tag in the array's `cast_class@20` word, which is what a
    /// `castclass` to that interface asks. A class element's word is 0, which no itable holds, so
    /// its refusal stands and a store the walk accepts never reaches the second question.
    BoundsThenArrayStore,
    /// A writable reference to an array element requires the exact runtime element type
    /// (ECMA-335 6th ed III.4.9).
    BoundsThenArrayAddress(Operand),
    /// A rectangular array's `Get`, `Set` or `Address`: any index at or past its own dimension (unsigned)
    /// -> `IndexOutOfRangeException`.
    RectangularBounds {
        /// The number of indices, each checked against the dimension word at `[array + 4k]`.
        rank: usize,
    },
    /// A field load, or an array's length, on an object from the stack: `base == 0` ->
    /// `NullReferenceException`. A `callvirt`'s receiver takes the same test, laid at the call rather
    /// than leading a block ([`null_receiver_operands`]).
    NullRef,
    /// A closed instance delegate raises ArgumentException when its receiver is null: its
    /// constructor takes the object an instance method is called on (ECMA-335 6th ed II.14.6),
    /// and .NET refuses null there.
    NullDelegateTarget,
    /// Unboxing a non-nullable value type requires a non-null box with an accepted descriptor
    /// (ECMA-335 6th ed III.4.32 and III.4.33).
    ///
    /// A SET, not one handle: III.4.32 admits the enum/underlying interchange, so an enum unboxes as
    /// itself, as any enum with the SAME underlying primitive, and as that primitive. A struct's set
    /// is just itself, so it costs the single compare this always emitted. See
    /// `resolver::unbox_accepted_handles` for why the set is bounded to BOX TARGETS.
    Cast(Vec<TypeHandle>),
    /// A separately linked library reads the concrete box's primitive element code.
    UnboxPrimitive(u8),
    /// `castclass T`: the object's runtime TypeDesc must be one of the target's accepted handles
    /// (`T` plus its in-program subtypes); if none match -> `InvalidCastException`.
    CastClass(Vec<TypeHandle>),
    /// `castclass T` for an in-program TypeDef T: walk the object's TypeDesc base_ptr chain for T's
    /// descriptor (the exact base-pointer scan). O(depth), no per-subtype compares -> `InvalidCastException`.
    CastClassChain(TypeHandle),
    /// `castclass T[]`: the object must be an array of the same rank whose element passes
    /// ECMA-335 III.4.3's array-element rule. Shares its predicate with `isinst`'s.
    CastArray(ArrayCastTest),
    /// `castclass I` for an INTERFACE I: the object's type must IMPLEMENT it, which is an itable lookup
    /// of one of I's method tags rather than any kind of subtype test -> `InvalidCastException`. NULL
    /// passes, as it does for every reference cast. See [`lamella_ir::Inst::InterfaceHasTag`].
    CastInterface(u32, Option<ArrayCastTest>),
    /// Integer division and remainder check for a zero divisor. Signed operations
    /// also raise overflow for the minimum value divided by minus one
    /// (ECMA-335 6th ed III.3.31 and III.3.55).
    IntegerDivide { signed: bool },
    /// A checked `add.ovf`/`sub.ovf` (and `.un`) whose result overflows -> `OverflowException`.
    Overflow(OverflowKind),
    /// A checked `conv.ovf.*` whose value lies outside the target type's range -> `OverflowException`.
    /// `lo` is the inclusive lower bound; `hi` the inclusive upper, or `None` for a `u64` target, whose
    /// maximum does not fit an `i64` -- no integer source exceeds it, and a float source is tested
    /// against 2^64. Bounds + the value's compares run at the value's own width (i64 when narrowing a
    /// `long`); a bound the source cannot reach -- a `u32`/`u64` upper bound past i32::MAX, or
    /// `i64::MIN`, from an i32 source -- has its compare skipped.
    /// `unsigned_source` is the `.un` family: the source reads UNSIGNED, so there is no lower bound (it is
    /// never negative) and the upper compare is UNSIGNED -- e.g. `conv.ovf.i4.un` on `0xFFFFFFFF`
    /// (4294967295) overflows, where `conv.ovf.i4` on the same bits (-1) does not.
    ConvOverflow {
        lo: i64,
        hi: Option<i64>,
        unsigned_source: bool,
    },
}

impl TrapKind {
    /// Whether this check raises on its own with NO enclosing try, so it is hoisted everywhere.
    ///
    /// A cast and a checked-arithmetic test raise a catchable exception that PROPAGATES, so a caller
    /// can catch it across the call and the check has to be emitted even in a method with no handler
    /// of its own. Every other kind sits behind an inline trap in the backend, which has nowhere to
    /// route without a local catch or finally, so hoisting it there would change a trap into nothing.
    ///
    /// THE MATCH IS EXHAUSTIVE ON PURPOSE AND MUST STAY THAT WAY. A new variant is a compile error
    /// here, which is the whole point: the answer for a new kind of check has to be given, not
    /// inherited from a wildcard.
    fn raises_without_local_try(&self) -> bool {
        match self {
            TrapKind::NullDelegateTarget
            | TrapKind::Cast(_)
            | TrapKind::UnboxPrimitive(_)
            | TrapKind::CastClass(_)
            | TrapKind::CastClassChain(_)
            | TrapKind::CastArray(_)
            | TrapKind::CastInterface(..)
            | TrapKind::Overflow(_)
            | TrapKind::ConvOverflow { .. } => true,
            TrapKind::BoundsThenArrayStore | TrapKind::BoundsThenArrayAddress(_) => true,
            TrapKind::Bounds
            | TrapKind::RectangularBounds { .. }
            | TrapKind::NullRef
            | TrapKind::IntegerDivide { .. } => false,
        }
    }
}

/// Which checked arithmetic an [`TrapKind::Overflow`] guards, selecting the overflow test.
#[derive(Clone, Copy)]
enum OverflowKind {
    AddSigned,
    AddUnsigned,
    SubSigned,
    SubUnsigned,
    MulSigned,
    MulUnsigned,
}

/// Above this many accepted handles (the cast target plus its in-program subtypes), a `castclass` to an
/// in-program base switches from per-subtype TypeDesc compares to the base-pointer chain scan. A narrow
/// base stays on compares -- cheaper than the runtime walk, and needs no emitted base-pointer chain.
const CAST_CHAIN_THRESHOLD: usize = 4;

/// The rank of the rectangular array whose `Get`, `Set` or `Address` a call names, with the element type a
/// `Set` stores, or `None` for any other operand -- a constructor too, which indexes nothing.
fn rectangular_access(resolver: &dyn CallResolver, operand: &Operand) -> Option<(usize, Option<MirType>)> {
    match resolver.array_2d_op(operand) {
        Some(Array2DOp::Get { .. } | Array2DOp::Address { .. }) => Some((2, None)),
        Some(Array2DOp::Set { element_type, .. }) => Some((2, Some(element_type))),
        Some(Array2DOp::New { .. }) => None,
        None => match resolver.array_md_op(operand)? {
            ArrayMDOp::Get { rank, .. } | ArrayMDOp::Address { rank, .. } => Some((rank, None)),
            ArrayMDOp::Set {
                element_type, rank, ..
            } => Some((rank, Some(element_type))),
            ArrayMDOp::New { .. } => None,
        },
    }
}

/// The trap a block's FIRST instruction needs, or `None` if it is not a trap-leader: a bounds check
/// for an array access, or a null check for a field access (`ldfld`/`stfld`) whose field is declared
/// on a REFERENCE type (so its object can be null). The reference-type gate is the same one
/// `discover_blocks` applies when it makes the leader, so the two agree. `top_of_stack` is the type on
/// top of the evaluation stack as the instruction runs: a divide is a trap only when that divisor is an
/// integer, which `discover_blocks` decides by the same predicate.
/// Whether `code[i]` LEADS an `array.GetLength(<constant>)` read -- a constant dimension push
/// immediately followed by the call.
///
/// THE LEADER IS THE CONSTANT AND NOT THE CALL, WHICH IS THE WHOLE POINT. The lowering needs the
/// dimension as a compile-time constant: it reads the length from `[array + dim*4]`, and it finds the
/// value by looking back through the instructions this block has already emitted. Splitting the block
/// AT the call leaves the constant behind in the predecessor, where that search cannot see it, and the
/// build then refuses the very program it was trying to fix, as `Unsupported(Callvirt)`. Leading with
/// the constant puts it inside the trap block, so it is re-emitted there, the search finds it, and the
/// predecessor hands over ONE operand: the array, which is the only thing the null check needs.
///
/// ONE PREDICATE FOR THREE GATES. `discover_blocks` makes the leader, [`trap_kind_at`] names the check
/// and [`trap_operand_types`] declares its operands; all three have to agree, and where they did not
/// the result was not a missing check but a PANIC (a trap block built with no operands while the check
/// reads `operands[0]`). So the question is asked in one place.
fn array_length_leader(code: &[Instruction], i: usize, resolver: &dyn CallResolver) -> bool {
    code.get(i)
        .is_some_and(|inst| control_flow::pushes_i4_constant(inst.opcode))
        && code.get(i + 1).is_some_and(|next| {
            matches!(next.opcode, Opcode::Call | Opcode::Callvirt)
                && resolver.array_length_read(&next.operand)
        })
}

fn unresolved_call(resolver: &dyn CallResolver, operand: &Operand) -> CilError {
    resolver.call_name(operand).map_or(CilError::UnresolvedCall, CilError::UnresolvedCallTo)
}

/// What the `call` or `callvirt` at `inst` calls.
fn called(resolver: &dyn CallResolver, inst: &Instruction) -> Option<CallInfo> {
    resolver
        .resolve(&inst.operand)
        .or_else(|| if inst.opcode == Opcode::Call { resolver.resolve_exact(&inst.operand) } else { None })
}

/// Returns the operand count down to the receiver of a virtual call or method lookup.
/// Both instructions raise NullReferenceException for a null receiver
/// (ECMA-335 6th ed III.4.2 and III.4.18).
///
/// Constrained value-type calls receive a managed pointer. Delegate invocations,
/// rectangular array accesses and array length reads perform their own checks.
/// A fresh object or string literal can serve directly as the sole operand.
fn null_receiver_operands(
    code: &[Instruction],
    i: usize,
    resolver: &dyn CallResolver,
) -> Option<usize> {
    let inst = code.get(i)?;
    if inst.opcode == Opcode::Ldvirtftn {
        return Some(1);
    }
    if inst.opcode != Opcode::Callvirt {
        return None;
    }
    let previous = i.checked_sub(1).and_then(|p| code.get(p)).map(|p| p.opcode);
    if (previous == Some(Opcode::Constrained)
        && constrained_reference_operands(code, i, resolver).is_none())
        || resolver.delegate_invoke_args(&inst.operand).is_some()
        || rectangular_access(resolver, &inst.operand).is_some()
        || resolver.array_length_read(&inst.operand)
    {
        return None;
    }
    let info = resolver.resolve(&inst.operand)?;
    if !info.has_this || info.args == 0 {
        return None;
    }
    if info.args == 1 && matches!(previous, Some(Opcode::Newobj | Opcode::Ldstr)) {
        return None;
    }
    Some(info.args)
}

/// How many values a `callvirt` at `code[i]` takes, its receiver included, when a `constrained.` prefix
/// names a REFERENCE type: the receiver is then a reference to the object the call is made on
/// ([`dereference_constrained_receiver`]). `None` for any other instruction.
///
/// [`CallResolver::box_is_noop`] judges the type, as it does where the call decides it has an object to
/// call on and nothing to box, so the two cannot disagree about one.
fn constrained_reference_operands(
    code: &[Instruction],
    i: usize,
    resolver: &dyn CallResolver,
) -> Option<usize> {
    let inst = code.get(i)?;
    let prefix = code.get(i.checked_sub(1)?)?;
    if inst.opcode != Opcode::Callvirt
        || prefix.opcode != Opcode::Constrained
        || !resolver.box_is_noop(&prefix.operand)
    {
        return None;
    }
    let info = resolver
        .constrained_call(&prefix.operand, &inst.operand)
        .or_else(|| resolver.resolve(&inst.operand))?;
    (info.has_this && info.args > 0).then_some(info.args)
}

/// Whether the address of an argument of a reference type that `code[at]` takes goes no further than the `constrained.` call
/// in the same block that it is the receiver of. That call is made on the object which the argument names (ECMA-335 6th ed
/// III.2.1), so nothing needs the argument to be in memory. Generic code calls every method of a type parameter so.
///
/// `end` is where the block ends.
fn only_receives_a_call(code: &[Instruction], at: usize, end: usize, resolver: &dyn CallResolver) -> bool {
    let mut above = 0usize;
    for (offset, inst) in code[at + 1..end].iter().enumerate() {
        if constrained_reference_operands(code, at + 1 + offset, resolver) == Some(above + 1) {
            return true;
        }
        let transition = match inst.opcode {
            Opcode::Ldarga | Opcode::LdargaS | Opcode::Ldloca | Opcode::LdlocaS => None,
            Opcode::Call | Opcode::Callvirt => {
                called(resolver, inst).map(|info| (info.args, usize::from(info.has_result)))
            }
            Opcode::Newobj => called(resolver, inst).map(|info| (info.args - usize::from(info.has_this), 1)),
            Opcode::Dup => Some((1, 2)),
            opcode => pending_operand_reads(opcode).map(|taken| (taken, usize::from(leaves_a_value(opcode)))),
        };
        let Some((rest, left)) = transition.and_then(|(taken, left)| Some((above.checked_sub(taken)?, left))) else {
            return false;
        };
        above = rest + left;
    }
    false
}

/// Whether an instruction that no signature describes leaves a value on the evaluation stack (ECMA-335 6th ed III.1.3, Stack
/// transition diagram). The answer means nothing for an instruction that ends a block.
fn leaves_a_value(opcode: Opcode) -> bool {
    use Opcode::*;
    !matches!(
        opcode,
        Nop | Break | Pop | Constrained | Readonly | Tail | Unaligned | Volatile | Stloc0 | Stloc1 | Stloc2 | Stloc3 | StlocS
            | Stloc | StargS | Starg | Stfld | Stsfld | Stobj | Cpobj | Initobj | Cpblk | Initblk | StindRef | StindI1 | StindI2
            | StindI4 | StindI8 | StindI | StindR4 | StindR8 | StelemI | StelemI1 | StelemI2 | StelemI4 | StelemI8 | StelemR4
            | StelemR8 | StelemRef | Stelem
    )
}

/// Puts the OBJECT a `constrained.` call at a reference type is made on where its receiver sits, in
/// place of the managed pointer CIL passes, and returns it. ECMA-335 III.2.1: when `thisType` is a
/// reference type, the pointer is dereferenced and the object passed as `this` -- which is also what
/// makes a null one raise NullReferenceException, as any `callvirt` on null does.
///
/// The receiver is the deepest of the call's `operands` values, read the way
/// [`box_constrained_receiver`] reads a value type's: a recorded `ldloca`/`ldarga` is its base at its
/// offset -- a reference local's or argument's own value at offset 0, a field of a struct local past
/// that -- and an address on the stack (an `ldflda`, an `ldelema`, an address-taken local's cell) is
/// read at zero. A record that is not the receiver is put where the call itself would put it
/// ([`take_recorded_operand`]).
#[allow(clippy::too_many_arguments)]
fn dereference_constrained_receiver(
    operands: usize,
    last_local_addr: &mut Option<PendingAddr>,
    stack: &mut Vec<ValueId>,
    locals: &mut [Option<ValueId>],
    local_types: &[MirType],
    args: &[ValueId],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<ValueId, CilError> {
    if let Some(held) = take_recorded_operand(
        last_local_addr,
        operands,
        true,
        stack,
        locals,
        local_types,
        args,
        value_types,
        insts,
    )? {
        let base = match held.source {
            AddrOf::Arg(n) if args.get(n).and_then(|arg| value_types.get(arg.index())) == Some(&MirType::ObjectRef) => args[n],
            source => addr_base(source, locals, local_types, args, value_types, insts)?,
        };
        let object =
            if held.offset == 0 && value_types.get(base.index()) == Some(&MirType::ObjectRef) {
                base
            } else {
                let loaded = new_value(value_types, MirType::ObjectRef);
                insts.push((
                    loaded,
                    Inst::FieldLoad {
                        base,
                        offset: held.offset,
                    },
                ));
                loaded
            };
        stack.insert(held.depth.min(stack.len()), object);
        return Ok(object);
    }
    let at = stack
        .len()
        .checked_sub(operands)
        .ok_or(CilError::StackUnderflow)?;
    let address = stack[at];
    if value_types.get(address.index()) == Some(&MirType::ObjectRef) {
        return Ok(address);
    }
    let object = new_value(value_types, MirType::ObjectRef);
    insts.push((
        object,
        Inst::FieldLoad {
            base: address,
            offset: 0,
        },
    ));
    stack[at] = object;
    Ok(object)
}

/// The check a `castclass` to `operand` makes, or `None` where this lowering has none to make.
///
/// A TYPE PARAMETER is closed first ([`CallResolver::closed_cast_target`]), and the questions below
/// are then asked of what it closed to. Asked of `!0` itself, every one of them declined -- it names
/// no type -- so `castclass !0` and `unbox.any !0` at a reference instantiation passed any object
/// at all, and a `Box<string>`'s `(T)o` returned a boxed `int` as a string.
fn castclass_check(resolver: &dyn CallResolver, operand: &Operand) -> Option<TrapKind> {
    match resolver.closed_cast_target(operand) {
        Some(ClosedCastTarget::Token(named)) => {
            return castclass_check_named(resolver, &Operand::Token(named));
        }
        Some(ClosedCastTarget::Exactly(handles)) => return Some(TrapKind::CastClass(handles)),
        Some(ClosedCastTarget::Chain(target)) => return Some(TrapKind::CastClassChain(target)),
        Some(ClosedCastTarget::Interface(tag)) => return Some(TrapKind::CastInterface(tag, None)),
        Some(ClosedCastTarget::Anything) => return None,
        None => {}
    }
    castclass_check_named(resolver, operand)
}

/// [`castclass_check`] for an operand that names its type.
fn castclass_check_named(resolver: &dyn CallResolver, operand: &Operand) -> Option<TrapKind> {
    if let Some(test) = resolver.array_cast_test(operand) {
        return Some(TrapKind::CastArray(test));
    }
    if let Some(tag) = resolver.cast_interface_tag(operand) {
        return Some(TrapKind::CastInterface(tag, resolver.vector_interface_test(operand)));
    }
    if let Some(target) = resolver.constructed_cast_chain(operand) {
        return Some(TrapKind::CastClassChain(target));
    }
    let handles = resolver.cast_subtype_handles(operand);
    if let Some(target) = resolver.cast_target_chain(operand) {
        if crate::resolver::reference_handle_parts(target).is_some()
            || resolver.cast_target_may_be_extended_elsewhere(operand)
            || handles.len() > CAST_CHAIN_THRESHOLD
        {
            return Some(TrapKind::CastClassChain(target));
        }
    }
    (!handles.is_empty()).then_some(TrapKind::CastClass(handles))
}

fn trap_kind_at(
    code: &[Instruction],
    index: usize,
    top_of_stack: MirType,
    resolver: &dyn CallResolver,
) -> Option<TrapKind> {
    let Some(inst) = code.get(index) else {
        return None;
    };
    if array_length_leader(code, index, resolver) {
        return Some(TrapKind::NullRef);
    }
    let opcode = inst.opcode;
    if matches!(opcode, Opcode::Unbox | Opcode::UnboxAny | Opcode::Castclass)
        && let Ok(Some(nullable)) = resolver.nullable_layout(&inst.operand)
    {
        // Both casts and nullable unboxing accept null and a box of exactly T
        // (ECMA-335 6th ed III.4.3, III.4.32 and III.4.33).
        return Some(TrapKind::CastClass(vec![nullable.boxed.handle]));
    }
    if control_flow::is_may_trap_access(opcode) {
        return Some(control_flow::array_type_check(code, index, &|op| {
            resolver.type_operand_mir(op) == Some(MirType::ObjectRef)
        }).unwrap_or(TrapKind::Bounds));
    }
    if matches!(opcode, Opcode::Call | Opcode::Callvirt) {
        if let Some((rank, _)) = rectangular_access(resolver, &inst.operand) {
            return Some(TrapKind::RectangularBounds { rank });
        }
    }
    if (control_flow::is_field_access(opcode) && resolver.field_on_reference_type(&inst.operand))
        || opcode == Opcode::Ldlen
    {
        return Some(TrapKind::NullRef);
    }
    if opcode == Opcode::UnboxAny && resolver.unbox_is_castclass(&inst.operand) {
        return castclass_check(resolver, &inst.operand);
    }
    if matches!(opcode, Opcode::Unbox | Opcode::UnboxAny) {
        if let Some(kind) = resolver.linked_unbox_kind(&inst.operand) {
            return Some(TrapKind::UnboxPrimitive(kind));
        }
        let accepted = resolver.unbox_accepted_handles(&inst.operand);
        if !accepted.is_empty() {
            return Some(TrapKind::Cast(accepted));
        }
    }
    if opcode == Opcode::Castclass {
        if let Some(check) = castclass_check(resolver, &inst.operand) {
            return Some(check);
        }
    }
    if control_flow::is_integer_divide(opcode, top_of_stack) {
        return Some(TrapKind::IntegerDivide {
            signed: matches!(opcode, Opcode::Div | Opcode::Rem),
        });
    }
    let overflow = match opcode {
        Opcode::AddOvf => Some(OverflowKind::AddSigned),
        Opcode::AddOvfUn => Some(OverflowKind::AddUnsigned),
        Opcode::SubOvf => Some(OverflowKind::SubSigned),
        Opcode::SubOvfUn => Some(OverflowKind::SubUnsigned),
        Opcode::MulOvf => Some(OverflowKind::MulSigned),
        Opcode::MulOvfUn => Some(OverflowKind::MulUnsigned),
        _ => None,
    };
    if let Some(kind) = overflow {
        return Some(TrapKind::Overflow(kind));
    }
    if let Some((lo, hi, unsigned_source)) = control_flow::checked_range(opcode) {
        return Some(TrapKind::ConvOverflow {
            lo,
            hi,
            unsigned_source,
        });
    }
    None
}

/// Per-instruction type of the top eval-stack slot just before that instruction, by a linear sim.
/// Block discovery and the trap analysis run before any value flows, so they cannot read the real
/// types; this re-derives the width (i32 or i64, and the floats) so that an integer divide, which can
/// trap, is told from a float one, which cannot, and so a may-trap access's operands are declared at
/// their width.
///
/// SAFE BY DESIGN: every produced slot defaults to NARROW; only the specific i64 PRODUCERS push WIDE
/// (ldc.i8, conv.i8/u8(.ovf), an i64 local/arg/field, ldelem.i8, an i64 binary result or call return),
/// and any opcode NOT modeled CLEARS the stack. So an i32 operand is never falsely widened; at worst a
/// 64-bit operand reached through an unmodeled op reads narrow. The deeper stack may drift, but a
/// checked op's operands are pushed immediately before it, so the recorded TOP is correct.
fn eval_stack_widths(
    code: &[Instruction],
    arg_types: &[MirType],
    local_types: &[MirType],
    resolver: &dyn CallResolver,
) -> Vec<MirType> {
    let slot = |t: Option<MirType>| match t {
        Some(MirType::I64) => MirType::I64,
        Some(MirType::F32) => MirType::F32,
        Some(MirType::F64) => MirType::F64,
        _ => MirType::I32,
    };
    let mut stack: Vec<MirType> = Vec::new();
    let mut widths = alloc::vec![MirType::I32; code.len()];
    for (i, inst) in code.iter().enumerate() {
        widths[i] = stack.last().copied().unwrap_or(MirType::I32);
        match inst.opcode {
            Opcode::LdcI8 => stack.push(MirType::I64),
            Opcode::LdcR4 => stack.push(MirType::F32),
            Opcode::LdcR8 => stack.push(MirType::F64),
            Opcode::LdcI4M1
            | Opcode::LdcI40
            | Opcode::LdcI41
            | Opcode::LdcI42
            | Opcode::LdcI43
            | Opcode::LdcI44
            | Opcode::LdcI45
            | Opcode::LdcI46
            | Opcode::LdcI47
            | Opcode::LdcI48
            | Opcode::LdcI4S
            | Opcode::LdcI4
            | Opcode::Ldstr
            | Opcode::Ldnull => stack.push(MirType::I32),
            Opcode::Ldarg0 => stack.push(slot(arg_types.first().copied())),
            Opcode::Ldarg1 => stack.push(slot(arg_types.get(1).copied())),
            Opcode::Ldarg2 => stack.push(slot(arg_types.get(2).copied())),
            Opcode::Ldarg3 => stack.push(slot(arg_types.get(3).copied())),
            Opcode::LdargS | Opcode::Ldarg => {
                let n = match inst.operand {
                    Operand::Variable(n) => n as usize,
                    _ => 0,
                };
                stack.push(slot(arg_types.get(n).copied()));
            }
            Opcode::Ldloc0 => stack.push(slot(local_types.first().copied())),
            Opcode::Ldloc1 => stack.push(slot(local_types.get(1).copied())),
            Opcode::Ldloc2 => stack.push(slot(local_types.get(2).copied())),
            Opcode::Ldloc3 => stack.push(slot(local_types.get(3).copied())),
            Opcode::LdlocS | Opcode::Ldloc => {
                let n = match inst.operand {
                    Operand::Variable(n) => n as usize,
                    _ => 0,
                };
                stack.push(slot(local_types.get(n).copied()));
            }
            Opcode::Ldsfld => stack.push(slot(resolver.field_type(&inst.operand))),
            Opcode::Ldsflda => stack.push(MirType::I32),
            Opcode::Ldfld => {
                stack.pop();
                stack.push(slot(resolver.field_type(&inst.operand)));
            }
            Opcode::LdindI8 => {
                stack.pop();
                stack.push(MirType::I64);
            }
            Opcode::LdindR4 => {
                stack.pop();
                stack.push(MirType::F32);
            }
            Opcode::LdindR8 => {
                stack.pop();
                stack.push(MirType::F64);
            }
            Opcode::LdindI1
            | Opcode::LdindU1
            | Opcode::LdindI2
            | Opcode::LdindU2
            | Opcode::LdindI4
            | Opcode::LdindU4
            | Opcode::LdindI
            | Opcode::LdindRef => {
                stack.pop();
                stack.push(MirType::I32);
            }
            Opcode::UnboxAny => {
                stack.pop();
                stack.push(slot(resolver.type_operand_mir(&inst.operand)));
            }
            Opcode::Ckfinite => {}
            Opcode::LdelemI8 => {
                stack.pop();
                stack.pop();
                stack.push(MirType::I64);
            }
            Opcode::LdelemR8 => {
                stack.pop();
                stack.pop();
                stack.push(MirType::F64);
            }
            Opcode::LdelemR4 => {
                stack.pop();
                stack.pop();
                stack.push(MirType::F32);
            }
            Opcode::LdelemI1
            | Opcode::LdelemU1
            | Opcode::LdelemI2
            | Opcode::LdelemU2
            | Opcode::LdelemI4
            | Opcode::LdelemU4
            | Opcode::LdelemI
            | Opcode::LdelemRef
            | Opcode::Ldelema => {
                stack.pop();
                stack.pop();
                stack.push(MirType::I32);
            }
            Opcode::Ldobj => {
                stack.pop();
                stack.push(slot(resolver.type_operand_mir(&inst.operand)));
            }
            Opcode::Ldelem => {
                stack.pop();
                stack.pop();
                stack.push(slot(resolver.type_operand_mir(&inst.operand)));
            }
            Opcode::Stobj | Opcode::Cpobj => {
                stack.pop();
                stack.pop();
            }
            Opcode::Stelem => {
                stack.pop();
                stack.pop();
                stack.pop();
            }
            Opcode::ConvI8
            | Opcode::ConvU8
            | Opcode::ConvOvfI8
            | Opcode::ConvOvfU8
            | Opcode::ConvOvfI8Un
            | Opcode::ConvOvfU8Un => {
                stack.pop();
                stack.push(MirType::I64);
            }
            Opcode::ConvR8 | Opcode::ConvRUn => {
                stack.pop();
                stack.push(MirType::F64);
            }
            Opcode::ConvR4 => {
                stack.pop();
                stack.push(MirType::F32);
            }
            Opcode::ConvI1
            | Opcode::ConvU1
            | Opcode::ConvI2
            | Opcode::ConvU2
            | Opcode::ConvI4
            | Opcode::ConvU4
            | Opcode::ConvOvfI1
            | Opcode::ConvOvfU1
            | Opcode::ConvOvfI2
            | Opcode::ConvOvfU2
            | Opcode::ConvOvfI4
            | Opcode::ConvOvfU4
            | Opcode::ConvOvfI1Un
            | Opcode::ConvOvfU1Un
            | Opcode::ConvOvfI2Un
            | Opcode::ConvOvfU2Un
            | Opcode::ConvOvfI4Un
            | Opcode::ConvOvfU4Un
            | Opcode::ConvI
            | Opcode::ConvU
            | Opcode::ConvOvfI
            | Opcode::ConvOvfU
            | Opcode::ConvOvfIUn
            | Opcode::ConvOvfUUn => {
                stack.pop();
                stack.push(MirType::I32);
            }
            Opcode::Add
            | Opcode::AddOvf
            | Opcode::AddOvfUn
            | Opcode::Sub
            | Opcode::SubOvf
            | Opcode::SubOvfUn
            | Opcode::Mul
            | Opcode::MulOvf
            | Opcode::MulOvfUn
            | Opcode::And
            | Opcode::Or
            | Opcode::Xor
            | Opcode::Div
            | Opcode::DivUn
            | Opcode::Rem
            | Opcode::RemUn => {
                let w = stack.pop().unwrap_or(MirType::I32);
                stack.pop();
                stack.push(w);
            }
            Opcode::Shl | Opcode::Shr | Opcode::ShrUn => {
                stack.pop();
                let w = stack.pop().unwrap_or(MirType::I32);
                stack.push(w);
            }
            Opcode::Neg | Opcode::Not => {
                let w = stack.pop().unwrap_or(MirType::I32);
                stack.push(w);
            }
            Opcode::Ceq | Opcode::Cgt | Opcode::CgtUn | Opcode::Clt | Opcode::CltUn => {
                stack.pop();
                stack.pop();
                stack.push(MirType::I32);
            }
            Opcode::Dup => stack.push(stack.last().copied().unwrap_or(MirType::I32)),
            Opcode::Pop => {
                stack.pop();
            }
            Opcode::Ldftn => stack.push(MirType::I32),
            Opcode::Calli => match resolver.static_calli_signature(&inst.operand) {
                Some((args, result)) => {
                    stack.truncate(stack.len().saturating_sub(args + 1));
                    stack.extend(result);
                }
                None => stack.clear(),
            },
            Opcode::Call | Opcode::Callvirt => match called(resolver, inst) {
                Some(info) => {
                    for _ in 0..info.args {
                        stack.pop();
                    }
                    if info.has_result {
                        stack.push(slot(info.result_type));
                    }
                }
                None => stack.clear(),
            },
            Opcode::Localloc => {
                stack.pop();
                stack.push(MirType::I32);
            }
            Opcode::Nop => {}
            _ => stack.clear(),
        }
    }
    widths
}

/// The operands a may-trap access takes off the stack, which the check leading its block reads:
/// `[array, index]` for an array load, `[array, index, value]` for an array store (the value's width
/// follows the element -- `i8` -> I64, `ref` -> O, else I32), `[object]` for a field load,
/// `[object, value]` for a field store (the value typed by the field). Empty for a non-access opcode.
///
/// The types are declared from the width model rather than read from the values: the check takes as
/// many values as there are types, and an operand declared `I32` that arrives as a pointer is
/// reinterpreted to that one word.
fn trap_operand_types(
    code: &[Instruction],
    index: usize,
    slot: MirType,
    resolver: &dyn CallResolver,
) -> Vec<MirType> {
    let Some(inst) = code.get(index) else {
        return Vec::new();
    };
    if array_length_leader(code, index, resolver) {
        return vec![MirType::ObjectRef];
    }
    let opcode = inst.opcode;
    if matches!(
        opcode,
        Opcode::Ldfld
            | Opcode::Ldflda
            | Opcode::Ldlen
            | Opcode::Unbox
            | Opcode::UnboxAny
            | Opcode::Castclass
    ) {
        return vec![MirType::ObjectRef];
    }
    if opcode == Opcode::Stfld {
        let value = resolver.field_type(&inst.operand).unwrap_or(MirType::I32);
        return vec![MirType::ObjectRef, value];
    }
    if control_flow::is_may_trap_load(opcode) {
        return vec![MirType::ObjectRef, MirType::I32];
    }
    if matches!(opcode, Opcode::Call | Opcode::Callvirt) {
        if let Some((rank, stored)) = rectangular_access(resolver, &inst.operand) {
            let mut types = vec![MirType::ObjectRef];
            types.extend(core::iter::repeat_n(MirType::I32, rank));
            types.extend(stored);
            return types;
        }
    }
    if control_flow::checked_range(opcode).is_some() {
        return vec![slot];
    }
    if matches!(
        opcode,
        Opcode::Div
            | Opcode::DivUn
            | Opcode::Rem
            | Opcode::RemUn
            | Opcode::AddOvf
            | Opcode::AddOvfUn
            | Opcode::SubOvf
            | Opcode::SubOvfUn
            | Opcode::MulOvf
            | Opcode::MulOvfUn
    ) {
        let w = if slot == MirType::I64 {
            MirType::I64
        } else {
            MirType::I32
        };
        return vec![w, w];
    }
    let value = match opcode {
        Opcode::StelemI8 => MirType::I64,
        Opcode::StelemR8 => MirType::F64,
        Opcode::StelemR4 => MirType::F32,
        Opcode::StelemI => MirType::NativeInt,
        Opcode::StelemRef => MirType::ObjectRef,
        Opcode::StelemI1 | Opcode::StelemI2 | Opcode::StelemI4 => MirType::I32,
        Opcode::Stelem => resolver
            .type_operand_mir(&inst.operand)
            .unwrap_or(MirType::I32),
        _ => return Vec::new(),
    };
    vec![MirType::ObjectRef, MirType::I32, value]
}

/// Tests a 64-bit product against the range required by ECMA-335 6th ed III.3.49.
/// Dividing the largest permitted magnitude by one operand bounds the other operand
/// without first forming a product that could wrap.
fn wide_multiply_overflows(
    a: ValueId,
    b: ValueId,
    signed: bool,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let mut emit = |ty, inst| {
        let id = new_value(value_types, ty);
        insts.push((id, inst));
        id
    };
    let wide = MirType::I64;
    let constant = |value| Inst::ConstInt { ty: wide, value };
    let binary = |op, lhs, rhs| Inst::Binary { op, lhs, rhs };
    let (lhs, rhs, limit) = if signed {
        let count = emit(MirType::I32, Inst::ConstInt { ty: MirType::I32, value: 63 });
        let mut magnitude = |value| {
            let sign = emit(wide, binary(BinOp::ShrSigned, value, count));
            let flipped = emit(wide, binary(BinOp::Xor, value, sign));
            (emit(wide, binary(BinOp::Sub, flipped, sign)), sign)
        };
        let (lhs, lhs_sign) = magnitude(a);
        let (rhs, rhs_sign) = magnitude(b);
        // A negative product can have magnitude 2^63. A positive product can reach 2^63 - 1.
        let sign = emit(wide, binary(BinOp::Xor, lhs_sign, rhs_sign));
        let positive_limit = emit(wide, constant(i64::MAX));
        (lhs, rhs, emit(wide, binary(BinOp::Sub, positive_limit, sign)))
    } else {
        (a, b, emit(wide, constant(-1)))
    };
    // When rhs is zero the product fits. Using one as the divisor then admits every lhs.
    let zero = emit(wide, constant(0));
    let is_zero = emit(MirType::I32, Inst::Compare { op: CmpOp::Eq, lhs: rhs, rhs: zero });
    let adjustment = emit(wide, Inst::Widen { value: is_zero, signed: false });
    let divisor = emit(wide, binary(BinOp::Add, rhs, adjustment));
    let largest_lhs = emit(wide, binary(BinOp::DivUnsigned, limit, divisor));
    emit(MirType::I32, Inst::Compare { op: CmpOp::UnsignedGt, lhs, rhs: largest_lhs })
}

/// Emits a condition that is true when a checked integer operation overflows.
fn emit_overflow_check(
    kind: OverflowKind,
    a: ValueId,
    b: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<ValueId, CilError> {
    let bin = |op: BinOp,
               lhs: ValueId,
               rhs: ValueId,
               vts: &mut Vec<MirType>,
               is: &mut Vec<(ValueId, Inst)>| {
        let ty = vts[lhs.index()];
        let v = new_value(vts, ty);
        is.push((v, Inst::Binary { op, lhs, rhs }));
        v
    };
    let cmp = |op: CmpOp, lhs, rhs, vts: &mut Vec<MirType>, is: &mut Vec<(ValueId, Inst)>| {
        let v = new_value(vts, MirType::I32);
        is.push((v, Inst::Compare { op, lhs, rhs }));
        v
    };
    let neg = |value: ValueId, vts: &mut Vec<MirType>, is: &mut Vec<(ValueId, Inst)>| {
        let ty = vts[value.index()];
        let zero = new_value(vts, ty);
        is.push((zero, Inst::ConstInt { ty, value: 0 }));
        cmp_value(CmpOp::SignedLt, value, zero, vts, is)
    };
    if matches!(kind, OverflowKind::MulSigned | OverflowKind::MulUnsigned) {
        let signed = matches!(kind, OverflowKind::MulSigned);
        match value_types[a.index()] {
            MirType::I64 => return Ok(wide_multiply_overflows(a, b, signed, value_types, insts)),
            MirType::I32 => {}
            _ => return Err(CilError::Unsupported(if signed { Opcode::MulOvf } else { Opcode::MulOvfUn })),
        }
    }
    Ok(match kind {
        OverflowKind::AddUnsigned => {
            let sum = bin(BinOp::Add, a, b, value_types, insts);
            cmp(CmpOp::UnsignedLt, sum, a, value_types, insts)
        }
        OverflowKind::SubUnsigned => cmp(CmpOp::UnsignedLt, a, b, value_types, insts),
        OverflowKind::AddSigned => {
            let sum = bin(BinOp::Add, a, b, value_types, insts);
            let ax = bin(BinOp::Xor, a, sum, value_types, insts);
            let bx = bin(BinOp::Xor, b, sum, value_types, insts);
            let and = bin(BinOp::And, ax, bx, value_types, insts);
            neg(and, value_types, insts)
        }
        OverflowKind::SubSigned => {
            let diff = bin(BinOp::Sub, a, b, value_types, insts);
            let ab = bin(BinOp::Xor, a, b, value_types, insts);
            let ad = bin(BinOp::Xor, a, diff, value_types, insts);
            let and = bin(BinOp::And, ab, ad, value_types, insts);
            neg(and, value_types, insts)
        }
        OverflowKind::MulSigned => {
            let a64 = new_value(value_types, MirType::I64);
            insts.push((
                a64,
                Inst::Widen {
                    value: a,
                    signed: true,
                },
            ));
            let b64 = new_value(value_types, MirType::I64);
            insts.push((
                b64,
                Inst::Widen {
                    value: b,
                    signed: true,
                },
            ));
            let prod = new_value(value_types, MirType::I64);
            insts.push((
                prod,
                Inst::Binary {
                    op: BinOp::Mul,
                    lhs: a64,
                    rhs: b64,
                },
            ));
            let min = new_value(value_types, MirType::I64);
            insts.push((
                min,
                Inst::ConstInt {
                    ty: MirType::I64,
                    value: i32::MIN as i64,
                },
            ));
            let max = new_value(value_types, MirType::I64);
            insts.push((
                max,
                Inst::ConstInt {
                    ty: MirType::I64,
                    value: i32::MAX as i64,
                },
            ));
            let below = cmp(CmpOp::SignedLt, prod, min, value_types, insts);
            let above = cmp(CmpOp::SignedGt, prod, max, value_types, insts);
            bin(BinOp::Or, below, above, value_types, insts)
        }
        OverflowKind::MulUnsigned => {
            let a64 = new_value(value_types, MirType::I64);
            insts.push((
                a64,
                Inst::Widen {
                    value: a,
                    signed: false,
                },
            ));
            let b64 = new_value(value_types, MirType::I64);
            insts.push((
                b64,
                Inst::Widen {
                    value: b,
                    signed: false,
                },
            ));
            let prod = new_value(value_types, MirType::I64);
            insts.push((
                prod,
                Inst::Binary {
                    op: BinOp::Mul,
                    lhs: a64,
                    rhs: b64,
                },
            ));
            let max = new_value(value_types, MirType::I64);
            insts.push((
                max,
                Inst::ConstInt {
                    ty: MirType::I64,
                    value: u32::MAX as i64,
                },
            ));
            cmp(CmpOp::UnsignedGt, prod, max, value_types, insts)
        }
    })
}

/// The overflow test for a checked conversion FROM A FLOAT. ECMA-335 truncates the value toward zero
/// BEFORE it tests the range, so the conversion fits exactly when `lo - 1 < value < hi + 1`:
/// `checked((int)2147483647.5)` is 2147483647. The test asks the NEGATION of that, which is also true
/// for NaN, because both ordered comparisons are false for it. A `hi` of `None` is the `u64` target,
/// whose `hi + 1` is 2^64. Returns the condition and the exception it raises, matching the integer
/// arm's shape.
///
/// Each bound is laid in the source float type. Where `lo - 1` (or `hi + 1`) is exactly representable
/// there, the compare excludes it. Where it is not, the float spacing at that magnitude is wider than
/// 1, so no float lies between it and `lo` (or `hi`), and the compare includes `lo` (or `hi`) instead
/// -- which is how a `long` from a `double` becomes `-2^63 <= value < 2^63`. A bound neither form can
/// spell exactly is refused rather than rounded, because rounding it outward admits exactly the values
/// the check exists to reject.
fn emit_float_conv_overflow(
    ty: MirType,
    value: ValueId,
    lo: i64,
    hi: Option<i64>,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<(ValueId, &'static str), CilError> {
    let exact_bits = |bound: i128| -> Option<i64> {
        if ty == MirType::F32 {
            let f = bound as f32;
            (f as i128 == bound).then(|| i64::from(f.to_bits()))
        } else {
            let f = bound as f64;
            (f as i128 == bound).then(|| f.to_bits() as i64)
        }
    };
    let side = |outside: i128, end: i128, excluding: CmpOp, including: CmpOp| {
        exact_bits(outside)
            .map(|bits| (excluding, bits))
            .or_else(|| exact_bits(end).map(|bits| (including, bits)))
            .ok_or(CilError::Unsupported(Opcode::ConvOvfI4))
    };
    let lo = i128::from(lo);
    let hi = hi.map_or(i128::from(u64::MAX), i128::from);
    let (lower_op, lower_bits) = side(lo - 1, lo, CmpOp::SignedGt, CmpOp::SignedGe)?;
    let (upper_op, upper_bits) = side(hi + 1, hi, CmpOp::SignedLt, CmpOp::SignedLe)?;
    let compare = |op: CmpOp, bits: i64, vts: &mut Vec<MirType>, is: &mut Vec<(ValueId, Inst)>| {
        let bound = new_value(vts, ty);
        is.push((bound, Inst::ConstInt { ty, value: bits }));
        cmp_value(op, value, bound, vts, is)
    };
    let above_lower = compare(lower_op, lower_bits, value_types, insts);
    let below_upper = compare(upper_op, upper_bits, value_types, insts);
    let in_range = new_value(value_types, MirType::I32);
    insts.push((
        in_range,
        Inst::Binary {
            op: BinOp::And,
            lhs: above_lower,
            rhs: below_upper,
        },
    ));
    let zero = new_value(value_types, MirType::I32);
    insts.push((
        zero,
        Inst::ConstInt {
            ty: MirType::I32,
            value: 0,
        },
    ));
    let ovf = cmp_value(CmpOp::Eq, in_range, zero, value_types, insts);
    Ok((ovf, "OverflowException"))
}

/// Pushes a `Compare` of `lhs`/`rhs` and returns its boolean value.
fn cmp_value(
    op: CmpOp,
    lhs: ValueId,
    rhs: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let v = new_value(value_types, MirType::I32);
    insts.push((v, Inst::Compare { op, lhs, rhs }));
    v
}

/// Both isinst and castclass use the same predicate. The array may come from
/// another assembly whose descriptors predate this particular interface view.
fn interface_match(
    tag: u32,
    vector: Option<&ArrayCastTest>,
    descriptor: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let present = new_value(value_types, MirType::I32);
    insts.push((present, Inst::InterfaceHasTag { descriptor, tag }));
    let Some(test) = vector else { return present };
    let array = array_cast_match(test, descriptor, value_types, insts);
    let matched = new_value(value_types, MirType::I32);
    insts.push((matched, Inst::Binary { op: BinOp::Or, lhs: present, rhs: array }));
    matched
}

/// The most header any backend lays before an array's elements: the length word, and the type
/// descriptor's word where the backend writes one itself.
const ARRAY_HEADER_BYTES_MAX: u32 = 8;

/// `length`, or the largest count whose byte size still fits 32 bits when `length` is larger --
/// the count an `AllocArray` of `element_size`-byte elements is given.
///
/// **EVERY BACKEND SIZES AN ARRAY AS `length * element_size + header` IN 32 BITS**, and a count past
/// this one wraps that product into a small request that fits. The allocator then hands back a few
/// bytes under a header claiming the whole length, and the unsigned bounds check passes every index
/// up to it, so safe code reads and writes outside the array. At or below this count no product
/// wraps, so an impossible array asks for more memory than any part has and stops at the exhausted
/// heap, as every other request that does not fit does.
///
/// Branch-free, because it sits on every `new T[n]`: `length - ((length - max) & mask)`, where `mask`
/// is all ones exactly when `length` is above `max`. The compare is unsigned, so a negative count is
/// clamped too should one ever arrive. One-byte elements need nothing: a count of at most
/// `i32::MAX` plus any header stays below 2^32.
fn sizable_length(
    length: ValueId,
    element_size: u32,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    if element_size <= 1 {
        return length;
    }
    clamp_array_count(length, (u32::MAX - ARRAY_HEADER_BYTES_MAX) / element_size, value_types, insts)
}

/// The largest element count whose payload and dimension words fit in the allocator's
/// 32-bit request, including space for the descriptor word.
pub(crate) fn max_rectangular_count(rank: usize, element_size: u32) -> u32 {
    (u32::MAX - 4 * (rank as u32 + 1)) / element_size.max(1)
}

pub(crate) fn clamp_array_count(
    length: ValueId,
    maximum: u32,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let max = new_value(value_types, MirType::I32);
    insts.push((
        max,
        Inst::ConstInt {
            ty: MirType::I32,
            value: i64::from(maximum),
        },
    ));
    let zero = new_value(value_types, MirType::I32);
    insts.push((
        zero,
        Inst::ConstInt {
            ty: MirType::I32,
            value: 0,
        },
    ));
    let above = cmp_value(CmpOp::UnsignedGt, length, max, value_types, insts);
    let mut binary = |op: BinOp, lhs: ValueId, rhs: ValueId| {
        let v = new_value(value_types, MirType::I32);
        insts.push((v, Inst::Binary { op, lhs, rhs }));
        v
    };
    let mask = binary(BinOp::Sub, zero, above);
    let excess = binary(BinOp::Sub, length, max);
    let cut = binary(BinOp::And, excess, mask);
    binary(BinOp::Sub, length, cut)
}

/// Weakens a checked reference cast's failure predicate so that NULL PASSES: `mismatch = unmatched AND
/// object_desc != 0`.
///
/// `castclass` on a null reference SUCCEEDS in .NET -- null is a legal value of every reference type --
/// while `isinst` on it answers false. The two share [`Inst::LoadTypeDesc`], which answers 0 for null,
/// so `isinst`'s compare cascade gets the right answer for free (0 matches no descriptor) and only the
/// CAST needs telling that "matched nothing" and "there was nothing to match" are different. Without
/// this a `(T)null` inside a `try` throws InvalidCastException on a cast .NET performs.
///
/// `zero` is the caller's existing 0 constant, reused rather than emitted twice.
fn null_passes_the_cast(
    insts: &mut Vec<(ValueId, Inst)>,
    value_types: &mut Vec<MirType>,
    object_desc: ValueId,
    zero: ValueId,
    unmatched: ValueId,
) -> ValueId {
    let described = new_value(value_types, MirType::I32);
    insts.push((
        described,
        Inst::Compare {
            op: CmpOp::Ne,
            lhs: object_desc,
            rhs: zero,
        },
    ));
    let mismatch = new_value(value_types, MirType::I32);
    insts.push((
        mismatch,
        Inst::Binary {
            op: BinOp::And,
            lhs: unmatched,
            rhs: described,
        },
    ));
    mismatch
}

/// Materializes nested array descriptors and returns the outermost component's address.
fn emit_array_components(
    mut component: Option<&(u32, ArrayElement)>,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Option<ValueId> {
    let mut outermost = None;
    while let Some((rank, layout)) = component {
        let desc = new_value(value_types, MirType::I32);
        outermost.get_or_insert(desc);
        let words = alloc::vec![
            crate::resolver::ARRAY_DESC_MARK | rank, layout.element_kind, 0, 0, 0,
            layout.element_cast_class,
        ];
        insts.push((desc, Inst::TypeDescLiteral {
            handle: layout.handle.0,
            words: words.into_boxed_slice(),
            vtable: Box::default(),
            element: layout.element.map(|h| h.0),
        }));
        component = layout.component.as_deref();
    }
    outermost
}

/// Builds the terminator for a block that flows into a may-trap access (the next block): the
/// synthesized runtime check. `operands` is what the block left on its stack -- `[array, index]` for
/// an array load, `[array, index, value]` for a store, `[object]` for a field load. By `kind` it
/// computes the failure condition -- an out-of-range array index (unsigned `index >= length`, so a
/// negative index traps too) or a null field base (`object == 0`) -- and on failure routes to the
/// enclosing handler exactly as `throw new <builtin>()` would: storing the type's tag and going to
/// the catch dispatch / finally / propagation via [`build_eh_throw`]. Otherwise control falls to the
/// access block through a landing carrying the locals plus the operands, so the access runs with the
/// check passed.
#[allow(clippy::too_many_arguments)]
/// The byte offset of `element_desc` in an ARRAY type descriptor -- the fifth word of
/// `[MARK|rank@0][element_kind@4][type_tag@8][base_ptr@12][element_desc@16]`, the layout
/// `resolver::string_descriptor_words` and the array-descriptor emitter both write.
///
/// It is 0 when the build had no descriptor to name for the element type, which is a real emitted
/// shape rather than a defect -- see the covariant-store check, which must not throw on it.
const ARRAY_ELEMENT_DESC_OFFSET: i32 = 16;

/// The byte offset of `element_cast_class` -- see [`crate::resolver::ARRAY_CAST_CLASS_OFFSET`], which
/// says what the word holds.
const ARRAY_CAST_CLASS_OFFSET: i32 = crate::resolver::ARRAY_CAST_CLASS_OFFSET as i32;

/// The byte offset of `element_kind` -- the SECOND word, the frozen code saying what ONE ELEMENT IS
/// (a reference, or which primitive). It is the only element fact an array descriptor carries
/// unconditionally, which is what makes it the right word for the `object[]` question.
const ARRAY_ELEMENT_KIND_OFFSET: i32 = 4;

/// Reads one word of a descriptor whose address is already in hand.
fn descriptor_word(
    descriptor: ValueId,
    offset: i32,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let word = new_value(value_types, MirType::I32);
    insts.push((
        word,
        Inst::DescriptorWord {
            descriptor,
            offset: offset as u32,
        },
    ));
    word
}

/// The 0/1 predicate for "the object whose descriptor is `object_desc` is an array this cast
/// accepts" -- ECMA-335 4th ed III.4.3 notes 2 and 3, shared by `castclass`'s trap and `isinst`'s
/// value so the two opcodes cannot disagree about one rule.
///
/// **IT COMPOSES FROM INSTRUCTIONS EVERY BACKEND ALREADY LOWERS**, so an array cast needs no
/// per-backend work: a reference element reuses `CastClassScan` / `InterfaceHasTag` run one level
/// in -- on the ELEMENT's descriptor rather than on the object's.
///
/// A NULL object needs no branch here. `LoadTypeDesc` answers 0 for it, [`Inst::DescriptorWord`]
/// reads through that 0 without faulting on any target, and the final term ANDs the whole answer
/// with `object_desc != 0`, so a null is never an array. `castclass` additionally lets null through
/// via `null_passes_the_cast`, which is where `(T[])null` succeeds.
///
/// READING a word through that 0 is safe; DERIVING AN ADDRESS from it is not, and the
/// reference-element arms do the second -- see [`array_element_descriptor`], which masks it. The
/// final AND cannot stand in for that guard: a fault happens while the terms are being computed,
/// not after they are combined.
fn array_cast_match(
    test: &ArrayCastTest,
    object_desc: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let konst = |v: i64, value_types: &mut Vec<MirType>, insts: &mut Vec<(ValueId, Inst)>| {
        let c = new_value(value_types, MirType::I32);
        insts.push((
            c,
            Inst::ConstInt {
                ty: MirType::I32,
                value: v,
            },
        ));
        c
    };
    let and = |a: ValueId,
               b: ValueId,
               value_types: &mut Vec<MirType>,
               insts: &mut Vec<(ValueId, Inst)>| {
        let r = new_value(value_types, MirType::I32);
        insts.push((
            r,
            Inst::Binary {
                op: BinOp::And,
                lhs: a,
                rhs: b,
            },
        ));
        r
    };

    let word0 = descriptor_word(object_desc, 0, value_types, insts);
    let want = konst(
        i64::from(crate::resolver::ARRAY_DESC_MARK | test.rank),
        value_types,
        insts,
    );
    let is_array = new_value(value_types, MirType::I32);
    insts.push((
        is_array,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: word0,
            rhs: want,
        },
    ));
    let zero = konst(0, value_types, insts);

    let element_ok = match &test.element {
        ArrayElementTest::Nested(inner) => {
            let component = array_element_descriptor(object_desc, value_types, insts);
            array_cast_match(inner, component, value_types, insts)
        }
        ArrayElementTest::Class(class) => {
            let laid = descriptor_word(object_desc, ARRAY_CAST_CLASS_OFFSET, value_types, insts);
            let want = konst(i64::from(*class), value_types, insts);
            let eq = new_value(value_types, MirType::I32);
            insts.push((
                eq,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: laid,
                    rhs: want,
                },
            ));
            let nonzero = new_value(value_types, MirType::I32);
            insts.push((
                nonzero,
                Inst::Compare {
                    op: CmpOp::Ne,
                    lhs: laid,
                    rhs: zero,
                },
            ));
            and(eq, nonzero, value_types, insts)
        }
        ArrayElementTest::Reference => {
            let kind = descriptor_word(
                object_desc,
                ARRAY_ELEMENT_KIND_OFFSET,
                value_types,
                insts,
            );
            let want = konst(
                i64::from(crate::resolver::ELEMENT_KIND_REFERENCE),
                value_types,
                insts,
            );
            let matched = new_value(value_types, MirType::I32);
            insts.push((
                matched,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: kind,
                    rhs: want,
                },
            ));
            matched
        }
        ArrayElementTest::Chain(target) => {
            let target = *target;
            let element_desc = array_element_descriptor(object_desc, value_types, insts);
            let target_desc = new_value(value_types, MirType::I32);
            insts.push((target_desc, Inst::TypeDescAddr { handle: target }));
            let scanned = new_value(value_types, MirType::I32);
            insts.push((
                scanned,
                Inst::CastClassScan {
                    args: alloc::vec![element_desc, target_desc],
                },
            ));
            let matched = new_value(value_types, MirType::I32);
            insts.push((
                matched,
                Inst::Compare {
                    op: CmpOp::Ne,
                    lhs: scanned,
                    rhs: zero,
                },
            ));
            matched
        }
        ArrayElementTest::Interface { tag, vector } => {
            let element_desc = array_element_descriptor(object_desc, value_types, insts);
            let present = interface_match(*tag, vector.as_deref(), element_desc, value_types, insts);
            let implemented = new_value(value_types, MirType::I32);
            insts.push((
                implemented,
                Inst::Compare {
                    op: CmpOp::Ne,
                    lhs: present,
                    rhs: zero,
                },
            ));
            let laid = descriptor_word(object_desc, ARRAY_CAST_CLASS_OFFSET, value_types, insts);
            let want = konst(i64::from(*tag), value_types, insts);
            let same_interface = new_value(value_types, MirType::I32);
            insts.push((
                same_interface,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: laid,
                    rhs: want,
                },
            ));
            let matched = new_value(value_types, MirType::I32);
            insts.push((
                matched,
                Inst::Binary {
                    op: BinOp::Or,
                    lhs: implemented,
                    rhs: same_interface,
                },
            ));
            matched
        }
        ArrayElementTest::Nullable(target) => {
            let kind = descriptor_word(object_desc, ARRAY_ELEMENT_KIND_OFFSET, value_types, insts);
            let want = konst(i64::from(crate::resolver::ELEMENT_KIND_NULLABLE), value_types, insts);
            let nullable = cmp_value(CmpOp::Eq, kind, want, value_types, insts);
            let actual = array_element_descriptor(object_desc, value_types, insts);
            let expected = new_value(value_types, MirType::I32);
            insts.push((expected, Inst::TypeDescAddr { handle: *target }));
            let same = cmp_value(CmpOp::Eq, actual, expected, value_types, insts);
            and(nullable, same, value_types, insts)
        }
        ArrayElementTest::Struct(target) => {
            let target = *target;
            let kind = descriptor_word(object_desc, ARRAY_ELEMENT_KIND_OFFSET, value_types, insts);
            let want = konst(i64::from(crate::resolver::ELEMENT_KIND_OPAQUE), value_types, insts);
            let is_struct = new_value(value_types, MirType::I32);
            insts.push((
                is_struct,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: kind,
                    rhs: want,
                },
            ));
            let edge = descriptor_word(object_desc, ARRAY_ELEMENT_DESC_OFFSET, value_types, insts);
            let absent = new_value(value_types, MirType::I32);
            insts.push((
                absent,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: edge,
                    rhs: zero,
                },
            ));
            let element_desc = array_element_descriptor(object_desc, value_types, insts);
            let target_desc = new_value(value_types, MirType::I32);
            insts.push((target_desc, Inst::TypeDescAddr { handle: target }));
            let scanned = new_value(value_types, MirType::I32);
            insts.push((
                scanned,
                Inst::CastClassScan {
                    args: alloc::vec![element_desc, target_desc],
                },
            ));
            let same = new_value(value_types, MirType::I32);
            insts.push((
                same,
                Inst::Compare {
                    op: CmpOp::Ne,
                    lhs: scanned,
                    rhs: zero,
                },
            ));
            let identified = new_value(value_types, MirType::I32);
            insts.push((
                identified,
                Inst::Binary {
                    op: BinOp::Or,
                    lhs: absent,
                    rhs: same,
                },
            ));
            and(is_struct, identified, value_types, insts)
        }
    };

    let described = new_value(value_types, MirType::I32);
    insts.push((
        described,
        Inst::Compare {
            op: CmpOp::Ne,
            lhs: object_desc,
            rhs: zero,
        },
    ));
    let element_ok = if matches!(test.element, ArrayElementTest::Chain(_) | ArrayElementTest::Interface { .. } | ArrayElementTest::Nested(_)) {
        let kind = descriptor_word(object_desc, ARRAY_ELEMENT_KIND_OFFSET, value_types, insts);
        let want = konst(
            i64::from(crate::resolver::ELEMENT_KIND_REFERENCE),
            value_types,
            insts,
        );
        let references = new_value(value_types, MirType::I32);
        insts.push((
            references,
            Inst::Compare {
                op: CmpOp::Eq,
                lhs: kind,
                rhs: want,
            },
        ));
        and(element_ok, references, value_types, insts)
    } else {
        element_ok
    };
    let a = and(is_array, element_ok, value_types, insts);
    and(a, described, value_types, insts)
}

/// The ELEMENT type's descriptor address, from an array descriptor's `element_desc@16`, or 0 when
/// the object had no descriptor at all.
///
/// **THE WORD IS A RELATIVE DISPLACEMENT, NOT AN ADDRESS** -- the `R_LAMELLA_REL_DESC` relocation
/// stores `element_descriptor - array_descriptor`, so the array descriptor's own address is added
/// back. That is the established reading: `CastClassScan` makes it of `base_ptr@12` one word
/// earlier, and the covariant-store check makes it of this very word.
///
/// **A NULL OBJECT IS MASKED TO 0 HERE, AND READING THE WORD IS NOT THE PART THAT NEEDED IT.**
/// `LoadTypeDesc` answers 0 for a null reference, and every other term of the cast reads a word
/// THROUGH that 0 and compares it, which is harmless. This one DERIVES AN ADDRESS from it -- `0 +
/// [16]`, whatever the image happens to hold at address 16 -- and hands it to `CastClassScan` or
/// `InterfaceHasTag`, which then dereference it. Both of those guard a descriptor of 0 and neither
/// can guard a plausible-looking garbage address, so the guard belongs here, once, rather than at
/// each of the two arms that call this.
///
/// Branch-free, in the shape `isinst` already uses to select null: `0 - (desc != 0)` is all-ones on
/// a real object and zero on a null, so the AND either leaves the address alone or produces the 0
/// both consumers answer "no" to.
fn array_element_descriptor(
    object_desc: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let rel = descriptor_word(object_desc, ARRAY_ELEMENT_DESC_OFFSET, value_types, insts);
    let addr = new_value(value_types, MirType::I32);
    insts.push((
        addr,
        Inst::Binary {
            op: BinOp::Add,
            lhs: object_desc,
            rhs: rel,
        },
    ));
    let zero = new_value(value_types, MirType::I32);
    insts.push((
        zero,
        Inst::ConstInt {
            ty: MirType::I32,
            value: 0,
        },
    ));
    let present = new_value(value_types, MirType::I32);
    insts.push((
        present,
        Inst::Compare {
            op: CmpOp::Ne,
            lhs: object_desc,
            rhs: zero,
        },
    ));
    let word0 = descriptor_word(object_desc, 0, value_types, insts);
    let mark_mask = new_value(value_types, MirType::I32);
    insts.push((
        mark_mask,
        Inst::ConstInt {
            ty: MirType::I32,
            value: i64::from(crate::resolver::ARRAY_DESC_MARK_MASK),
        },
    ));
    let marked_word = new_value(value_types, MirType::I32);
    insts.push((
        marked_word,
        Inst::Binary {
            op: BinOp::And,
            lhs: word0,
            rhs: mark_mask,
        },
    ));
    let mark = new_value(value_types, MirType::I32);
    insts.push((
        mark,
        Inst::ConstInt {
            ty: MirType::I32,
            value: i64::from(crate::resolver::ARRAY_DESC_MARK),
        },
    ));
    let marked = new_value(value_types, MirType::I32);
    insts.push((
        marked,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: marked_word,
            rhs: mark,
        },
    ));
    let described = new_value(value_types, MirType::I32);
    insts.push((
        described,
        Inst::Binary {
            op: BinOp::And,
            lhs: present,
            rhs: marked,
        },
    ));
    let has_element = cmp_value(CmpOp::Ne, rel, zero, value_types, insts);
    let has_descriptor = new_value(value_types, MirType::I32);
    insts.push((has_descriptor, Inst::Binary { op: BinOp::And, lhs: described, rhs: has_element }));
    let mask = new_value(value_types, MirType::I32);
    insts.push((
        mask,
        Inst::Binary {
            op: BinOp::Sub,
            lhs: zero,
            rhs: has_descriptor,
        },
    ));
    let guarded = new_value(value_types, MirType::I32);
    insts.push((
        guarded,
        Inst::Binary {
            op: BinOp::And,
            lhs: addr,
            rhs: mask,
        },
    ));
    guarded
}

/// Records a runtime exception and clears any message carried by an earlier throw.
fn emit_builtin_exception(
    exception_name: &str,
    resolver: &dyn CallResolver,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<(), CilError> {
    let tag = resolver.builtin_exception_tag("System", exception_name)
        .filter(|tag| !resolver.carries_exception_objects() || ImplicitFault::ALL.iter().any(|fault| {
            fault.namespace == "System" && fault.name == exception_name && fault.tag() == *tag
        }))
        .ok_or(CilError::UnsupportedControlFlow(ControlFlowGap::NoBuiltinExceptionTag))?;
    emit_exception_tag(tag, value_types, insts);
    Ok(())
}

pub(crate) fn emit_exception_tag(tag: u32, value_types: &mut Vec<MirType>, insts: &mut Vec<(ValueId, Inst)>) {
    let value = new_value(value_types, MirType::I32);
    insts.push((value, Inst::ConstInt { ty: MirType::I32, value: i64::from(tag) }));
    publish_exception(value, None, value_types, insts);
}

fn allocation_throw_block(
    fault: ImplicitFault,
    landing: usize,
    value_types: &mut Vec<MirType>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
) -> usize {
    let mut insts = Vec::new();
    emit_exception_tag(fault.tag(), value_types, &mut insts);
    let index = block_count + split_blocks.len();
    split_blocks.push(BasicBlock {
        params: Vec::new(), insts,
        terminator: Some(Terminator::Jump { target: BlockId(landing as u32), args: Vec::new() }),
    });
    index
}

/// Whether any extent of a rectangular array is negative. Each extent is tested, a zero one
/// included, before the size limit applies: `new byte[0, -1]` raises OverflowException, as .NET
/// raises it and as `newarr` does for a negative count (ECMA-335 6th ed III.4.20).
fn array_dimensions_negative(
    dims: &[ValueId],
    types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let zero = new_value(types, MirType::I32);
    insts.push((zero, Inst::ConstInt { ty: MirType::I32, value: 0 }));
    let mut negative = cmp_value(CmpOp::SignedLt, dims[0], zero, types, insts);
    for &dim in &dims[1..] {
        let below = cmp_value(CmpOp::SignedLt, dim, zero, types, insts);
        let either = new_value(types, MirType::I32);
        insts.push((either, Inst::Binary { op: BinOp::Or, lhs: negative, rhs: below }));
        negative = either;
    }
    negative
}

/// Each extent is bounded, and the running element count must fit in an unsigned word
/// after each dimension, even when a later dimension is zero. Past that, .NET raises
/// OutOfMemoryException, which `newobj` raises when memory is insufficient (ECMA-335 6th ed
/// III.4.21).
fn array_dimensions_exceed_limit(
    dims: &[ValueId],
    types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<ValueId, CilError> {
    let limit = new_value(types, MirType::I32);
    insts.push((limit, Inst::ConstInt { ty: MirType::I32, value: MAX_ARRAY_LENGTH }));
    let mut failed = cmp_value(CmpOp::SignedGt, dims[0], limit, types, insts);
    let mut count = dims[0];
    for (index, &dim) in dims.iter().enumerate().skip(1) {
        let exceeds = cmp_value(CmpOp::SignedGt, dim, limit, types, insts);
        let overflow = emit_overflow_check(OverflowKind::MulUnsigned, count, dim, types, insts)?;
        for condition in [exceeds, overflow] {
            let either = new_value(types, MirType::I32);
            insts.push((either, Inst::Binary { op: BinOp::Or, lhs: failed, rhs: condition }));
            failed = either;
        }
        if index + 1 < dims.len() {
            let product = new_value(types, MirType::I32);
            insts.push((product, Inst::Binary { op: BinOp::Mul, lhs: count, rhs: dim }));
            count = product;
        }
    }
    Ok(failed)
}

/// A flat image supplies a permanent message string for either allocation
/// failure. Other tags leave the pending message alone.
fn prepend_heap_exception_message(
    handler: usize,
    caught: ValueId,
    types: &mut Vec<MirType>,
    blocks: &mut Vec<BasicBlock>,
) -> usize {
    let body = blocks.len();
    let original = &mut blocks[handler];
    let insts = core::mem::take(&mut original.insts);
    let terminator = original.terminator.take();
    blocks.push(BasicBlock { params: Vec::new(), insts, terminator });

    let mut test = handler;
    for (tag, text) in [
        (HEAP_EXHAUSTED_TAG, "Insufficient memory to continue the execution of the program."),
        (ARRAY_DIMENSION_TAG, ImplicitFault::DIMENSION.message),
    ] {
        let mut insts = Vec::new();
        let word = reinterpret_word(caught, MirType::ObjectRef, types, &mut insts);
        let expected = new_value(types, MirType::I32);
        insts.push((expected, Inst::ConstInt { ty: MirType::I32, value: i64::from(tag) }));
        let matched = cmp_value(CmpOp::Eq, word, expected, types, &mut insts);
        let set_message = blocks.len();
        let next = if tag == HEAP_EXHAUSTED_TAG { set_message + 1 } else { body };
        blocks[test].insts = insts;
        blocks[test].terminator = Some(Terminator::Branch {
            cond: matched, if_true: BlockId(set_message as u32), true_args: Vec::new(),
            if_false: BlockId(next as u32), false_args: Vec::new(),
        });
        let message = new_value(types, MirType::ObjectRef);
        let mut store = vec![(message, Inst::StringLiteral { utf16: text.encode_utf16().collect() })];
        store_exception_word(G_EXCEPTION_MESSAGE_OFFSET, message, types, &mut store);
        blocks.push(BasicBlock {
            params: Vec::new(), insts: store,
            terminator: Some(Terminator::Jump { target: BlockId(body as u32), args: Vec::new() }),
        });
        if next != body {
            test = next;
            blocks.push(BasicBlock { params: Vec::new(), insts: Vec::new(), terminator: None });
        }
    }
    body
}

/// Emits the exception state for one failure and jumps to the instruction's handler search.
fn build_builtin_throw_block(
    exception_name: &str,
    landing: usize,
    resolver: &dyn CallResolver,
    value_types: &mut Vec<MirType>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
) -> Result<usize, CilError> {
    let mut insts = Vec::new();
    emit_builtin_exception(exception_name, resolver, value_types, &mut insts)?;
    let trap = block_count + split_blocks.len();
    split_blocks.push(BasicBlock {
        params: Vec::new(),
        insts,
        terminator: Some(Terminator::Jump {
            target: BlockId(landing as u32),
            args: Vec::new(),
        }),
    });
    Ok(trap)
}

/// Pushes `index >=u [array + offset]` onto `insts` and returns it: nonzero when `index` lies outside the
/// dimension whose length is the word at `offset`. Unsigned, so a negative index is outside too.
fn dimension_out_of_range(
    array: ValueId,
    offset: u32,
    index: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let length = new_value(value_types, MirType::I32);
    insts.push((
        length,
        Inst::FieldLoad {
            base: array,
            offset,
        },
    ));
    let out_of_range = new_value(value_types, MirType::I32);
    insts.push((
        out_of_range,
        Inst::Compare {
            op: CmpOp::UnsignedGe,
            lhs: index,
            rhs: length,
        },
    ));
    out_of_range
}

/// Pushes `object == null` onto `insts` and returns it. The null is an ObjectRef zero (as `ldnull` lowers),
/// so the reference comparison's operands share a type.
fn object_is_null(
    object: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let null = new_value(value_types, MirType::ObjectRef);
    insts.push((
        null,
        Inst::ConstInt {
            ty: MirType::ObjectRef,
            value: 0,
        },
    ));
    let is_null = new_value(value_types, MirType::I32);
    insts.push((
        is_null,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: object,
            rhs: null,
        },
    ));
    is_null
}

/// The locals a segment rebinds, as `(MIR instruction index within the segment, slot, value)`.
type LocalChanges = Vec<(u32, u16, Option<ValueId>)>;

/// Ends the segment of a CIL block being built at a check laid in its MIDDLE -- the post-call
/// exception check, or a call's receiver test -- and makes the reserved split block `continuation`
/// the segment built next, which is the rest of the block.
///
/// The first segment keeps the block's own id and parameters, which every edge into the block
/// names; a later one fills the slot reserved for it when the previous split happened. Either way
/// it keeps the local changes recorded against ITS instruction numbering, and the continuation
/// starts over, restating the locals in force as its own index-0 entries. The continuation takes no
/// parameters: it is dominated by the segment it continues, so it reads every value where it is.
#[allow(clippy::too_many_arguments)]
fn close_segment_at_check(
    check: Terminator,
    continuation: usize,
    segment: &mut Option<usize>,
    params: &[ValueId],
    locals: &[Option<ValueId>],
    known_local: &dyn Fn(usize, Option<ValueId>) -> Option<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    il_index: &mut Vec<u32>,
    prev_locals: &mut Vec<Option<ValueId>>,
    segment_changes: &mut LocalChanges,
    mir_blocks: &mut Vec<BasicBlock>,
    source_map: &mut Vec<(Vec<u32>, LocalChanges)>,
    split_blocks: &mut [BasicBlock],
    split_source: &mut Vec<(Vec<u32>, LocalChanges)>,
) {
    let done = core::mem::take(insts);
    let done_map = core::mem::take(il_index);
    *prev_locals = locals
        .iter()
        .enumerate()
        .map(|(slot, &v)| known_local(slot, v))
        .collect();
    let restated: LocalChanges = prev_locals
        .iter()
        .enumerate()
        .filter_map(|(slot, &v)| Some((0u32, u16::try_from(slot).ok()?, Some(v?))))
        .collect();
    let done_locals = core::mem::replace(segment_changes, restated);
    match *segment {
        None => {
            mir_blocks.push(BasicBlock {
                params: params.to_vec(),
                insts: done,
                terminator: Some(check),
            });
            source_map.push((done_map, done_locals));
        }
        Some(slot) => {
            split_blocks[slot].insts = done;
            split_blocks[slot].terminator = Some(check);
            if split_source.len() <= slot {
                split_source.resize(slot + 1, (Vec::new(), Vec::new()));
            }
            split_source[slot] = (done_map, done_locals);
        }
    }
    *segment = Some(continuation);
}

/// Builds the check that leads a block beginning with a may-trap access: the failure test that `kind`
/// names, over `operands` (the access's own operands, read off that block's entry stack); a route
/// that raises the builtin exception on failure, to the enclosing handler or through the protecting
/// finally; and the returned `Branch`, whose pass edge goes to `pass` -- the param-less rest of the
/// block, which reads the operands and the locals where they already are.
fn build_trap_access_check(
    pass: usize,
    kind: TrapKind,
    operands: &[ValueId],
    throw_clauses: &[usize],
    catch_clauses: &[&EhClause],
    handler_block_of_clause: &[CatchTarget],
    finally_protect: Option<usize>,
    finally_handler_block: &[usize],
    resolver: &dyn CallResolver,
    locals: &[Option<ValueId>],
    carried_locals: &[usize],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
    propagate_fixups: &mut Vec<usize>,
) -> Result<Terminator, CilError> {
    let array_type_check = matches!(kind, TrapKind::BoundsThenArrayStore | TrapKind::BoundsThenArrayAddress(_));
    let address_element = if let TrapKind::BoundsThenArrayAddress(operand) = &kind {
        Some(resolver.array_element(operand).ok_or(CilError::BadOperand)?)
    } else {
        None
    };
    // Read an array's dimensions or a box's type kind only after its address is available.
    let primitive_unbox = matches!(kind, TrapKind::UnboxPrimitive(_));
    let mut first_failure = matches!(
        kind,
        TrapKind::Bounds | TrapKind::BoundsThenArrayStore | TrapKind::BoundsThenArrayAddress(_)
            | TrapKind::RectangularBounds { .. } | TrapKind::Cast(_)
    )
    .then(|| {
        let missing = object_is_null(operands[0], value_types, insts);
        (missing, "NullReferenceException")
    });
    let mut checked_insts = Vec::new();
    let (failed, exception_name) = match kind {
        TrapKind::Bounds | TrapKind::BoundsThenArrayStore | TrapKind::BoundsThenArrayAddress(_) => {
            let oob = dimension_out_of_range(
                operands[0],
                0,
                operands[1],
                value_types,
                &mut checked_insts,
            );
            (oob, "IndexOutOfRangeException")
        }
        TrapKind::RectangularBounds { rank } => {
            let array = operands[0];
            let mut failed =
                dimension_out_of_range(array, 0, operands[1], value_types, &mut checked_insts);
            for k in 1..rank {
                let oob = dimension_out_of_range(
                    array,
                    (4 * k) as u32,
                    operands[1 + k],
                    value_types,
                    &mut checked_insts,
                );
                let either = new_value(value_types, MirType::I32);
                checked_insts.push((
                    either,
                    Inst::Binary {
                        op: BinOp::Or,
                        lhs: failed,
                        rhs: oob,
                    },
                ));
                failed = either;
            }
            (failed, "IndexOutOfRangeException")
        }
        TrapKind::NullRef => (
            object_is_null(operands[0], value_types, insts),
            "NullReferenceException",
        ),
        TrapKind::NullDelegateTarget => (
            object_is_null(operands[0], value_types, insts),
            "ArgumentException",
        ),
        TrapKind::UnboxPrimitive(kind) => {
            let descriptor = new_value(value_types, MirType::I32);
            insts.push((descriptor, Inst::LoadTypeDesc { object: operands[0] }));
            let zero = new_value(value_types, MirType::I32);
            insts.push((zero, zero_inst(MirType::I32)));
            let missing = cmp_value(CmpOp::Eq, descriptor, zero, value_types, insts);
            first_failure = Some((missing, "NullReferenceException"));

            let reflected = new_value(value_types, MirType::ObjectRef);
            checked_insts.push((reflected, Inst::TypeObject { descriptor }));
            let actual = new_value(value_types, MirType::I32);
            checked_insts.push((actual, Inst::FieldLoad { base: reflected, offset: crate::resolver::TYPE_KIND_OFFSET }));
            let expected = new_value(value_types, MirType::I32);
            checked_insts.push((expected, Inst::ConstInt { ty: MirType::I32, value: i64::from(kind) }));
            let mismatch = cmp_value(CmpOp::Ne, actual, expected, value_types, &mut checked_insts);
            (mismatch, "InvalidCastException")
        }
        TrapKind::Cast(handles) => {
            let object = operands[0];
            let box_desc = new_value(value_types, MirType::I32);
            checked_insts.push((box_desc, Inst::LoadTypeDesc { object }));
            let mut matched: Option<ValueId> = None;
            for handle in &handles {
                let expected = new_value(value_types, MirType::I32);
                checked_insts.push((expected, Inst::TypeDescAddr { handle: *handle }));
                let eq = new_value(value_types, MirType::I32);
                checked_insts.push((
                    eq,
                    Inst::Compare {
                        op: CmpOp::Eq,
                        lhs: box_desc,
                        rhs: expected,
                    },
                ));
                matched = Some(match matched {
                    None => eq,
                    Some(prev) => {
                        let any = new_value(value_types, MirType::I32);
                        checked_insts.push((
                            any,
                            Inst::Binary {
                                op: BinOp::Or,
                                lhs: prev,
                                rhs: eq,
                            },
                        ));
                        any
                    }
                });
            }
            let matched = matched.unwrap_or(box_desc);
            let zero = new_value(value_types, MirType::I32);
            checked_insts.push((zero, zero_inst(MirType::I32)));
            let mismatch = new_value(value_types, MirType::I32);
            checked_insts.push((
                mismatch,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: matched,
                    rhs: zero,
                },
            ));
            (mismatch, "InvalidCastException")
        }
        TrapKind::CastClass(handles) => {
            let object = operands[0];
            let object_desc = new_value(value_types, MirType::I32);
            insts.push((object_desc, Inst::LoadTypeDesc { object }));
            let mut matched: Option<ValueId> = None;
            for handle in &handles {
                let expected = new_value(value_types, MirType::I32);
                insts.push((expected, Inst::TypeDescAddr { handle: *handle }));
                let eq = new_value(value_types, MirType::I32);
                insts.push((
                    eq,
                    Inst::Compare {
                        op: CmpOp::Eq,
                        lhs: object_desc,
                        rhs: expected,
                    },
                ));
                matched = Some(match matched {
                    None => eq,
                    Some(prev) => {
                        let combined = new_value(value_types, MirType::I32);
                        insts.push((
                            combined,
                            Inst::Binary {
                                op: BinOp::Or,
                                lhs: prev,
                                rhs: eq,
                            },
                        ));
                        combined
                    }
                });
            }
            let matched = matched.unwrap_or(object_desc);
            let zero = new_value(value_types, MirType::I32);
            insts.push((
                zero,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: 0,
                },
            ));
            let unmatched = new_value(value_types, MirType::I32);
            insts.push((
                unmatched,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: matched,
                    rhs: zero,
                },
            ));
            let mismatch = null_passes_the_cast(insts, value_types, object_desc, zero, unmatched);
            (mismatch, "InvalidCastException")
        }
        TrapKind::CastInterface(tag, vector) => {
            let object = operands[0];
            let object_desc = new_value(value_types, MirType::I32);
            insts.push((object_desc, Inst::LoadTypeDesc { object }));
            let present = interface_match(tag, vector.as_ref(), object_desc, value_types, insts);
            let zero = new_value(value_types, MirType::I32);
            insts.push((
                zero,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: 0,
                },
            ));
            let unmatched = new_value(value_types, MirType::I32);
            insts.push((
                unmatched,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: present,
                    rhs: zero,
                },
            ));
            let mismatch = null_passes_the_cast(insts, value_types, object_desc, zero, unmatched);
            (mismatch, "InvalidCastException")
        }
        TrapKind::CastArray(test) => {
            let object = operands[0];
            let object_desc = new_value(value_types, MirType::I32);
            insts.push((object_desc, Inst::LoadTypeDesc { object }));
            let matched = array_cast_match(&test, object_desc, value_types, insts);
            let zero = new_value(value_types, MirType::I32);
            insts.push((
                zero,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: 0,
                },
            ));
            let unmatched = new_value(value_types, MirType::I32);
            insts.push((
                unmatched,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: matched,
                    rhs: zero,
                },
            ));
            let mismatch = null_passes_the_cast(insts, value_types, object_desc, zero, unmatched);
            (mismatch, "InvalidCastException")
        }
        TrapKind::CastClassChain(target) => {
            let object = operands[0];
            let object_desc = new_value(value_types, MirType::I32);
            insts.push((object_desc, Inst::LoadTypeDesc { object }));
            let target_desc = new_value(value_types, MirType::I32);
            insts.push((target_desc, Inst::TypeDescAddr { handle: target }));
            let matched = new_value(value_types, MirType::I32);
            insts.push((
                matched,
                Inst::CastClassScan {
                    args: alloc::vec![object_desc, target_desc],
                },
            ));
            let zero = new_value(value_types, MirType::I32);
            insts.push((
                zero,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: 0,
                },
            ));
            let unmatched = new_value(value_types, MirType::I32);
            insts.push((
                unmatched,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: matched,
                    rhs: zero,
                },
            ));
            let mismatch = null_passes_the_cast(insts, value_types, object_desc, zero, unmatched);
            (mismatch, "InvalidCastException")
        }
        TrapKind::IntegerDivide { signed } => {
            let dividend = operands[0];
            let divisor = operands[1];
            let divisor_ty = value_types[divisor.index()];
            let zero = new_value(value_types, divisor_ty);
            insts.push((zero, zero_inst(divisor_ty)));
            let is_zero = cmp_value(CmpOp::Eq, divisor, zero, value_types, insts);
            if signed {
                first_failure = Some((is_zero, "DivideByZeroException"));
                let min = if value_types[dividend.index()] == MirType::I64 {
                    i64::MIN
                } else {
                    i64::from(i32::MIN)
                };
                let mut equals = |operand: ValueId, value| {
                    let ty = value_types[operand.index()];
                    let bound = new_value(value_types, ty);
                    checked_insts.push((bound, Inst::ConstInt { ty, value }));
                    cmp_value(CmpOp::Eq, operand, bound, value_types, &mut checked_insts)
                };
                let at_min = equals(dividend, min);
                let neg_one = equals(divisor, -1);
                let overflow = new_value(value_types, MirType::I32);
                checked_insts.push((
                    overflow,
                    Inst::Binary { op: BinOp::And, lhs: at_min, rhs: neg_one },
                ));
                (overflow, "OverflowException")
            } else {
                (is_zero, "DivideByZeroException")
            }
        }
        TrapKind::Overflow(kind) => {
            let ovf = emit_overflow_check(kind, operands[0], operands[1], value_types, insts)?;
            (ovf, "OverflowException")
        }
        TrapKind::ConvOverflow {
            lo,
            hi,
            unsigned_source,
        } => {
            let value = operands[0];
            let ty = value_types
                .get(value.0 as usize)
                .copied()
                .unwrap_or(MirType::I32);
            if ty.is_float() {
                emit_float_conv_overflow(ty, value, lo, hi, value_types, insts)?
            } else if unsigned_source {
                let source_umax: u64 = if ty == MirType::I64 {
                    u64::MAX
                } else {
                    u64::from(u32::MAX)
                };
                match hi {
                    Some(hi) if (hi as u64) < source_umax => {
                        let hi_c = new_value(value_types, ty);
                        insts.push((hi_c, Inst::ConstInt { ty, value: hi }));
                        let above = cmp_value(CmpOp::UnsignedGt, value, hi_c, value_types, insts);
                        (above, "OverflowException")
                    }
                    _ => {
                        let never = new_value(value_types, MirType::I32);
                        insts.push((
                            never,
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: 0,
                            },
                        ));
                        (never, "OverflowException")
                    }
                }
            } else {
                let (source_min, source_max) = if ty == MirType::I64 {
                    (i64::MIN, i64::MAX)
                } else {
                    (i64::from(i32::MIN), i64::from(i32::MAX))
                };
                let below = (lo >= source_min).then(|| {
                    let lo_c = new_value(value_types, ty);
                    insts.push((lo_c, Inst::ConstInt { ty, value: lo }));
                    cmp_value(CmpOp::SignedLt, value, lo_c, value_types, insts)
                });
                let above = hi.filter(|&hi| hi <= source_max).map(|hi| {
                    let hi_c = new_value(value_types, ty);
                    insts.push((hi_c, Inst::ConstInt { ty, value: hi }));
                    cmp_value(CmpOp::SignedGt, value, hi_c, value_types, insts)
                });
                let ovf = match (below, above) {
                    (Some(below), Some(above)) => {
                        let either = new_value(value_types, MirType::I32);
                        insts.push((
                            either,
                            Inst::Binary {
                                op: BinOp::Or,
                                lhs: below,
                                rhs: above,
                            },
                        ));
                        either
                    }
                    (Some(only), None) | (None, Some(only)) => only,
                    (None, None) => {
                        let never = new_value(value_types, MirType::I32);
                        insts.push((
                            never,
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: 0,
                            },
                        ));
                        never
                    }
                };
                (ovf, "OverflowException")
            }
        }
    };

    // Every failure at this instruction starts the same handler search with its own exception tag.
    let landing = eh_landing(
        throw_clauses,
        catch_clauses,
        handler_block_of_clause,
        finally_protect,
        finally_handler_block,
        resolver,
        locals,
        carried_locals,
        local_types,
        value_types,
        split_blocks,
        block_count,
        propagate_fixups,
    )?;
    let trap = build_builtin_throw_block(
        exception_name, landing, resolver, value_types, split_blocks, block_count,
    )?;
    let mismatch_trap = array_type_check.then(|| build_builtin_throw_block(
        "ArrayTypeMismatchException", landing, resolver, value_types, split_blocks, block_count,
    )).transpose()?;
    let in_range = if let (Some(trap), Some(layout)) = (mismatch_trap, address_element) {
        let mut check_insts = Vec::new();
        let expected = match emit_array_components(layout.component.as_deref(), value_types, &mut check_insts) {
            Some(descriptor) => Some(descriptor),
            // An element no descriptor names, an array of a variant generic among them, has no exact
            // type to compare, so the address is taken once the bounds check passes.
            None => layout.element.map(|handle| {
                let descriptor = new_value(value_types, MirType::I32);
                check_insts.push((descriptor, Inst::TypeDescAddr { handle }));
                descriptor
            }),
        };
        match expected {
            None => pass,
            Some(expected) => {
                let array_desc = new_value(value_types, MirType::I32);
                check_insts.push((array_desc, Inst::LoadTypeDesc { object: operands[0] }));
                let relative =
                    descriptor_word(array_desc, ARRAY_ELEMENT_DESC_OFFSET, value_types, &mut check_insts);
                let actual = new_value(value_types, MirType::I32);
                check_insts.push((actual, Inst::Binary { op: BinOp::Add, lhs: array_desc, rhs: relative }));
                let exact = cmp_value(CmpOp::Eq, actual, expected, value_types, &mut check_insts);
                let check = block_count + split_blocks.len();
                split_blocks.push(BasicBlock {
                    params: Vec::new(),
                    insts: check_insts,
                    terminator: Some(Terminator::Branch {
                        cond: exact,
                        if_true: BlockId(pass as u32),
                        true_args: Vec::new(),
                        if_false: BlockId(trap as u32),
                        false_args: Vec::new(),
                    }),
                });
                check
            }
        }
    } else if let Some(store_trap) = mismatch_trap {
        let array = operands[0];
        let value = operands[2];
        let mut check_insts: Vec<(ValueId, Inst)> = Vec::new();
        let zero = new_value(value_types, MirType::I32);
        check_insts.push((
            zero,
            Inst::ConstInt {
                ty: MirType::I32,
                value: 0,
            },
        ));
        let array_desc = new_value(value_types, MirType::I32);
        check_insts.push((array_desc, Inst::LoadTypeDesc { object: array }));
        let elem_desc_offset = new_value(value_types, MirType::I32);
        check_insts.push((
            elem_desc_offset,
            Inst::ConstInt {
                ty: MirType::I32,
                value: i64::from(ARRAY_ELEMENT_DESC_OFFSET),
            },
        ));
        let elem_desc_addr = new_value(value_types, MirType::I32);
        check_insts.push((
            elem_desc_addr,
            Inst::Binary {
                op: BinOp::Add,
                lhs: array_desc,
                rhs: elem_desc_offset,
            },
        ));
        let elem_rel = new_value(value_types, MirType::I32);
        check_insts.push((
            elem_rel,
            Inst::Load {
                address: elem_desc_addr,
                width: 4,
                signed: false,
            },
        ));
        let elem_desc = new_value(value_types, MirType::I32);
        check_insts.push((
            elem_desc,
            Inst::Binary {
                op: BinOp::Add,
                lhs: array_desc,
                rhs: elem_rel,
            },
        ));
        let value_desc = new_value(value_types, MirType::I32);
        check_insts.push((value_desc, Inst::LoadTypeDesc { object: value }));
        let matched = new_value(value_types, MirType::I32);
        check_insts.push((
            matched,
            Inst::CastClassScan {
                args: alloc::vec![value_desc, elem_desc],
            },
        ));
        let unmatched = new_value(value_types, MirType::I32);
        check_insts.push((
            unmatched,
            Inst::Compare {
                op: CmpOp::Eq,
                lhs: matched,
                rhs: zero,
            },
        ));
        let value_present = new_value(value_types, MirType::I32);
        check_insts.push((
            value_present,
            Inst::Compare {
                op: CmpOp::Ne,
                lhs: value_desc,
                rhs: zero,
            },
        ));
        let elem_known = new_value(value_types, MirType::I32);
        check_insts.push((
            elem_known,
            Inst::Compare {
                op: CmpOp::Ne,
                lhs: elem_rel,
                rhs: zero,
            },
        ));
        let checkable = new_value(value_types, MirType::I32);
        check_insts.push((
            checkable,
            Inst::Binary {
                op: BinOp::And,
                lhs: value_present,
                rhs: elem_known,
            },
        ));
        let mismatch = new_value(value_types, MirType::I32);
        check_insts.push((
            mismatch,
            Inst::Binary {
                op: BinOp::And,
                lhs: unmatched,
                rhs: checkable,
            },
        ));
        // An interface implementation or an array conversion can permit a store after
        // the class hierarchy check fails (ECMA-335 6th ed III.4.27, I.8.7.1). The array
        // supplies the run-time element type.
        let asked = new_value(value_types, MirType::I32);
        let element_check = block_count + split_blocks.len();
        split_blocks.push(BasicBlock {
            params: Vec::new(),
            insts: alloc::vec![(
                asked,
                Inst::ArrayStoreTypeTest {
                    descriptor: value_desc,
                    array_descriptor: array_desc,
                },
            )],
            terminator: Some(Terminator::Branch {
                cond: asked,
                if_true: BlockId(pass as u32),
                true_args: Vec::new(),
                if_false: BlockId(store_trap as u32),
                false_args: Vec::new(),
            }),
        });
        let check = block_count + split_blocks.len();
        split_blocks.push(BasicBlock {
            params: Vec::new(),
            insts: check_insts,
            terminator: Some(Terminator::Branch {
                cond: mismatch,
                if_true: BlockId(element_check as u32),
                true_args: Vec::new(),
                if_false: BlockId(pass as u32),
                false_args: Vec::new(),
            }),
        });
        check
    } else {
        pass
    };

    if let Some((condition, exception_name)) = first_failure {
        let first_trap = build_builtin_throw_block(
            exception_name, landing, resolver, value_types, split_blocks, block_count,
        )?;
        // ECMA-335 6th ed III.4.32 and III.4.33 require NullReferenceException for
        // a null box of a non-nullable value type. A non-null object without a box
        // descriptor cannot supply that type and follows the invalid-cast edge.
        let first_target = if primitive_unbox {
            let block = block_count + split_blocks.len();
            let mut test = Vec::new();
            let is_null = object_is_null(operands[0], value_types, &mut test);
            split_blocks.push(BasicBlock {
                params: Vec::new(),
                insts: test,
                terminator: Some(Terminator::Branch {
                    cond: is_null,
                    if_true: BlockId(first_trap as u32),
                    true_args: Vec::new(),
                    if_false: BlockId(trap as u32),
                    false_args: Vec::new(),
                }),
            });
            block
        } else {
            first_trap
        };
        let check = block_count + split_blocks.len();
        split_blocks.push(BasicBlock {
            params: Vec::new(),
            insts: checked_insts,
            terminator: Some(Terminator::Branch {
                cond: failed,
                if_true: BlockId(trap as u32),
                true_args: Vec::new(),
                if_false: BlockId(in_range as u32),
                false_args: Vec::new(),
            }),
        });
        return Ok(Terminator::Branch {
            cond: condition,
            if_true: BlockId(first_target as u32),
            true_args: Vec::new(),
            if_false: BlockId(check as u32),
            false_args: Vec::new(),
        });
    }

    Ok(Terminator::Branch {
        cond: failed,
        if_true: BlockId(trap as u32),
        true_args: Vec::new(),
        if_false: BlockId(in_range as u32),
        false_args: Vec::new(),
    })
}

/// The normal-resume path of an `endfinally`: one landing block per continuation, each jumping there
/// with the finally's locals (a continuation takes them as parameters, and a `Branch` edge carries no
/// arguments). Returns the block the `endfinally` takes when no exception is in flight.
///
/// With more than one continuation, a cascade of equality tests on the selector slot picks the
/// landing. The LAST continuation is the cascade's fall-through, so n of them cost n-1 tests -- and
/// the single-exit finally, which is nearly every one, costs no test and no selector at all.
#[allow(clippy::too_many_arguments)]
fn build_finally_resume(
    continuations: &[usize],
    continuation_selector: Option<usize>,
    locals: &[Option<ValueId>],
    carried_locals: &[usize],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
) -> usize {
    let landings: Vec<usize> = continuations
        .iter()
        .map(|&target| {
            let landing = block_count + split_blocks.len();
            let mut landing_insts: Vec<(ValueId, Inst)> = Vec::new();
            let args = merge_args(
                true,
                carried_locals,
                locals,
                local_types,
                value_types,
                &mut landing_insts,
            );
            split_blocks.push(BasicBlock {
                params: Vec::new(),
                insts: landing_insts,
                terminator: Some(Terminator::Jump {
                    target: BlockId(target as u32),
                    args,
                }),
            });
            landing
        })
        .collect();
    let Some(slot) = continuation_selector.filter(|_| landings.len() > 1) else {
        return landings[0];
    };
    let base = block_count + split_blocks.len();
    let mut pending: Vec<(ValueId, Inst)> = Vec::new();
    let selector = match locals.get(slot).copied().flatten() {
        Some(value) => value,
        None => {
            let zero = new_value(value_types, MirType::I32);
            pending.push((zero, zero_inst(MirType::I32)));
            zero
        }
    };
    for (index, &landing) in landings.iter().enumerate().take(landings.len() - 1) {
        let next = if index + 2 < landings.len() {
            base + index + 1
        } else {
            landings[landings.len() - 1]
        };
        let mut test_insts = core::mem::take(&mut pending);
        let expected = new_value(value_types, MirType::I32);
        test_insts.push((
            expected,
            Inst::ConstInt {
                ty: MirType::I32,
                value: index as i64,
            },
        ));
        let matched = new_value(value_types, MirType::I32);
        test_insts.push((
            matched,
            Inst::Compare {
                op: CmpOp::Eq,
                lhs: selector,
                rhs: expected,
            },
        ));
        split_blocks.push(BasicBlock {
            params: Vec::new(),
            insts: test_insts,
            terminator: Some(Terminator::Branch {
                cond: matched,
                if_true: BlockId(landing as u32),
                true_args: Vec::new(),
                if_false: BlockId(next as u32),
                false_args: Vec::new(),
            }),
        });
    }
    base
}

#[derive(Clone, Copy)]
struct FinallyExit {
    clause: usize,
    continuation_index: usize,
}

type FinallyExits = (Vec<Option<usize>>, Vec<Vec<FinallyExit>>, Vec<Vec<usize>>);

/// For each block, find its innermost protecting finally or fault and the finally handlers
/// its `leave` exits. Each handler resumes at the next outer handler or the target of the
/// leave (ECMA-335 6th ed III.3.46). Leaving a protected block does not run its fault handler
/// (I.12.4.2.6).
fn finally_exit_analysis(
    code: &[Instruction],
    blocks: &[(usize, usize)],
    finally_clauses: &[&EhClause],
    handler_blocks: &[usize],
) -> Result<FinallyExits, CilError> {
    let mut inner_first: Vec<usize> = (0..finally_clauses.len()).collect();
    inner_first.sort_by_key(|&i| {
        let range = finally_clauses[i].try_range;
        (range.start..range.end).len()
    });
    let mut protecting = Vec::with_capacity(blocks.len());
    let mut leaves = alloc::vec![Vec::new(); blocks.len()];
    let mut continuations = alloc::vec![Vec::new(); finally_clauses.len()];
    for (b, &(start, end)) in blocks.iter().enumerate() {
        let mut enclosing = inner_first
            .iter()
            .copied()
            .filter(|&i| {
                let range = finally_clauses[i].try_range;
                start < end && range.start as usize <= start && end <= range.end as usize
            })
            .peekable();
        let innermost = enclosing.peek().copied();
        protecting.push(innermost);
        if innermost.is_none() || !matches!(code[end - 1].opcode, Opcode::Leave | Opcode::LeaveS) {
            continue;
        }
        let Operand::Target(target) = code[end - 1].operand else {
            return Err(CilError::BadOperand);
        };
        let target_block = blocks
            .iter()
            .position(|&(s, e)| s < e && s == target as usize)
            .ok_or(CilError::UnsupportedControlFlow(ControlFlowGap::TargetNotBlockStart))?;
        let mut exited = enclosing
            .take_while(|&i| {
                let range = finally_clauses[i].try_range;
                !(range.start..range.end).contains(&target)
            })
            .filter(|&i| matches!(finally_clauses[i].kind, EhKind::Finally))
            .peekable();
        while let Some(clause) = exited.next() {
            let next = exited.peek().map_or(target_block, |&outer| handler_blocks[outer]);
            let targets = &mut continuations[clause];
            let continuation_index = targets.iter().position(|&t| t == next).unwrap_or_else(|| {
                targets.push(next);
                targets.len() - 1
            });
            leaves[b].push(FinallyExit { clause, continuation_index });
        }
    }
    Ok((protecting, leaves, continuations))
}

/// Builds the terminator for a finally handler's `endfinally`: branch on the tag the handler was
/// entered with, which is `passing`'s when the handler keeps one and the word in flight otherwise.
/// Zero means the finally ran on the NORMAL path, so it resumes at the pending leave target,
/// carrying the finally's locals through a landing block (a `Branch` edge carries no arguments).
/// Nonzero means an exception passed THROUGH the finally, so the search for its handler resumes at
/// the clauses enclosing this finally's own try -- [`eh_landing`] again, with `resume_*` naming that
/// outer region. When the try always throws there is no normal continuation and only that edge
/// exists.
///
/// The tag is what distinguishes the two ENTRIES: the same word that says "an exception is in
/// flight" says "you were entered by one". Those are not the same question. Propagating whenever
/// the tag is set answers the second with the first, which makes every intervening `finally`
/// CONSUME the exception, so a handler in the same frame never sees it. The entry test is what the
/// tag is read for here.
///
/// WHICH NORMAL EXIT this is, the tag does NOT say, and it cannot: a try can be left by a `break`,
/// a `return` and its own fall-through, each to a different place, while the tag carries one bit of
/// state for the whole clause. So the normal edge picks among `continuations` by the selector slot
/// ([`build_finally_resume`]). A single continuation per clause cannot express that choice -- it
/// has one target to offer, so every exit takes it.
#[allow(clippy::too_many_arguments)]
fn build_eh_endfinally(
    passing: Option<PassingException>,
    continuations: &[usize],
    continuation_selector: Option<usize>,
    resume_catches: &[usize],
    resume_finally: Option<usize>,
    catch_clauses: &[&EhClause],
    handler_block_of_clause: &[CatchTarget],
    finally_handler_block: &[usize],
    resolver: &dyn CallResolver,
    locals: &[Option<ValueId>],
    carried_locals: &[usize],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
    propagate_fixups: &mut Vec<usize>,
) -> Result<Terminator, CilError> {
    let in_flight_target = |value_types: &mut Vec<MirType>,
                            split_blocks: &mut Vec<BasicBlock>,
                            propagate_fixups: &mut Vec<usize>| {
        eh_landing(
            resume_catches,
            catch_clauses,
            handler_block_of_clause,
            resume_finally,
            finally_handler_block,
            resolver,
            locals,
            carried_locals,
            local_types,
            value_types,
            split_blocks,
            block_count,
            propagate_fixups,
        )
    };
    if continuations.is_empty() {
        if let Some(passing) = passing {
            passing.put_back(value_types, insts);
        }
        let landing = in_flight_target(value_types, split_blocks, propagate_fixups)?;
        return Ok(Terminator::Jump {
            target: BlockId(landing as u32),
            args: Vec::new(),
        });
    }
    let in_flight = match passing {
        Some(passing) => passing.tag,
        None => load_exception_word(G_EXCEPTION_TAG_OFFSET, MirType::I32, value_types, insts),
    };
    let landing = build_finally_resume(
        continuations,
        continuation_selector,
        locals,
        carried_locals,
        local_types,
        value_types,
        split_blocks,
        block_count,
    );
    let mut unwind = in_flight_target(value_types, split_blocks, propagate_fixups)?;
    if let Some(passing) = passing {
        let mut back = Vec::new();
        passing.put_back(value_types, &mut back);
        split_blocks.push(BasicBlock {
            params: Vec::new(),
            insts: back,
            terminator: Some(Terminator::Jump { target: BlockId(unwind as u32), args: Vec::new() }),
        });
        unwind = block_count + split_blocks.len() - 1;
    }
    Ok(Terminator::Branch {
        cond: in_flight,
        if_true: BlockId(unwind as u32),
        true_args: Vec::new(),
        if_false: BlockId(landing as u32),
        false_args: Vec::new(),
    })
}

/// The function's propagation block -- an exit that returns, leaving `g_exception_tag` set --
/// pushed and recorded for return-value fill-in the first time it is asked for, and returned as
/// is after that. Returns its block index.
fn push_propagate(
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
    propagate_fixups: &mut Vec<usize>,
) -> usize {
    if let Some(&index) = propagate_fixups.first() {
        return index;
    }
    let index = block_count + split_blocks.len();
    split_blocks.push(BasicBlock {
        params: Vec::new(),
        insts: Vec::new(),
        terminator: Some(Terminator::Return(None)),
    });
    propagate_fixups.push(index);
    index
}

/// Builds the terminator for a block ending in a branch. `fallthrough` is the
/// instruction index immediately after the block (the not-taken successor).
#[allow(clippy::too_many_arguments)]
fn build_branch(
    inst: &Instruction,
    fallthrough: usize,
    block_of: &impl Fn(usize) -> Option<usize>,
    takes_edge_params: &impl Fn(usize) -> bool,
    entry_args: &[ValueId],
    carried_locals: &[usize],
    stack: &mut Vec<ValueId>,
    locals: &[Option<ValueId>],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
) -> Result<Terminator, CilError> {
    let Operand::Target(target_instr) = &inst.operand else {
        return Err(CilError::BadOperand);
    };
    let target = block_of(*target_instr as usize).ok_or(CilError::UnsupportedControlFlow(
        ControlFlowGap::TargetNotBlockStart,
    ))?;

    match control_flow::branch_kind(inst.opcode) {
        Some(control_flow::BranchKind::Unconditional) => {
            let args = if target == 0 && !entry_args.is_empty() {
                entry_args.to_vec()
            } else {
                let mut args = merge_args(
                    takes_edge_params(target),
                    carried_locals,
                    locals,
                    local_types,
                    value_types,
                    insts,
                );
                if takes_edge_params(target) {
                    args.extend(stack.iter().copied());
                }
                args
            };
            Ok(Terminator::Jump {
                target: BlockId(target as u32),
                args,
            })
        }
        Some(control_flow::BranchKind::Conditional) => {
            let other = block_of(fallthrough).ok_or(CilError::UnsupportedControlFlow(
                ControlFlowGap::TargetNotBlockStart,
            ))?;
            let (cond, if_true, if_false) =
                build_condition(inst.opcode, target, other, stack, value_types, insts)?;
            let stack_args: Vec<ValueId> = stack.clone();
            let mut split = |block: usize| {
                split_edge_to_merge(
                    block,
                    takes_edge_params,
                    entry_args,
                    carried_locals,
                    locals,
                    local_types,
                    &stack_args,
                    value_types,
                    split_blocks,
                    block_count,
                )
            };
            let if_true = split(if_true);
            let if_false = split(if_false);
            Ok(Terminator::Branch {
                cond,
                if_true: BlockId(if_true as u32),
                true_args: Vec::new(),
                if_false: BlockId(if_false as u32),
                false_args: Vec::new(),
            })
        }
        None => Err(CilError::UnsupportedControlFlow(
            ControlFlowGap::UnknownBranchOpcode,
        )),
    }
}

/// Builds the terminator for a block ending in `switch`: a cascade of equality tests that
/// realizes the jump table, since MIR has no switch terminator. CIL `switch (t0, .., t_{N-1})`
/// pops an index (typed int32 / native int, treated unsigned for the range check) and branches
/// to `t_index` when `index < N`, else falls through to `fallthrough` (the default). The
/// equality cascade `index == 0 -> t0; index == 1 -> t1; ...; else default` matches that exactly:
/// an index outside `[0, N-1]` equals no case and reaches the default. The case-0 test is this
/// block's own terminator; tests for cases 1..N-1 become fresh param-less blocks chained through
/// their not-matched edge. Every case target and the default route through `split_edge_to_merge`,
/// so a merge target is still reached by a `Jump` that carries the locals (the switch block's
/// locals, shared by every arm -- `switch` reads but does not write locals).
#[allow(clippy::too_many_arguments)]
fn build_switch(
    inst: &Instruction,
    fallthrough: usize,
    block_of: &impl Fn(usize) -> Option<usize>,
    takes_edge_params: &impl Fn(usize) -> bool,
    entry_args: &[ValueId],
    carried_locals: &[usize],
    stack: &mut Vec<ValueId>,
    locals: &[Option<ValueId>],
    local_types: &[MirType],
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
) -> Result<Terminator, CilError> {
    let Operand::Switch(targets) = &inst.operand else {
        return Err(CilError::BadOperand);
    };
    let index = stack.pop().ok_or(CilError::StackUnderflow)?;
    let stack_args: Vec<ValueId> = stack.clone();

    let default = block_of(fallthrough).ok_or(CilError::UnsupportedControlFlow(
        ControlFlowGap::TargetNotBlockStart,
    ))?;
    let mut not_matched = split_edge_to_merge(
        default,
        takes_edge_params,
        entry_args,
        carried_locals,
        locals,
        local_types,
        &stack_args,
        value_types,
        split_blocks,
        block_count,
    );

    for case in (1..targets.len()).rev() {
        let target = block_of(targets[case] as usize).ok_or(CilError::UnsupportedControlFlow(
            ControlFlowGap::TargetNotBlockStart,
        ))?;
        let matched = split_edge_to_merge(
            target,
            takes_edge_params,
            entry_args,
            carried_locals,
            locals,
            local_types,
            &stack_args,
            value_types,
            split_blocks,
            block_count,
        );
        let test_block = block_count + split_blocks.len();
        let mut test_insts: Vec<(ValueId, Inst)> = Vec::new();
        let cond = emit_case_test(index, case as i64, value_types, &mut test_insts);
        split_blocks.push(BasicBlock {
            params: Vec::new(),
            insts: test_insts,
            terminator: Some(Terminator::Branch {
                cond,
                if_true: BlockId(matched as u32),
                true_args: Vec::new(),
                if_false: BlockId(not_matched as u32),
                false_args: Vec::new(),
            }),
        });
        not_matched = test_block;
    }

    let Some(&first) = targets.first() else {
        return Ok(Terminator::Jump {
            target: BlockId(not_matched as u32),
            args: Vec::new(),
        });
    };
    let target0 = block_of(first as usize).ok_or(CilError::UnsupportedControlFlow(
        ControlFlowGap::TargetNotBlockStart,
    ))?;
    let matched = split_edge_to_merge(
        target0,
        takes_edge_params,
        entry_args,
        carried_locals,
        locals,
        local_types,
        &stack_args,
        value_types,
        split_blocks,
        block_count,
    );
    let cond = emit_case_test(index, 0, value_types, insts);
    Ok(Terminator::Branch {
        cond,
        if_true: BlockId(matched as u32),
        true_args: Vec::new(),
        if_false: BlockId(not_matched as u32),
        false_args: Vec::new(),
    })
}

/// Emits `index == case` (one switch arm's selector equality) into `insts`, returning the
/// boolean result. The constant is typed to match the index so the compare's operands agree
/// (the index is int32 / native int, both `MirType::I32` on a 32-bit target).
fn emit_case_test(
    index: ValueId,
    case: i64,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    let index_ty = value_types
        .get(index.index())
        .copied()
        .unwrap_or(MirType::I32);
    let konst = new_value(value_types, index_ty);
    insts.push((
        konst,
        Inst::ConstInt {
            ty: index_ty,
            value: case,
        },
    ));
    let cond = new_value(value_types, MirType::I32);
    insts.push((
        cond,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: index,
            rhs: konst,
        },
    ));
    cond
}

/// If `block` is a merge, splits the critical edge into it: appends a fresh param-less block
/// that jumps to the merge carrying the branching block's `locals`, and returns its index.
/// Otherwise returns `block` unchanged. So a conditional branch never targets a merge directly.
///
/// Block 0 (the entry) is the one non-merge that still needs a split block when targeted: when a
/// back-edge makes it a loop header, its parameters are the arguments (`entry_args`), which a `Branch`
/// edge cannot carry, so the edge is routed through a split block that Jumps to block 0 re-passing them.
#[allow(clippy::too_many_arguments)]
fn split_edge_to_merge(
    block: usize,
    takes_edge_params: &impl Fn(usize) -> bool,
    entry_args: &[ValueId],
    carried_locals: &[usize],
    locals: &[Option<ValueId>],
    local_types: &[MirType],
    stack: &[ValueId],
    value_types: &mut Vec<MirType>,
    split_blocks: &mut Vec<BasicBlock>,
    block_count: usize,
) -> usize {
    // A loop sharing the method entry takes its original arguments on the back edge.
    let entry_loop_header = block == 0 && !entry_args.is_empty();
    if !takes_edge_params(block) && !entry_loop_header {
        return block;
    }
    let mut insts: Vec<(ValueId, Inst)> = Vec::new();
    let args = if entry_loop_header {
        entry_args.to_vec()
    } else {
        let mut args = merge_args(
            true,
            carried_locals,
            locals,
            local_types,
            value_types,
            &mut insts,
        );
        args.extend(stack.iter().copied());
        args
    };
    let index = block_count + split_blocks.len();
    split_blocks.push(BasicBlock {
        params: Vec::new(),
        insts,
        terminator: Some(Terminator::Jump {
            target: BlockId(block as u32),
            args,
        }),
    });
    index
}

/// Builds the condition value for a conditional branch and resolves which block is
/// the taken (`if_true`) and not-taken (`if_false`) successor. The compare-branches
/// (`beq`/`blt`/...) test two popped operands; `brtrue`/`brfalse` test one.
fn build_condition(
    op: Opcode,
    target: usize,
    fallthrough: usize,
    stack: &mut Vec<ValueId>,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> Result<(ValueId, usize, usize), CilError> {
    let compare_op = match op {
        Opcode::BeqS | Opcode::Beq => Some(CmpOp::Eq),
        Opcode::BneUnS | Opcode::BneUn => Some(CmpOp::Ne),
        Opcode::BgtS | Opcode::Bgt => Some(CmpOp::SignedGt),
        Opcode::BgtUnS | Opcode::BgtUn => Some(CmpOp::UnsignedGt),
        Opcode::BltS | Opcode::Blt => Some(CmpOp::SignedLt),
        Opcode::BltUnS | Opcode::BltUn => Some(CmpOp::UnsignedLt),
        Opcode::BgeS | Opcode::Bge => Some(CmpOp::SignedGe),
        Opcode::BgeUnS | Opcode::BgeUn => Some(CmpOp::UnsignedGe),
        Opcode::BleS | Opcode::Ble => Some(CmpOp::SignedLe),
        Opcode::BleUnS | Opcode::BleUn => Some(CmpOp::UnsignedLe),
        _ => None,
    };
    if let Some(cmpop) = compare_op {
        let rhs = stack.pop().ok_or(CilError::StackUnderflow)?;
        let lhs = stack.pop().ok_or(CilError::StackUnderflow)?;
        let cond = new_value(value_types, MirType::I32);
        insts.push((
            cond,
            Inst::Compare {
                op: cmpop,
                lhs,
                rhs,
            },
        ));
        return Ok((cond, target, fallthrough));
    }
    let mut value = stack.pop().ok_or(CilError::StackUnderflow)?;
    if value_types.get(value.index()) == Some(&MirType::I64) {
        let zero = new_value(value_types, MirType::I64);
        insts.push((
            zero,
            Inst::ConstInt {
                ty: MirType::I64,
                value: 0,
            },
        ));
        let nonzero = new_value(value_types, MirType::I32);
        insts.push((
            nonzero,
            Inst::Compare {
                op: CmpOp::Ne,
                lhs: value,
                rhs: zero,
            },
        ));
        value = nonzero;
    }
    match op {
        Opcode::BrtrueS | Opcode::Brtrue => Ok((value, target, fallthrough)),
        Opcode::BrfalseS | Opcode::Brfalse => Ok((value, fallthrough, target)),
        _ => Err(CilError::Unsupported(op)),
    }
}

/// Whether an instruction of `code` names argument `index`: loads it, stores it, or takes its address.
/// A body for which this is false cannot observe the value passed in that argument.
pub(crate) fn names_argument(code: &[Instruction], index: u16) -> bool {
    code.iter().any(|instruction| match instruction.opcode {
        Opcode::Ldarg0 => index == 0,
        Opcode::Ldarg1 => index == 1,
        Opcode::Ldarg2 => index == 2,
        Opcode::Ldarg3 => index == 3,
        Opcode::LdargS
        | Opcode::Ldarg
        | Opcode::StargS
        | Opcode::Starg
        | Opcode::LdargaS
        | Opcode::Ldarga => matches!(instruction.operand, Operand::Variable(n) if n == index),
        _ => false,
    })
}

/// Scans a method body for the highest argument and local slot it references, to
/// size the entry parameters and the locals table.
fn scan_slots(code: &[Instruction]) -> (usize, usize) {
    let mut args = 0usize;
    let mut locals = 0usize;
    for instruction in code {
        match instruction.opcode {
            Opcode::Ldarg0 => args = args.max(1),
            Opcode::Ldarg1 => args = args.max(2),
            Opcode::Ldarg2 => args = args.max(3),
            Opcode::Ldarg3 => args = args.max(4),
            Opcode::LdargS
            | Opcode::Ldarg
            | Opcode::StargS
            | Opcode::Starg
            | Opcode::LdargaS
            | Opcode::Ldarga => {
                if let Operand::Variable(n) = &instruction.operand {
                    args = args.max(*n as usize + 1);
                }
            }
            Opcode::Ldloc0 | Opcode::Stloc0 => locals = locals.max(1),
            Opcode::Ldloc1 | Opcode::Stloc1 => locals = locals.max(2),
            Opcode::Ldloc2 | Opcode::Stloc2 => locals = locals.max(3),
            Opcode::Ldloc3 | Opcode::Stloc3 => locals = locals.max(4),
            Opcode::LdlocS
            | Opcode::Ldloc
            | Opcode::StlocS
            | Opcode::Stloc
            | Opcode::LdlocaS
            | Opcode::Ldloca => {
                if let Operand::Variable(n) = &instruction.operand {
                    locals = locals.max(*n as usize + 1);
                }
            }
            _ => {}
        }
    }
    (args, locals)
}

/// Pushes the value currently in argument slot `index`.
fn push_arg(args: &[ValueId], stack: &mut Vec<ValueId>, index: usize) -> Result<(), CilError> {
    let value = *args.get(index).ok_or(CilError::BadOperand)?;
    stack.push(value);
    Ok(())
}

/// Pushes the value of argument `index`. A memory-backed argument (its address is taken, so it
/// lives in an entry-laid one-cell value type) reads its cell with a `FieldLoad` at offset 0, typed by the
/// argument's declared type; any other argument pushes its incoming SSA value directly ([`push_arg`]), or a copy of it.
///
/// The value of a structure is its storage. Where the method changes the argument while the value waits on the stack,
/// `copied` keeps the value what it was: `F(p, p.Raise())` passes `p` as it was before the call of `Raise` (ECMA-334 2nd ed
/// 14.4.1, Argument lists).
#[allow(clippy::too_many_arguments)]
fn read_arg(
    arg_cells: &[Option<ValueId>],
    promoted: &[Option<usize>],
    copied: bool,
    value_types: &mut Vec<MirType>,
    args: &[ValueId],
    locals: &mut [Option<ValueId>],
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    index: usize,
) -> Result<(), CilError> {
    if let Some(pidx) = promoted.get(index).copied().flatten() {
        return push_local(value_types, locals, stack, insts, pidx);
    }
    let Some(cell) = arg_cells.get(index).copied().flatten() else {
        push_arg(args, stack, index)?;
        if copied && let Some(top) = stack.last_mut() {
            let copy = new_value(value_types, value_types[top.index()]);
            insts.push((copy, Inst::CopyStruct { src: *top }));
            *top = copy;
        }
        return Ok(());
    };
    let elem = *value_types
        .get(args[index].index())
        .ok_or(CilError::BadOperand)?;
    let result = new_value(value_types, elem);
    insts.push((
        result,
        Inst::FieldLoad {
            base: cell,
            offset: 0,
        },
    ));
    stack.push(result);
    Ok(())
}

/// Stores the stack top into argument `index` (`starg`). A reference goes to the local that stands for its argument. Every other
/// argument that a method writes has a cell in memory, and the write goes through it (a `FieldStore` at offset 0), so that it is
/// visible through any `&arg`-derived pointer. An argument with neither is a value threaded from the entry and no slot, so a store
/// to it is unsupported.
#[allow(clippy::too_many_arguments)]
fn write_arg(
    arg_cells: &[Option<ValueId>],
    promoted: &[Option<usize>],
    value_types: &mut Vec<MirType>,
    locals: &mut [Option<ValueId>],
    stack: &mut Vec<ValueId>,
    local_types: &[MirType],
    insts: &mut Vec<(ValueId, Inst)>,
    index: usize,
    narrow: Option<ConvKind>,
) -> Result<(), CilError> {
    narrow_stack_top(value_types, stack, insts, narrow)?;
    if let Some(pidx) = promoted.get(index).copied().flatten() {
        return store_local(value_types, locals, stack, local_types, insts, pidx);
    }
    let Some(cell) = arg_cells.get(index).copied().flatten() else {
        return Err(CilError::Unsupported(Opcode::Starg));
    };
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    let placeholder = new_value(value_types, MirType::I32);
    insts.push((
        placeholder,
        Inst::FieldStore {
            base: cell,
            offset: 0,
            value,
        },
    ));
    Ok(())
}

/// Pushes the value in local slot `index`, materializing a zero for a local read
/// before it is stored (CIL zero-initializes locals).
fn push_local(
    value_types: &mut Vec<MirType>,
    locals: &mut [Option<ValueId>],
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    index: usize,
) -> Result<(), CilError> {
    let slot = locals.get_mut(index).ok_or(CilError::BadOperand)?;
    let value = match *slot {
        Some(value) => value,
        None => {
            let zero = new_value(value_types, MirType::I32);
            insts.push((
                zero,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: 0,
                },
            ));
            *slot = Some(zero);
            zero
        }
    };
    stack.push(value);
    Ok(())
}

/// Stores the stack top into local slot `index`.
/// Retypes a one-word value to `NativeInt`: a CONSTANT is simply re-emitted at the native type
/// (nothing to reinterpret, and a real reference is never a constant, so this cannot quietly
/// untrack one), and anything else takes a [`ConvKind::ToNativeInt`].
///
/// Re-emitting rather than converting is not only cheaper -- it keeps a constant VISIBLE as one to
/// the passes that fold buffer sizes and shift counts.
///
/// **This is the point at which the collector stops tracking the word**, so it is deliberately not
/// applied by inference anywhere: only where the CIL says a pointer is being formed -- an explicit
/// `conv.i`/`conv.u`, or an assignment into a local the metadata DECLARES as `T*`.
fn to_native_int(
    value: ValueId,
    value_types: &mut Vec<MirType>,
    insts: &mut Vec<(ValueId, Inst)>,
) -> ValueId {
    if let Some((_, Inst::ConstInt { value: konst, .. })) =
        insts.iter().find(|(id, _)| *id == value)
    {
        let konst = *konst;
        let retyped = new_value(value_types, MirType::NativeInt);
        insts.push((
            retyped,
            Inst::ConstInt {
                ty: MirType::NativeInt,
                value: konst,
            },
        ));
        return retyped;
    }
    let native = new_value(value_types, MirType::NativeInt);
    insts.push((
        native,
        Inst::Convert {
            value,
            kind: ConvKind::ToNativeInt,
        },
    ));
    native
}

fn store_local(
    value_types: &mut Vec<MirType>,
    locals: &mut [Option<ValueId>],
    stack: &mut Vec<ValueId>,
    local_types: &[MirType],
    insts: &mut Vec<(ValueId, Inst)>,
    index: usize,
) -> Result<(), CilError> {
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    let stored = if matches!(
        value_types.get(value.index()),
        Some(MirType::ValueType { .. })
    ) {
        let ty = value_types[value.index()];
        let copy = new_value(value_types, ty);
        insts.push((copy, Inst::CopyStruct { src: value }));
        copy
    } else if local_types.get(index) == Some(&MirType::NativeInt)
        && matches!(
            value_types.get(value.index()),
            Some(MirType::ObjectRef | MirType::ManagedPtr | MirType::I32)
        )
    {
        to_native_int(value, value_types, insts)
    } else if local_types.get(index) == Some(&MirType::ManagedPtr)
        && value_types[value.index()] == MirType::NativeInt
        && insts.iter().rev().any(|(id, inst)| {
            *id == value && matches!(inst, Inst::ConstInt { value: 0, .. })
        })
    {
        // A fixed statement releases its pin when it ends (ECMA-334 2nd ed 25.6), which csc
        // and lcsc emit as a store of a native zero. The empty root still has the local's
        // declared type on every outgoing edge.
        let cleared = new_value(value_types, MirType::ManagedPtr);
        insts.push((cleared, zero_inst(MirType::ManagedPtr)));
        cleared
    } else {
        value
    };
    *locals.get_mut(index).ok_or(CilError::BadOperand)? = Some(stored);
    Ok(())
}

/// Identify locals whose addresses need stable storage (ECMA-335 6th ed III.3.44).
/// A struct address used only to initialize the local or read a field within the
/// same block can stay implicit.
fn mark_addressed_locals(
    code: &[Instruction],
    local_types: &[MirType],
    mem_elem: &mut [Option<MirType>],
) {
    for (i, inst) in code.iter().enumerate() {
        let (Opcode::Ldloca | Opcode::LdlocaS, Operand::Variable(n)) = (inst.opcode, &inst.operand)
        else {
            continue;
        };
        let n = usize::from(*n);
        let Some(&ty) = local_types.get(n) else {
            continue;
        };
        let needs_home = match ty {
            MirType::ValueType { .. } => !matches!(
                code.get(i + 1).map(|next| next.opcode),
                Some(Opcode::Initobj | Opcode::Ldfld)
            ),
            MirType::ObjectRef => true,
            _ => is_cell_backable(ty),
        };
        if needs_home {
            mem_elem[n] = Some(ty);
        }
    }
}

fn is_scalar_local_cell(mem_elem: &[Option<MirType>], slot: usize) -> bool {
    mem_elem
        .get(slot)
        .copied()
        .flatten()
        .is_some_and(|ty| !matches!(ty, MirType::ValueType { .. }))
}

/// Load a local's value. A load from mutable storage takes a snapshot so a later
/// write cannot change a value already on the evaluation stack (ECMA-335 6th ed III.3.43).
#[allow(clippy::too_many_arguments)]
fn read_local(
    mem_elem: &[Option<MirType>],
    value_types: &mut Vec<MirType>,
    locals: &mut [Option<ValueId>],
    local_types: &[MirType],
    args: &[ValueId],
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    index: usize,
) -> Result<(), CilError> {
    let Some(elem) = mem_elem.get(index).copied().flatten() else {
        return push_local(value_types, locals, stack, insts, index);
    };
    let cell = addr_base(
        AddrOf::Local(index),
        locals,
        local_types,
        args,
        value_types,
        insts,
    )?;
    let result = new_value(value_types, elem);
    insts.push((
        result,
        Inst::FieldLoad {
            base: cell,
            offset: 0,
        },
    ));
    stack.push(result);
    Ok(())
}

/// Assign the stack top to the local. For an addressable local, write the value
/// into the same storage that an earlier `ldloca` exposed (ECMA-335 6th ed III.3.63 and
/// III.3.44).
#[allow(clippy::too_many_arguments)]
fn write_local(
    mem_elem: &[Option<MirType>],
    value_types: &mut Vec<MirType>,
    locals: &mut [Option<ValueId>],
    local_types: &[MirType],
    args: &[ValueId],
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    index: usize,
    narrow: Option<ConvKind>,
) -> Result<(), CilError> {
    narrow_stack_top(value_types, stack, insts, narrow)?;
    if mem_elem.get(index).copied().flatten().is_none() {
        return store_local(value_types, locals, stack, local_types, insts, index);
    }
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    let cell = addr_base(
        AddrOf::Local(index),
        locals,
        local_types,
        args,
        value_types,
        insts,
    )?;
    let placeholder = new_value(value_types, MirType::I32);
    insts.push((
        placeholder,
        Inst::FieldStore {
            base: cell,
            offset: 0,
            value,
        },
    ));
    Ok(())
}

/// Truncate the value about to be stored to a slot's DECLARED short-integer width -- ECMA-335
/// III.1.1.1 case (1), which puts the truncation on the CLI rather than on the producer.
///
/// ONE PLACE FOR BOTH POSITIONS: every `stloc` form reaches [`write_local`] and every `starg` form
/// reaches [`write_arg`], so applying it at the top of each is the whole rule, and neither can gain
/// a case the other misses.
///
/// **THE SIGNED KINDS TRUNCATE AND SIGN-EXTEND BACK, WHICH IS WHY LOADING NEEDS NOTHING.** An
/// `sbyte` local assigned 128 ends up holding -128 across its full 32-bit slot, so the slot stays
/// canonical and III.1.1.1 case (2) -- sign-extend on load -- has nothing left to reconstruct.
///
/// Applied only to a 32-bit stack value. A short-integer slot can only legitimately be assigned one;
/// a wider value means the producer omitted a conversion CIL requires, and narrowing it here would
/// build a mixed-width `Convert` the backends cannot lower. Leaving it alone keeps that a visible
/// verifier question rather than a malformed instruction.
fn narrow_stack_top(
    value_types: &mut Vec<MirType>,
    stack: &mut Vec<ValueId>,
    insts: &mut Vec<(ValueId, Inst)>,
    narrow: Option<ConvKind>,
) -> Result<(), CilError> {
    let Some(kind) = narrow else {
        return Ok(());
    };
    let top = *stack.last().ok_or(CilError::StackUnderflow)?;
    if value_types.get(top.index()) != Some(&MirType::I32) {
        return Ok(());
    }
    let value = stack.pop().ok_or(CilError::StackUnderflow)?;
    let narrowed = new_value(value_types, MirType::I32);
    insts.push((narrowed, Inst::Convert { value, kind }));
    stack.push(narrowed);
    Ok(())
}

/// Control-flow graph analysis over a CIL instruction stream: basic-block
/// discovery and predecessors, consumed by the lowering's abstract interpreter.
mod control_flow {
    use alloc::vec;
    use alloc::vec::Vec;

    use alloc::collections::BTreeSet;
    use lamella_cil::{EhClause, EhKind, Instruction, Opcode, Operand};
    use lamella_ir::MirType;

    #[test]
    fn lowers_unsigned_less_than() {
        use super::*;
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI4M1),
                Instruction::simple(Opcode::LdcI45),
                Instruction::simple(Opcode::CltUn),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).expect("lower clt.un");
        assert!(
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(
                    i,
                    Inst::Compare {
                        op: CmpOp::UnsignedLt,
                        ..
                    }
                ))
        );
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn lowers_sub_word_indirect_load_store() {
        use super::*;
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::StindI1),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::StindI2),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdindI1),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdindU1),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdindU2),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).expect("lower sub-word stind/ldind");
        let stores: Vec<u32> = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|(_, i)| match i {
                Inst::Store { width, .. } => Some(*width),
                _ => None,
            })
            .collect();
        let loads: Vec<(u32, bool)> = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|(_, i)| match i {
                Inst::Load { width, signed, .. } => Some((*width, *signed)),
                _ => None,
            })
            .collect();
        assert_eq!(stores, vec![1, 2]);
        assert_eq!(loads, vec![(1, true), (1, false), (2, false)]);
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn lowers_block_copy_and_fill() {
        use super::*;
        let body = MethodBodyImage {
            max_stack: 3,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Cpblk),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Initblk),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).expect("lower cpblk/initblk");
        let insts: Vec<&Inst> = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .map(|(_, i)| i)
            .collect();
        assert!(
            insts.iter().any(|i| matches!(i, Inst::CopyBlock { .. })),
            "cpblk -> CopyBlock"
        );
        assert!(
            insts.iter().any(|i| matches!(i, Inst::FillBlock { .. })),
            "initblk -> FillBlock"
        );
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn lowers_struct_field_access() {
        use super::*;
        use lamella_token::Token;
        struct Fields;
        impl CallResolver for Fields {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn field_offset(&self, op: &Operand) -> Option<u32> {
                match op {
                    Operand::Token(t) if (t.0 & 0x00FF_FFFF) == 1 => Some(0),
                    Operand::Token(t) if (t.0 & 0x00FF_FFFF) == 2 => Some(4),
                    _ => None,
                }
            }
            fn value_type_cell(&self, _: &Operand) -> Option<(u32, lamella_ir::RefWords, u32)> {
                Some((8, lamella_ir::RefWords::NONE, 4))
            }
        }
        let field = |row| Operand::Token(Token::new(0x04, row));
        let ty = Operand::Token(Token::new(0x02, 1));
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Initobj, ty),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::simple(Opcode::LdcI43),
                Instruction::new(Opcode::Stfld, field(1)),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::simple(Opcode::LdcI45),
                Instruction::new(Opcode::Stfld, field(2)),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Ldfld, field(1)),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Ldfld, field(2)),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::LdcI48),
                Instruction::simple(Opcode::Ceq),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let point = MirType::ValueType {
            handle: lamella_ir::TypeHandle(0),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let (func, _) = lower_method_typed(&body, &Fields, &[], &[point], Returns::FromBody, Narrowing::default()).unwrap();
        let insts: Vec<_> = func.blocks[0].insts.iter().map(|(_, i)| i).collect();
        assert!(insts.iter().any(|i| matches!(i, Inst::InitStruct)));
        assert!(insts.iter().any(|i| matches!(i, Inst::FieldStore { .. })));
        assert!(insts.iter().any(|i| matches!(i, Inst::FieldLoad { .. })));
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    /// Whether an opcode is a branch and, if so, whether it also falls through.
    #[derive(Clone, Copy)]
    pub enum BranchKind {
        /// `br`/`leave`: control always leaves to the target.
        Unconditional,
        /// `brtrue`/`beq`/...: control goes to the target or falls through.
        Conditional,
    }

    /// Classifies an opcode's control flow; `None` if it is not a branch.
    pub fn branch_kind(op: Opcode) -> Option<BranchKind> {
        match op {
            Opcode::Br | Opcode::BrS | Opcode::Leave | Opcode::LeaveS => {
                Some(BranchKind::Unconditional)
            }
            Opcode::BrtrueS
            | Opcode::Brtrue
            | Opcode::BrfalseS
            | Opcode::Brfalse
            | Opcode::BeqS
            | Opcode::Beq
            | Opcode::BgeS
            | Opcode::Bge
            | Opcode::BgtS
            | Opcode::Bgt
            | Opcode::BleS
            | Opcode::Ble
            | Opcode::BltS
            | Opcode::Blt
            | Opcode::BneUnS
            | Opcode::BneUn
            | Opcode::BgeUnS
            | Opcode::BgeUn
            | Opcode::BgtUnS
            | Opcode::BgtUn
            | Opcode::BleUnS
            | Opcode::BleUn
            | Opcode::BltUnS
            | Opcode::BltUn => Some(BranchKind::Conditional),
            _ => None,
        }
    }

    /// Whether an opcode ends control flow with no fall-through. `endfinally` ends a finally
    /// handler -- control resumes at the pending leave target or the unwind, never the next
    /// instruction -- so it is a block terminator like `ret`/`throw`.
    fn is_return(op: Opcode) -> bool {
        matches!(
            op,
            Opcode::Ret | Opcode::Throw | Opcode::Rethrow | Opcode::Endfinally | Opcode::Endfilter
        )
    }

    /// The range a checked opcode holds its one operand to, raising OverflowException outside it, or
    /// `None` for an opcode that tests none: `(lo, hi, unsigned_source)`. For a checked conversion
    /// (`conv.ovf.*`) `lo` is the target's inclusive minimum and `hi` its inclusive maximum, or `None`
    /// for `u64`, whose maximum does not fit an `i64`. `unsigned_source` marks the `.un` family, which
    /// reads its source unsigned, so it has no lower bound and compares its upper one unsigned. The
    /// native `.un` forms target a 32-bit native int here, so they share the `i4`/`u4` ranges;
    /// `conv.ovf.u8.un` holds any unsigned source, so it has none.
    ///
    /// `newarr` is the one opcode here that converts nothing: ECMA-335 III.4.20 raises
    /// OverflowException when its element count is below 0, which is this test with no upper bound.
    ///
    /// Block discovery makes every opcode with a range a leader, and the trap lowering takes its bounds
    /// from the same answer, so an opcode cannot be one without the other.
    pub fn checked_range(op: Opcode) -> Option<(i64, Option<i64>, bool)> {
        Some(match op {
            Opcode::Newarr => (0, None, false),
            Opcode::ConvOvfI1 => (-128, Some(127), false),
            Opcode::ConvOvfU1 => (0, Some(255), false),
            Opcode::ConvOvfI2 => (-32768, Some(32767), false),
            Opcode::ConvOvfU2 => (0, Some(65535), false),
            Opcode::ConvOvfI4 | Opcode::ConvOvfI => (i64::from(i32::MIN), Some(i64::from(i32::MAX)), false),
            Opcode::ConvOvfU4 | Opcode::ConvOvfU => (0, Some(i64::from(u32::MAX)), false),
            Opcode::ConvOvfI8 => (i64::MIN, Some(i64::MAX), false),
            Opcode::ConvOvfU8 => (0, None, false),
            Opcode::ConvOvfI1Un => (0, Some(127), true),
            Opcode::ConvOvfU1Un => (0, Some(255), true),
            Opcode::ConvOvfI2Un => (0, Some(32767), true),
            Opcode::ConvOvfU2Un => (0, Some(65535), true),
            Opcode::ConvOvfI4Un | Opcode::ConvOvfIUn => (0, Some(i64::from(i32::MAX)), true),
            Opcode::ConvOvfU4Un | Opcode::ConvOvfUUn => (0, Some(i64::from(u32::MAX)), true),
            Opcode::ConvOvfI8Un => (0, Some(i64::MAX), true),
            _ => return None,
        })
    }

    /// Whether an opcode is a bounds-checked array element LOAD -- one that raises
    /// `IndexOutOfRangeException` on an out-of-range index. The lowering hoists a bounds check ahead
    /// of these (inside a protected try) so the trap can route to a handler.
    pub fn is_may_trap_load(op: Opcode) -> bool {
        matches!(
            op,
            Opcode::LdelemI1
                | Opcode::LdelemU1
                | Opcode::LdelemI2
                | Opcode::LdelemU2
                | Opcode::LdelemI4
                | Opcode::LdelemU4
                | Opcode::LdelemI8
                | Opcode::LdelemR4
                | Opcode::LdelemR8
                | Opcode::LdelemI
                | Opcode::LdelemRef
                | Opcode::Ldelema
                | Opcode::Ldelem
        )
    }

    /// Whether an opcode is a bounds-checked array element STORE -- like a load it raises
    /// `IndexOutOfRangeException` out of range, but takes three operands (array, index, value) and
    /// leaves no result.
    pub fn is_may_trap_store(op: Opcode) -> bool {
        matches!(
            op,
            Opcode::StelemI1
                | Opcode::StelemI2
                | Opcode::StelemI4
                | Opcode::StelemI8
                | Opcode::StelemR4
                | Opcode::StelemR8
                | Opcode::StelemI
                | Opcode::StelemRef
                | Opcode::Stelem
        )
    }

    /// Whether an opcode is a bounds-checked array element access (load or store), so the lowering
    /// hoists a bounds check ahead of it.
    pub fn is_may_trap_access(op: Opcode) -> bool {
        is_may_trap_load(op) || is_may_trap_store(op)
    }

    /// A reference store checks assignability. A writable address checks identity.
    /// The `readonly.` prefix suppresses the address type check (ECMA-335 6th ed III.2.3).
    pub(super) fn array_type_check(
        code: &[Instruction],
        index: usize,
        is_reference_element: &dyn Fn(&Operand) -> bool,
    ) -> Option<super::TrapKind> {
        let inst = &code[index];
        match inst.opcode {
            Opcode::StelemRef => Some(super::TrapKind::BoundsThenArrayStore),
            Opcode::Stelem if is_reference_element(&inst.operand) => Some(super::TrapKind::BoundsThenArrayStore),
            Opcode::Ldelema if is_reference_element(&inst.operand)
                && !code[..index].last().is_some_and(|prefix| prefix.opcode == Opcode::Readonly) =>
            {
                Some(super::TrapKind::BoundsThenArrayAddress(inst.operand.clone()))
            }
            _ => None,
        }
    }

    /// The field-access opcodes that reach their field THROUGH A BASE ON THE STACK, so a null base
    /// dereferences: `ldfld`, `stfld` and `ldflda`.
    ///
    /// `ldflda` BELONGS HERE AND WAS MISSING, WHICH IS NOT A SMALL DIFFERENCE. It is what `ref o.F`
    /// compiles to, and its failure is the worst kind this backend has: the address came back, the
    /// callee wrote through it, and a word in low memory changed with no fault and no exception --
    /// measured as RAN 1 on ARM, in a local try and in a handler-less callee alike, while RISC-V took
    /// a store access fault instead of raising.
    ///
    /// Membership alone does not make an access a null candidate: pair it with
    /// `field_on_reference_type`, since only a field declared on a reference type has a base that can
    /// be null.
    pub fn is_field_access(op: Opcode) -> bool {
        matches!(op, Opcode::Ldfld | Opcode::Stfld | Opcode::Ldflda)
    }

    /// Whether this opcode pushes an `int32` CONSTANT -- the whole `ldc.i4` family, short forms and
    /// all. Used to recognize the dimension push in front of an `array.GetLength(<constant>)`.
    pub fn pushes_i4_constant(op: Opcode) -> bool {
        matches!(
            op,
            Opcode::LdcI4M1
                | Opcode::LdcI40
                | Opcode::LdcI41
                | Opcode::LdcI42
                | Opcode::LdcI43
                | Opcode::LdcI44
                | Opcode::LdcI45
                | Opcode::LdcI46
                | Opcode::LdcI47
                | Opcode::LdcI48
                | Opcode::LdcI4S
                | Opcode::LdcI4
        )
    }

    /// Whether an opcode is a divide or a remainder that raises `DivideByZeroException` -- an integer
    /// one. `divisor` is the type on top of the evaluation stack as the instruction runs, which for
    /// these opcodes is the divisor's. A float divide answers an infinity or a NaN and raises nothing.
    pub fn is_integer_divide(op: Opcode, divisor: MirType) -> bool {
        matches!(op, Opcode::Div | Opcode::DivUn | Opcode::Rem | Opcode::RemUn)
            && !matches!(divisor, MirType::F32 | MirType::F64)
    }

    /// The instruction indices control can reach from the terminator at `index`.
    pub fn successors(inst: &Instruction, index: usize) -> Vec<usize> {
        let mut out = Vec::new();
        match branch_kind(inst.opcode) {
            Some(BranchKind::Unconditional) => {
                if let Operand::Target(t) = &inst.operand {
                    out.push(*t as usize);
                }
            }
            Some(BranchKind::Conditional) => {
                if let Operand::Target(t) = &inst.operand {
                    out.push(*t as usize);
                }
                out.push(index + 1);
            }
            None => {
                if inst.opcode == Opcode::Switch {
                    if let Operand::Switch(targets) = &inst.operand {
                        for &t in targets.iter() {
                            out.push(t as usize);
                        }
                    }
                    out.push(index + 1);
                } else if !is_return(inst.opcode) {
                    out.push(index + 1);
                }
            }
        }
        out
    }

    /// Partitions a method's CIL into basic blocks, as `[start, end)` index ranges.
    /// Leaders are instruction 0, every branch target, the instruction after a branch or a
    /// return, and every exception-region boundary (a try/handler/filter start or end), so a
    /// protected region and its handler are clean block boundaries the EH lowering can map.
    /// `top_of_stack` is the type on top of the evaluation stack as each instruction runs -- one past
    /// its end reads as `I32` -- and it is what tells an integer divide, a trap leader inside a catch
    /// try, from a float one, which raises nothing.
    pub fn discover_blocks(
        code: &[Instruction],
        handlers: &[EhClause],
        is_reference_field: &dyn Fn(&Operand) -> bool,
        is_rectangular_accessor: &dyn Fn(&Operand) -> bool,
        is_array_length_read: &dyn Fn(&Operand) -> bool,
        is_reference_element: &dyn Fn(&Operand) -> bool,
        top_of_stack: &[MirType],
        in_filter: bool,
    ) -> Vec<(usize, usize)> {
        let mut leaders: BTreeSet<usize> = BTreeSet::new();
        leaders.insert(0);
        for (i, inst) in code.iter().enumerate() {
            if branch_kind(inst.opcode).is_some() {
                if let Operand::Target(t) = &inst.operand {
                    leaders.insert(*t as usize);
                }
                leaders.insert(i + 1);
            } else if inst.opcode == Opcode::Switch {
                if let Operand::Switch(targets) = &inst.operand {
                    for &t in targets.iter() {
                        leaders.insert(t as usize);
                    }
                }
                leaders.insert(i + 1);
            } else if is_return(inst.opcode) {
                leaders.insert(i + 1);
            }
        }
        for clause in handlers {
            leaders.insert(clause.try_range.start as usize);
            leaders.insert(clause.try_range.end as usize);
            leaders.insert(clause.handler_range.start as usize);
            leaders.insert(clause.handler_range.end as usize);
            if let EhKind::Filter { filter_start } = clause.kind {
                leaders.insert(filter_start as usize);
            }
        }
        for (i, inst) in code.iter().enumerate() {
            let is_field_null_deref =
                is_field_access(inst.opcode) && is_reference_field(&inst.operand);
            let is_length_null_deref = inst.opcode == Opcode::Ldlen;
            let is_rectangular = matches!(inst.opcode, Opcode::Call | Opcode::Callvirt)
                && is_rectangular_accessor(&inst.operand);
            let is_cast = matches!(
                inst.opcode,
                Opcode::Unbox | Opcode::UnboxAny | Opcode::Castclass
            );
            let is_array_length = pushes_i4_constant(inst.opcode)
                && code.get(i + 1).is_some_and(|next| {
                    matches!(next.opcode, Opcode::Call | Opcode::Callvirt)
                        && is_array_length_read(&next.operand)
                });
            let is_div_rem = is_integer_divide(
                inst.opcode,
                top_of_stack.get(i).copied().unwrap_or(MirType::I32),
            );
            let is_overflow = matches!(
                inst.opcode,
                Opcode::AddOvf
                    | Opcode::AddOvfUn
                    | Opcode::SubOvf
                    | Opcode::SubOvfUn
                    | Opcode::MulOvf
                    | Opcode::MulOvfUn
            );
            let is_range_checked = checked_range(inst.opcode).is_some();
            // A fault in a filter is a false result, including a failed
            // check that would otherwise trap inline.
            let in_protected_try = in_filter || handlers.iter().any(|clause| {
                (clause.try_range.start as usize..clause.try_range.end as usize).contains(&i)
            });
            let checks_element_type = array_type_check(code, i, is_reference_element).is_some();
            if ((is_may_trap_access(inst.opcode)
                || is_field_null_deref
                || is_length_null_deref
                || is_array_length
                || is_div_rem
                || is_rectangular)
                && in_protected_try)
                || is_cast
                || is_range_checked
                || is_overflow
                || checks_element_type
            {
                leaders.insert(i);
            }
        }
        let starts: Vec<usize> = leaders.into_iter().filter(|&l| l < code.len()).collect();
        starts
            .iter()
            .enumerate()
            .map(|(idx, &start)| (start, starts.get(idx + 1).copied().unwrap_or(code.len())))
            .collect()
    }

    /// The predecessor block indices of each block.
    pub fn predecessors(code: &[Instruction], blocks: &[(usize, usize)]) -> Vec<Vec<usize>> {
        let block_of = |instr: usize| blocks.iter().position(|&(s, e)| instr >= s && instr < e);
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); blocks.len()];
        for (b, &(_, end)) in blocks.iter().enumerate() {
            let Some(last) = end.checked_sub(1) else {
                continue;
            };
            let Some(inst) = code.get(last) else { continue };
            for succ in successors(inst, last) {
                if let Some(target) = block_of(succ) {
                    if !preds[target].contains(&b) {
                        preds[target].push(b);
                    }
                }
            }
        }
        preds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_substituted_pointer_result_is_distinct_from_a_native_integer() {
        use lamella_metadata::{SigType, parse_method};
        let owner = parse_method(&[0, 0, 0x13, 0]).unwrap();
        let method = parse_method(&[0x10, 1, 0, 0x1e, 0]).unwrap();
        for (arg, result) in [
            (SigType::Pointer(Box::new(SigType::I4)), Returns::Pointer),
            (SigType::IntPtr, Returns::Value(MirType::NativeInt)),
        ] {
            let args = core::slice::from_ref(&arg);
            let native = |_: &SigType| Ok::<_, ()>(MirType::NativeInt);
            assert_eq!(Returns::declared_in(Some(&owner), args, &[], native), Ok(result));
            assert_eq!(Returns::declared_in(Some(&method), &[], args, native), Ok(result));
        }
    }

    #[test]
    fn names_argument_sees_a_load_a_store_and_an_address_of_that_argument_only() {
        let simple = |opcode| [Instruction::simple(opcode), Instruction::simple(Opcode::Ret)];
        assert!(!names_argument(&[Instruction::simple(Opcode::Ret)], 0));
        assert!(names_argument(&simple(Opcode::Ldarg0), 0));
        assert!(!names_argument(&simple(Opcode::Ldarg0), 1));
        for (opcode, index) in [
            (Opcode::Ldarg1, 1),
            (Opcode::Ldarg2, 2),
            (Opcode::Ldarg3, 3),
        ] {
            assert!(names_argument(&simple(opcode), index));
            assert!(!names_argument(&simple(opcode), 0));
        }
        for opcode in [
            Opcode::LdargS,
            Opcode::Ldarg,
            Opcode::StargS,
            Opcode::Starg,
            Opcode::LdargaS,
            Opcode::Ldarga,
        ] {
            let at = |n| [Instruction::new(opcode, Operand::Variable(n))];
            assert!(names_argument(&at(0), 0), "{opcode:?} of argument 0");
            assert!(!names_argument(&at(1), 0), "{opcode:?} of argument 1");
        }
        assert!(!names_argument(
            &[Instruction::new(Opcode::LdlocS, Operand::Variable(0))],
            0
        ));
    }

    #[test]
    fn a_source_map_follows_a_pass_that_expands_an_instruction() {
        let map = CilSourceMap {
            rows: vec![vec![10, 20, 30]],
            local_changes: vec![vec![
                (0, 0, Some(ValueId(0))),
                (2, 1, Some(ValueId(1))),
                (3, 2, None),
            ]],
            arg_values: vec![Some(ValueId(5))],
            zero_until_stored: vec![0, 2],
        };
        let expanded = map.expanded(&[vec![0, 1, 1, 1, 2]]);
        assert_eq!(expanded.rows, vec![vec![10, 20, 20, 20, 30]]);
        assert_eq!(
            expanded.local_changes,
            vec![vec![(0, 0, Some(ValueId(0))), (4, 1, Some(ValueId(1))), (5, 2, None)]],
            "a change moves to the first instruction made from its own, and the terminator's to the new end"
        );
        assert_eq!(expanded.arg_values, map.arg_values);
        assert_eq!(map.expanded(&[vec![0, 1, 2]]), map, "a pass that inserts nothing moves nothing");
        assert_eq!(map.expanded(&[]), map, "a block the pass does not describe is kept");
    }

    /// A checked reference cast must let NULL THROUGH: `castclass` on null SUCCEEDS in .NET, so the
    /// trap predicate has to be "matched nothing AND there WAS something to match" rather than just
    /// "matched nothing". [`Inst::LoadTypeDesc`] answers 0 for a null reference, which is what the
    /// second term reads.
    ///
    /// FOLLOWS THE OPERANDS rather than counting instructions: an `And` of the wrong two values would
    /// satisfy any shape check and still throw InvalidCastException on a cast .NET performs.
    #[test]
    fn a_checked_cast_lets_null_through() {
        let mut value_types = alloc::vec![MirType::I32; 3];
        let (object_desc, zero, unmatched) = (ValueId(0), ValueId(1), ValueId(2));
        let mut insts: Vec<(ValueId, Inst)> = Vec::new();
        let mismatch =
            null_passes_the_cast(&mut insts, &mut value_types, object_desc, zero, unmatched);

        let (and_lhs, and_rhs) = insts
            .iter()
            .find(|(id, _)| *id == mismatch)
            .and_then(|(_, i)| match i {
                Inst::Binary {
                    op: BinOp::And,
                    lhs,
                    rhs,
                } => Some((*lhs, *rhs)),
                _ => None,
            })
            .expect("the failure predicate is an AND");
        assert!(
            and_lhs == unmatched || and_rhs == unmatched,
            "one side must be the match result"
        );
        let described = if and_lhs == unmatched { and_rhs } else { and_lhs };
        let defines = insts
            .iter()
            .find(|(id, _)| *id == described)
            .map(|(_, i)| i)
            .expect("the other side has a definition");
        assert!(
            matches!(
                defines,
                Inst::Compare { op: CmpOp::Ne, lhs, rhs }
                    if *lhs == object_desc && *rhs == zero
            ),
            "the other side must be `object_desc != 0` -- the null test itself, got {defines:?}"
        );
    }

    /// `ldc.i4.s 40 ; ldc.i4.s 2 ; add ; ret`, the CIL of `fn() -> i32 { 40 + 2 }`.
    fn forty_plus_two() -> MethodBodyImage {
        MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4S, Operand::Int8(40)),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(2)),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        }
    }

    #[test]
    fn lowers_ldc_add_ret_to_a_returning_function() {
        let func = lower_method(&forty_plus_two()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.value_types.len(), 3);
        assert_eq!(func.ret, Some(MirType::I32));
    }

    #[test]
    fn conv_ovf_un_trap_reads_the_source_unsigned() {
        let range = |op: Opcode| match trap_kind_at(&[Instruction::simple(op)], 0, MirType::I32, &NoCalls) {
            Some(TrapKind::ConvOverflow {
                lo,
                hi,
                unsigned_source,
            }) => Some((lo, hi, unsigned_source)),
            _ => None,
        };
        assert_eq!(range(Opcode::ConvOvfI1Un), Some((0, Some(127), true)));
        assert_eq!(range(Opcode::ConvOvfU1Un), Some((0, Some(255), true)));
        assert_eq!(range(Opcode::ConvOvfI2Un), Some((0, Some(32767), true)));
        assert_eq!(range(Opcode::ConvOvfU2Un), Some((0, Some(65535), true)));
        assert_eq!(range(Opcode::ConvOvfI4Un), Some((0, Some(2_147_483_647), true)));
        assert_eq!(range(Opcode::ConvOvfU4Un), Some((0, Some(4_294_967_295), true)));
        assert_eq!(range(Opcode::ConvOvfIUn), Some((0, Some(2_147_483_647), true)));
        assert_eq!(range(Opcode::ConvOvfUUn), Some((0, Some(4_294_967_295), true)));
        assert_eq!(range(Opcode::ConvOvfI8Un), Some((0, Some(i64::MAX), true)));
        assert_eq!(range(Opcode::ConvOvfU8Un), None);
        assert_eq!(range(Opcode::ConvOvfI1), Some((-128, Some(127), false)));
        assert_eq!(range(Opcode::ConvOvfU4), Some((0, Some(4_294_967_295), false)));
        assert_eq!(range(Opcode::ConvOvfI8), Some((i64::MIN, Some(i64::MAX), false)));
        assert_eq!(range(Opcode::ConvOvfU8), Some((0, None, false)));
        assert_eq!(range(Opcode::Newarr), Some((0, None, false)));
    }

    #[test]
    fn only_an_integer_divide_is_a_divide_by_zero_trap() {
        let trap = |op: Opcode, divisor: MirType| {
            matches!(
                trap_kind_at(&[Instruction::simple(op)], 0, divisor, &NoCalls),
                Some(TrapKind::IntegerDivide { .. })
            )
        };
        for op in [Opcode::Div, Opcode::DivUn, Opcode::Rem, Opcode::RemUn] {
            for divisor in [MirType::I32, MirType::I64] {
                assert!(control_flow::is_integer_divide(op, divisor), "{op:?} over {divisor:?} can raise");
                assert!(trap(op, divisor), "{op:?} over {divisor:?} is a DivideByZero trap");
            }
            for divisor in [MirType::F32, MirType::F64] {
                assert!(!control_flow::is_integer_divide(op, divisor), "{op:?} over {divisor:?} cannot raise");
                assert!(!trap(op, divisor), "{op:?} over {divisor:?} is no trap");
            }
        }
    }

    #[test]
    fn the_width_model_sees_a_double_loaded_through_a_reference() {
        let code = [
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::LdindR8),
            Instruction::simple(Opcode::Ldarg1),
            Instruction::simple(Opcode::LdindR8),
            Instruction::simple(Opcode::Div),
        ];
        let widths = eval_stack_widths(&code, &[MirType::ManagedPtr, MirType::ManagedPtr], &[], &NoCalls);
        assert_eq!(widths[4], MirType::F64, "the divide sees a double divisor");
    }

    #[test]
    fn lowers_a_call_through_the_resolver() {
        struct TwoArgReturning;
        impl CallResolver for TwoArgReturning {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 2,
                    has_result: true,
                    result_type: None,
                    has_this: false,
                    target: CallTarget::Internal(7),
                })
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI43),
                Instruction::simple(Opcode::LdcI44),
                Instruction::new(Opcode::Call, Operand::None),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &TwoArgReturning).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let call = func.blocks[0].insts.iter().find_map(|(_, i)| match i {
            Inst::Call { callee, args } => Some((*callee, args.len())),
            _ => None,
        });
        assert_eq!(call, Some((7, 2)));
    }

    #[test]
    fn a_delegate_invoke_result_is_typed_by_its_signature() {
        struct ObjectReturning;
        impl CallResolver for ObjectReturning {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                None
            }
            fn delegate_invoke_args(&self, _operand: &Operand) -> Option<(usize, Option<MirType>)> {
                Some((0, Some(MirType::ObjectRef)))
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldnull),
                Instruction::new(Opcode::Callvirt, Operand::None),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &ObjectReturning).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let result = func.blocks[0]
            .insts
            .iter()
            .find_map(|(id, i)| matches!(i, Inst::InvokeDelegate { .. }).then_some(*id))
            .expect("the callvirt lowered to an InvokeDelegate");
        assert_eq!(
            func.value_types[result.index()],
            MirType::ObjectRef,
            "an object-returning delegate's result is a reference, not an integer"
        );
    }

    #[test]
    fn lowers_in_place_struct_ctor() {
        struct Ctor;
        impl CallResolver for Ctor {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 3,
                    has_result: false,
                    result_type: None,
                    has_this: true,
                    target: CallTarget::Internal(1),
                })
            }
        }
        let vec2 = MirType::ValueType {
            handle: lamella_ir::TypeHandle(0),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let body = MethodBodyImage {
            max_stack: 3,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(13)),
                Instruction::simple(Opcode::LdcI48),
                Instruction::new(Opcode::Call, Operand::None),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &Ctor, &[], &[vec2], Returns::FromBody, Narrowing::default()).unwrap();
        let insts: Vec<_> = func.blocks[0].insts.iter().map(|(_, i)| i).collect();
        assert!(insts.iter().any(|i| matches!(i, Inst::InitStruct)));
        assert!(
            insts
                .iter()
                .any(|i| matches!(i, Inst::FieldAddr { offset: 0, .. }))
        );
        let call = insts.iter().find_map(|i| match i {
            Inst::Call { callee, args } => Some((*callee, args.len())),
            _ => None,
        });
        assert_eq!(call, Some((1, 3)));
        assert!(lamella_ir::verify(&func).is_ok());
    }

    /// `dup; ldvirtftn M` -- what csc emits for a method group over a virtual slot -- resolves M for
    /// the popped object's runtime type: by its TAG in the itable when M is an interface member, by
    /// its vtable slot when it has one, and only otherwise as the static target `ldftn` would name.
    #[test]
    fn ldvirtftn_on_an_interface_member_finds_the_implementation_by_its_tag() {
        use lamella_token::Token;
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Target {
            Interface,
            Virtual,
            Static,
        }
        struct Method(Target);
        impl CallResolver for Method {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(MirType::I32),
                    has_this: true,
                    target: CallTarget::Internal(5),
                })
            }
            fn virtual_slot(&self, _: &Operand) -> Option<usize> {
                (self.0 == Target::Virtual).then_some(4)
            }
            fn interface_call_tag(&self, _: &Operand) -> Option<u32> {
                (self.0 == Target::Interface).then_some(0x51)
            }
        }
        for target in [Target::Interface, Target::Virtual, Target::Static] {
            let code = alloc::vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::Ldvirtftn, Operand::Token(Token::new(0x0A, 2))),
                Instruction::simple(Opcode::Ret),
            ];
            let body = MethodBodyImage {
                max_stack: 1,
                init_locals: true,
                local_var_sig: None,
                code: code.into_boxed_slice(),
                handlers: Vec::new().into_boxed_slice(),
            };
            let (func, _) = lower_method_typed(
                &body,
                &Method(target),
                &[MirType::ObjectRef],
                &[],
                Returns::FromBody,
                Narrowing::default(),
            )
            .unwrap_or_else(|e| panic!("{target:?}: {e:?}"));
            assert!(lamella_ir::verify(&func).is_ok(), "{target:?}");
            let receiver = func.blocks[func.entry.index()].params[0];
            let pointer = func
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .find_map(|(_, i)| match i {
                    Inst::InterfaceFuncAddr { .. }
                    | Inst::VirtualFuncAddr { .. }
                    | Inst::FuncAddr { .. } => Some(i.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{target:?}: ldvirtftn yields a code pointer"));
            match (target, pointer) {
                (Target::Interface, Inst::InterfaceFuncAddr { object, tag: 0x51 })
                | (
                    Target::Virtual,
                    Inst::VirtualFuncAddr {
                        object, slot: 4, ..
                    },
                ) => {
                    assert_eq!(
                        object, receiver,
                        "{target:?}: resolved on the popped object"
                    );
                }
                (Target::Static, Inst::FuncAddr { func: 5 }) => {}
                (target, other) => panic!("{target:?}: lowered to {other:?}"),
            }
        }
    }

    /// A `ref`/`out` local passed to an INSTANCE method is an argument, never the receiver.
    ///
    /// `obj.M(out s, 5)` is `ldarg.0; ldloca s; ldc.i4.5; callvirt`, and `obj.M(5, out s)` puts the
    /// `ldloca` last. A struct local's address is recorded rather than pushed, and here it sits above
    /// the receiver, so the call's arguments are the receiver and then the two operands in stack
    /// order. Asserted for each way an instance call lowers (a direct call, a vtable slot, an itable
    /// tag, another assembly's method, and a `constrained.` call on a type that declares the method),
    /// with the address before and after the scalar, below a value left on the stack. A `callvirt` on
    /// an object tests it for null ahead of the call, and the address is materialized before that.
    #[test]
    fn a_ref_local_passed_to_an_instance_method_is_an_argument_not_the_receiver() {
        use lamella_token::Token;
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Dispatch {
            Direct,
            Virtual,
            Interface,
            External,
            Constrained,
        }
        struct Instance(Dispatch);
        impl CallResolver for Instance {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 3,
                    has_result: false,
                    result_type: None,
                    has_this: true,
                    target: match self.0 {
                        Dispatch::External => CallTarget::External("Sensors.Sensor.Read".into()),
                        _ => CallTarget::Internal(5),
                    },
                })
            }
            fn virtual_slot(&self, _: &Operand) -> Option<usize> {
                (self.0 == Dispatch::Virtual).then_some(4)
            }
            fn interface_call_tag(&self, _: &Operand) -> Option<u32> {
                (self.0 == Dispatch::Interface).then_some(0x51)
            }
            fn constrained_call(&self, _: &Operand, method: &Operand) -> Option<CallInfo> {
                (self.0 == Dispatch::Constrained).then(|| self.resolve(method)).flatten()
            }
            fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
                Some(0x00C0_FFEE)
            }
        }
        let reading = MirType::ValueType {
            handle: lamella_ir::TypeHandle(3),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        for dispatch in [
            Dispatch::Direct,
            Dispatch::Virtual,
            Dispatch::Interface,
            Dispatch::External,
            Dispatch::Constrained,
        ] {
            for address_first in [true, false] {
                let address = Instruction::new(Opcode::LdlocaS, Operand::Variable(0));
                let scalar = Instruction::new(Opcode::LdcI4S, Operand::Int8(5));
                let mut code = alloc::vec![
                    Instruction::simple(Opcode::LdcI41),
                    Instruction::simple(Opcode::Ldarg0),
                ];
                code.extend(if address_first { [address, scalar] } else { [scalar, address] });
                if dispatch == Dispatch::Constrained {
                    code.push(Instruction::new(Opcode::Constrained, Operand::Token(Token::new(0x02, 1))));
                }
                let call = if dispatch == Dispatch::Direct { Opcode::Call } else { Opcode::Callvirt };
                code.push(Instruction::new(call, Operand::Token(Token::new(0x0A, 2))));
                code.push(Instruction::simple(Opcode::Ret));
                let body = MethodBodyImage {
                    max_stack: 4,
                    init_locals: true,
                    local_var_sig: None,
                    code: code.into_boxed_slice(),
                    handlers: Vec::new().into_boxed_slice(),
                };
                let receiver_type = match dispatch {
                    Dispatch::Constrained => MirType::ManagedPtr,
                    _ => MirType::ObjectRef,
                };
                let case = alloc::format!("{dispatch:?}, address first: {address_first}");
                let (func, _) = lower_method_typed(
                    &body,
                    &Instance(dispatch),
                    &[receiver_type],
                    &[reading],
                    Returns::FromBody,
                    Narrowing::default(),
                )
                .unwrap_or_else(|e| panic!("{case}: {e:?}"));
                assert!(lamella_ir::verify(&func).is_ok(), "{case}");
                let receiver = func.blocks[func.entry.index()].params[0];
                let insts: Vec<&(ValueId, Inst)> = func.blocks.iter().flat_map(|b| &b.insts).collect();
                let address = insts
                    .iter()
                    .find_map(|(id, i)| matches!(i, Inst::FieldAddr { offset: 0, .. }).then_some(*id))
                    .unwrap_or_else(|| panic!("{case}: the local's address is materialized"));
                let five = insts
                    .iter()
                    .find_map(|(id, i)| matches!(i, Inst::ConstInt { value: 5, .. }).then_some(*id))
                    .unwrap_or_else(|| panic!("{case}: the scalar is a constant"));
                let call_args = insts
                    .iter()
                    .find_map(|(_, i)| match (dispatch, i) {
                        (Dispatch::Direct | Dispatch::Constrained, Inst::Call { callee: 5, args })
                        | (Dispatch::Virtual, Inst::CallVirtual { slot: 4, args, .. })
                        | (Dispatch::Interface, Inst::CallInterface { tag: 0x51, args, .. })
                        | (Dispatch::External, Inst::PInvoke { args, .. }) => Some(args.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("{case}: the call lowers as its dispatch says"));
                let expected = if address_first {
                    alloc::vec![receiver, address, five]
                } else {
                    alloc::vec![receiver, five, address]
                };
                assert_eq!(call_args, expected, "{case}: the receiver, then the stack's order");
                let tested = insts
                    .iter()
                    .any(|(_, i)| matches!(i, Inst::NullCheck { object } if *object == receiver));
                let callvirt_on_an_object = matches!(
                    dispatch,
                    Dispatch::Virtual | Dispatch::Interface | Dispatch::External
                );
                assert_eq!(tested, callvirt_on_an_object, "{case}: the receiver test");
            }
        }
    }

    /// A struct local's address recorded BELOW a call belongs to the instruction after the call.
    ///
    /// `p.X = obj.Get()` is `ldloca p; ldarg.0; callvirt Get; stfld X`, and `p.S = n.ToString()` is
    /// `ldloca p; ldloca n; call Int32::ToString; stfld S`, where `n` is an int local whose own
    /// address is pushed as a real pointer. In both, the call's receiver is on the stack, and `&p`
    /// stays recorded below the call until the `stfld`, which stores into `p`'s own slot.
    #[test]
    fn a_struct_local_s_address_below_a_call_is_the_next_store_s_base() {
        use lamella_token::Token;
        struct Get(bool);
        impl CallResolver for Get {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(if self.0 { MirType::ObjectRef } else { MirType::I32 }),
                    has_this: true,
                    target: match self.0 {
                        true => CallTarget::Intrinsic(Intrinsic::IntToString),
                        false => CallTarget::Internal(6),
                    },
                })
            }
            fn virtual_slot(&self, _: &Operand) -> Option<usize> {
                Some(5)
            }
            fn field_offset(&self, _: &Operand) -> Option<u32> {
                Some(4)
            }
            fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
                Some(0x00C0_FFEE)
            }
        }
        let label = MirType::ValueType {
            handle: lamella_ir::TypeHandle(3),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        for int_to_string in [false, true] {
            let case = if int_to_string { "p.S = n.ToString()" } else { "p.X = obj.Get()" };
            let (receiver, call) = match int_to_string {
                true => (
                    Instruction::new(Opcode::LdlocaS, Operand::Variable(1)),
                    Instruction::new(Opcode::Call, Operand::Token(Token::new(0x0A, 3))),
                ),
                false => (
                    Instruction::simple(Opcode::Ldarg0),
                    Instruction::new(Opcode::Callvirt, Operand::Token(Token::new(0x0A, 3))),
                ),
            };
            let body = MethodBodyImage {
                max_stack: 3,
                init_locals: true,
                local_var_sig: None,
                code: alloc::vec![
                    Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                    receiver,
                    call,
                    Instruction::new(Opcode::Stfld, Operand::Token(Token::new(0x04, 1))),
                    Instruction::simple(Opcode::Ret),
                ]
                .into_boxed_slice(),
                handlers: Vec::new().into_boxed_slice(),
            };
            let (func, _) = lower_method_typed(
                &body,
                &Get(int_to_string),
                &[MirType::ObjectRef],
                &[label, MirType::I32],
                Returns::FromBody,
                Narrowing::default(),
            )
            .unwrap_or_else(|e| panic!("{case}: {e:?}"));
            assert!(lamella_ir::verify(&func).is_ok(), "{case}");
            let insts: Vec<&(ValueId, Inst)> = func.blocks.iter().flat_map(|b| &b.insts).collect();
            let defined_by = |value: ValueId| insts.iter().find(|(id, _)| *id == value).map(|(_, i)| i);
            let (store_base, stored) = insts
                .iter()
                .find_map(|(_, i)| match i {
                    Inst::FieldStore { base, offset: 4, value } => Some((*base, *value)),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{case}: the store is emitted"));
            assert!(
                matches!(defined_by(store_base), Some(Inst::InitStruct))
                    && func.value_types[store_base.index()] == label,
                "{case}: the store's base is local 0's slot, got {:?}",
                defined_by(store_base)
            );
            let slot = &store_base;
            let result = if int_to_string {
                let Some(Inst::IntToString { value }) = defined_by(stored) else {
                    panic!("{case}: the stored value is the string");
                };
                let Some(Inst::Load { address, .. }) = defined_by(*value) else {
                    panic!("{case}: the int is loaded through its pointer, got {:?}", defined_by(*value));
                };
                assert_ne!(*address, store_base, "{case}: the int is not read through `&p`");
                stored
            } else {
                let receiver = func.blocks[func.entry.index()].params[0];
                let call_args = insts
                    .iter()
                    .find_map(|(id, i)| match i {
                        Inst::CallVirtual { slot: 5, args, .. } => Some((*id, args.clone())),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("{case}: the call dispatches through its slot"));
                assert_eq!(call_args.1, alloc::vec![receiver], "{case}: the receiver is `obj`");
                call_args.0
            };
            assert_eq!(stored, result, "{case}: the call's result is what is stored");
            assert_ne!(*slot, func.blocks[func.entry.index()].params[0], "{case}: `&p` is not `obj`");
        }
    }

    /// A resolver for the recorded-address tests: each field's offset is its token's row, so every
    /// access names its field by where it lands; method row 9 is `Box::.ctor(int, out S)`, method
    /// row 10 an `int`-returning import taking `(int, ref S)`, and the delegate row 11 an `Invoke`
    /// taking one `out S`.
    struct Recorded;
    impl CallResolver for Recorded {
        fn resolve(&self, operand: &Operand) -> Option<CallInfo> {
            match operand {
                Operand::Token(token) if token.row() == 9 => Some(CallInfo {
                    args: 3,
                    has_result: false,
                    result_type: None,
                    has_this: true,
                    target: CallTarget::Internal(9),
                }),
                _ => None,
            }
        }
        fn field_offset(&self, operand: &Operand) -> Option<u32> {
            match operand {
                Operand::Token(token) => Some(token.row()),
                _ => None,
            }
        }
        fn value_type_cell(&self, _: &Operand) -> Option<(u32, lamella_ir::RefWords, u32)> {
            Some((8, lamella_ir::RefWords::NONE, 4))
        }
        fn newobj_reference_layout(&self, _: &Operand) -> Option<ReferenceLayout> {
            Some(ReferenceLayout {
                handle: lamella_ir::TypeHandle(4),
                size: 8,
                reference_offsets: Vec::new(),
            })
        }
        fn pinvoke_call(&self, operand: &Operand) -> Option<PInvokeCall> {
            match operand {
                Operand::Token(token) if token.row() == 10 => Some(PInvokeCall {
                    import: "native_read".into(),
                    param_is_string: alloc::vec![false, false],
                    result_type: Some(MirType::I32),
                    result_is_bool: false,
                    charset: 0,
                }),
                _ => None,
            }
        }
        fn delegate_invoke_args(&self, operand: &Operand) -> Option<(usize, Option<MirType>)> {
            match operand {
                Operand::Token(token) if token.row() == 11 => Some((1, None)),
                _ => None,
            }
        }
        fn array_2d_op(&self, operand: &Operand) -> Option<Array2DOp> {
            matches!(operand, Operand::Token(token) if token.row() == 12).then_some(Array2DOp::Set {
                element_size: 4,
                element_type: MirType::NativeInt,
            })
        }
        fn array_md_op(&self, operand: &Operand) -> Option<ArrayMDOp> {
            matches!(operand, Operand::Token(token) if token.row() == 13).then_some(ArrayMDOp::Set {
                element_size: 4,
                element_type: MirType::NativeInt,
                rank: 3,
            })
        }
        fn array_element(&self, operand: &Operand) -> Option<ArrayElement> {
            let Operand::Token(token) = operand else { return None };
            (token.table() == 0x1b).then(|| ArrayElement {
                component: None,
                handle: lamella_ir::array_handle(TypeHandle(token.0)),
                element: None,
                element_size: 4,
                element_kind: crate::resolver::ELEMENT_KIND_POINTER,
                element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
            })
        }
    }

    /// The struct local every recorded-address test addresses: 24 bytes, no references.
    fn recorded_struct() -> MirType {
        MirType::ValueType {
            handle: lamella_ir::TypeHandle(3),
            size: 24,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        }
    }

    /// Lowers `code` against [`Recorded`], with argument 0 an object, argument 1 a managed pointer,
    /// local 0 the struct and local 1 an int; returns the function and every instruction in it.
    fn lower_recorded(case: &str, code: Vec<Instruction>) -> (Function, Vec<(ValueId, Inst)>) {
        let body = MethodBodyImage {
            max_stack: 6,
            init_locals: true,
            local_var_sig: None,
            code: code.into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body,
            &Recorded,
            &[MirType::ObjectRef, MirType::ManagedPtr],
            &[recorded_struct(), MirType::I32],
            Returns::FromBody,
            Narrowing::default(),
        )
        .unwrap_or_else(|e| panic!("{case}: {e:?}"));
        assert!(
            lamella_ir::verify(&func).is_ok(),
            "{case}: {:?}",
            lamella_ir::verify(&func)
        );
        let insts = func
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter().cloned())
            .collect();
        (func, insts)
    }

    fn field(row: u32) -> Operand {
        Operand::Token(lamella_token::Token::new(0x04, row))
    }

    /// The value `id` is defined as, if an instruction defines it.
    fn defined(insts: &[(ValueId, Inst)], id: ValueId) -> Option<&Inst> {
        insts.iter().find(|(v, _)| *v == id).map(|(_, i)| i)
    }

    /// Whether `id` names the zero-initialized storage of local 0.
    fn is_local_slot(func: &Function, insts: &[(ValueId, Inst)], id: ValueId) -> bool {
        matches!(defined(insts, id), Some(Inst::InitStruct))
            && func.value_types[id.index()] == recorded_struct()
    }

    #[test]
    fn recorded_address_requires_a_return_signature() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::simple(Opcode::Ret),
            ].into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let lower = |returns| lower_method_typed(
            &body, &Recorded, &[], &[recorded_struct()], returns, Narrowing::default(),
        );
        assert!(matches!(lower(Returns::FromBody), Err(CilError::Unsupported(Opcode::Ret))));
        assert!(matches!(lower(Returns::Void), Err(CilError::BadOperand)));
    }

    #[test]
    fn recorded_address_counts_depend_on_signatures_only_for_calls_and_returns() {
        for &op in Opcode::all() {
            let variable = matches!(op, Opcode::Call | Opcode::Calli | Opcode::Callvirt | Opcode::Newobj | Opcode::Ret);
            assert_eq!(pending_operand_reads(op).is_none(), variable, "{op:?}");
        }
        for (op, count) in [
            (Opcode::Constrained, 0), (Opcode::Ldloca, 0), (Opcode::Dup, 1),
            (Opcode::ConvI4, 1), (Opcode::ConvU8, 1), (Opcode::Initobj, 1),
            (Opcode::Add, 2), (Opcode::AddOvf, 2), (Opcode::AddOvfUn, 2),
            (Opcode::Sub, 2), (Opcode::SubOvf, 2), (Opcode::SubOvfUn, 2),
            (Opcode::Stfld, 2), (Opcode::StelemI, 3), (Opcode::Cpblk, 3), (Opcode::Initblk, 3),
        ] {
            assert_eq!(pending_operand_reads(op), Some(count), "{op:?}");
        }
    }

    #[test]
    fn recorded_address_addition_preserves_the_array_index() {
        for left in [true, false] {
            let mut code = vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::LdcI41),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Ldflda, field(8)),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::StelemI),
                Instruction::simple(Opcode::Ret),
            ];
            code.insert(if left { 4 } else { 2 }, Instruction::simple(Opcode::LdcI44));
            let (func, insts) = lower_recorded("items[1] = &s.Y + 1", code);
            let (index, value) = insts.iter().find_map(|(_, inst)| match inst {
                Inst::ArrayStore { index, value, .. } => Some((*index, *value)),
                _ => None,
            }).expect("store the sum");
            assert!(matches!(defined(&insts, index), Some(Inst::ConstInt { value: 1, .. })));
            let Some(Inst::Binary { op: BinOp::Add, lhs, rhs }) = defined(&insts, value) else {
                panic!("the pointer sum belongs in the element");
            };
            let (word, offset) = if left { (*lhs, *rhs) } else { (*rhs, *lhs) };
            assert!(matches!(defined(&insts, offset), Some(Inst::ConstInt { value: 4, .. })));
            let Some(Inst::Convert { value, kind: ConvKind::RefToInt }) = defined(&insts, word) else {
                panic!("add to the address");
            };
            assert!(matches!(defined(&insts, *value), Some(Inst::FieldAddr { base, offset: 8 })
                if is_local_slot(&func, &insts, *base)));
        }
    }

    #[test]
    fn recorded_address_is_the_input_of_an_integer_conversion() {
        for op in [Opcode::ConvI4, Opcode::ConvU8] {
            let (func, insts) = lower_recorded("convert &s", vec![
                Instruction::new(Opcode::Ldloca, Operand::Variable(0)),
                Instruction::simple(op),
                Instruction::simple(Opcode::Ret),
            ]);
            let address = insts.iter().find_map(|(_, inst)| match (op, inst) {
                (Opcode::ConvI4, Inst::Convert { value, kind: ConvKind::RefToInt })
                | (Opcode::ConvU8, Inst::Widen { value, signed: false }) => Some(*value),
                _ => None,
            }).expect("convert the pointer");
            assert!(matches!(defined(&insts, address), Some(Inst::FieldAddr { base, offset: 0 })
                if is_local_slot(&func, &insts, *base)));
        }
    }

    #[test]
    fn recorded_address_is_the_last_argument_of_a_rectangular_array_store() {
        for rank in [2, 3] {
            let mut code = vec![Instruction::simple(Opcode::Ldarg0)];
            code.extend([Opcode::LdcI40, Opcode::LdcI41, Opcode::LdcI42][..rank]
                .iter().copied().map(Instruction::simple));
            code.push(Instruction::new(Opcode::LdlocaS, Operand::Variable(0)));
            let set = lamella_token::Token::new(0x0a, 10 + rank as u32);
            code.push(Instruction::new(Opcode::Call, Operand::Token(set)));
            code.push(Instruction::simple(Opcode::Ret));
            let (func, insts) = lower_recorded("store &s at the given indices", code);
            let (array, indices, value) = insts.iter().find_map(|(_, inst)| match inst {
                Inst::Array2DStore { array, index0, index1, value, .. } =>
                    Some((*array, vec![*index0, *index1], *value)),
                Inst::ArrayMDStore { array, indices, value, .. } =>
                    Some((*array, indices.to_vec(), *value)),
                _ => None,
            }).expect("store one pointer");
            assert_eq!(array, func.blocks[func.entry.index()].params[0]);
            assert_eq!(indices.len(), rank);
            for (i, index) in indices.into_iter().enumerate() {
                assert!(matches!(defined(&insts, index), Some(Inst::ConstInt { value, .. }) if *value == i as i64));
            }
            assert!(matches!(defined(&insts, value), Some(Inst::FieldAddr { base, offset: 0 })
                if is_local_slot(&func, &insts, *base)));
        }
    }

    #[test]
    fn recorded_address_is_the_value_of_a_pointer_array_store() {
        for store in [
            Instruction::simple(Opcode::StelemI),
            Instruction::new(Opcode::Stelem, Operand::Token(lamella_token::Token::new(0x1b, 1))),
        ] {
            let (func, insts) = lower_recorded(
                "items[0] = &s",
                vec![
                    Instruction::simple(Opcode::Ldarg0),
                    Instruction::simple(Opcode::LdcI40),
                    Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                    store,
                    Instruction::simple(Opcode::Ret),
                ],
            );
            let (array, index, value) = insts.iter().find_map(|(_, inst)| match inst {
                Inst::ArrayStore { array, index, value, element_size: 4 } => Some((*array, *index, *value)),
                _ => None,
            }).expect("store one pointer");
            assert_eq!(array, func.blocks[func.entry.index()].params[0]);
            assert!(matches!(defined(&insts, index), Some(Inst::ConstInt { value: 0, .. })));
            assert!(matches!(defined(&insts, value), Some(Inst::FieldAddr { base, offset: 0 })
                if is_local_slot(&func, &insts, *base)));
        }
    }

    #[test]
    fn recorded_address_keeps_its_position_in_a_pointer_comparison() {
        for (opcode, expected) in [
            (Opcode::Ceq, CmpOp::Eq),
            (Opcode::CgtUn, CmpOp::UnsignedGt),
            (Opcode::CltUn, CmpOp::UnsignedLt),
        ] {
            for left in [true, false] {
                let mut code = vec![
                    Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                    Instruction::new(Opcode::Ldflda, field(8)),
                ];
                code.insert(if left { 2 } else { 0 }, Instruction::simple(Opcode::Ldarg1));
                code.push(Instruction::simple(opcode));
                code.push(Instruction::simple(Opcode::Ret));
                let (func, insts) = lower_recorded("compare &s.Y with p", code);
                let (lhs, rhs) = insts.iter().find_map(|(_, inst)| match inst {
                    Inst::Compare { op, lhs, rhs } if *op == expected => Some((*lhs, *rhs)),
                    _ => None,
                }).expect("compare the pointers");
                let (address, p) = if left { (lhs, rhs) } else { (rhs, lhs) };
                assert_eq!(p, func.blocks[func.entry.index()].params[1]);
                assert!(matches!(defined(&insts, address), Some(Inst::FieldAddr { base, offset: 8 })
                    if is_local_slot(&func, &insts, *base)));
            }
        }
    }

    #[test]
    fn recorded_address_below_a_store_and_comparison_stays_with_its_field() {
        let (func, insts) = lower_recorded(
            "store p in the array and p == p in s.X",
            vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::simple(Opcode::StelemI),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::simple(Opcode::Ceq),
                Instruction::new(Opcode::Stfld, field(4)),
                Instruction::simple(Opcode::Ret),
            ],
        );
        assert!(insts.iter().any(|(_, inst)| matches!(inst,
            Inst::FieldStore { base, offset: 4, value }
            if is_local_slot(&func, &insts, *base)
                && matches!(defined(&insts, *value), Some(Inst::Compare { op: CmpOp::Eq, .. }))
        )));
    }

    /// A struct local's address recorded BELOW a field access belongs to the instruction after it,
    /// and the access reads the object on the stack.
    ///
    /// `p.X = src.F` is `ldloca p; ldloc src; ldfld F; stfld X`; `p.X = src.Inner.A` puts `ldflda
    /// Inner; ldfld A` where the `ldfld` is; `p.X = (src.G = 50)` stores into `src` first, through a
    /// `stfld` whose two operands are both above `&p`; and an `initobj` through a pointer leaves `&p`
    /// for the store after it. In each, `src` (argument 0) or the pointer (argument 1) is what the
    /// inner access uses, and the store at offset 4 lands in `p`.
    #[test]
    fn a_struct_local_s_address_below_a_field_access_is_the_next_store_s_base() {
        let p = || Instruction::new(Opcode::LdlocaS, Operand::Variable(0));
        let store_x = || Instruction::new(Opcode::Stfld, field(4));
        let ret = || Instruction::simple(Opcode::Ret);
        let cases: [(&str, Vec<Instruction>); 4] = [
            (
                "p.X = src.F",
                alloc::vec![
                    p(),
                    Instruction::simple(Opcode::Ldarg0),
                    Instruction::new(Opcode::Ldfld, field(8)),
                    store_x(),
                    ret(),
                ],
            ),
            (
                "p.X = src.Inner.A",
                alloc::vec![
                    p(),
                    Instruction::simple(Opcode::Ldarg0),
                    Instruction::new(Opcode::Ldflda, field(12)),
                    Instruction::new(Opcode::Ldfld, field(0)),
                    store_x(),
                    ret(),
                ],
            ),
            (
                "p.X = (src.G = 50)",
                alloc::vec![
                    p(),
                    Instruction::simple(Opcode::Ldarg0),
                    Instruction::new(Opcode::LdcI4S, Operand::Int8(50)),
                    Instruction::simple(Opcode::Dup),
                    Instruction::simple(Opcode::Stloc1),
                    Instruction::new(Opcode::Stfld, field(16)),
                    Instruction::simple(Opcode::Ldloc1),
                    store_x(),
                    ret(),
                ],
            ),
            (
                "initobj through a pointer, then p.X = 7",
                alloc::vec![
                    p(),
                    Instruction::simple(Opcode::Ldarg1),
                    Instruction::new(
                        Opcode::Initobj,
                        Operand::Token(lamella_token::Token::new(0x02, 5))
                    ),
                    Instruction::new(Opcode::LdcI4S, Operand::Int8(7)),
                    store_x(),
                    ret(),
                ],
            ),
        ];
        for (case, code) in cases {
            let (func, insts) = lower_recorded(case, code);
            let entry = &func.blocks[func.entry.index()];
            let (src, pointer) = (entry.params[0], entry.params[1]);
            let (base, value) = insts
                .iter()
                .find_map(|(_, i)| match i {
                    Inst::FieldStore {
                        base,
                        offset: 4,
                        value,
                    } => Some((*base, *value)),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{case}: the store to `p.X` is emitted"));
            assert!(
                is_local_slot(&func, &insts, base),
                "{case}: `p.X` is stored into `p`, got {:?}",
                defined(&insts, base)
            );
            match case {
                "p.X = src.F" => assert_eq!(
                    defined(&insts, value),
                    Some(&Inst::FieldLoad {
                        base: src,
                        offset: 8
                    }),
                    "{case}: `F` is read from `src`"
                ),
                "p.X = src.Inner.A" => {
                    let Some(Inst::FieldLoad {
                        base: inner,
                        offset: 0,
                    }) = defined(&insts, value)
                    else {
                        panic!(
                            "{case}: `A` is read through `&src.Inner`, got {:?}",
                            defined(&insts, value)
                        );
                    };
                    assert_eq!(
                        defined(&insts, *inner),
                        Some(&Inst::FieldAddr {
                            base: src,
                            offset: 12
                        }),
                        "{case}: `&src.Inner` is `src` at `Inner`'s offset"
                    );
                }
                "p.X = (src.G = 50)" => {
                    let stored_g = insts.iter().find_map(|(_, i)| match i {
                        Inst::FieldStore {
                            base,
                            offset: 16,
                            value,
                        } => Some((*base, *value)),
                        _ => None,
                    });
                    assert_eq!(
                        stored_g,
                        Some((src, value)),
                        "{case}: `G` is stored into `src`, with the value `p.X` gets"
                    );
                }
                _ => {
                    assert!(
                        insts.iter().any(
                            |(_, i)| matches!(i, Inst::FillBlock { dst, .. } if *dst == pointer)
                        ),
                        "{case}: `initobj` zeroes through the pointer"
                    );
                    assert!(
                        matches!(
                            defined(&insts, value),
                            Some(Inst::ConstInt { value: 7, .. })
                        ),
                        "{case}: `p.X` gets 7"
                    );
                }
            }
        }
    }

    /// A recorded address ABOVE the deepest operand is an ordinary operand, in its own place.
    ///
    /// `obj.R = ref p`'s `stfld` stores `&p` as the VALUE into the object below it; `h.Item = new
    /// Box(5, out p)` hands the constructor `(this, 5, &p)` and stores the object into `h`; an import
    /// taking `(int, ref S)` gets `(5, &p)`; and a delegate taking `out S` is invoked on the delegate
    /// with `&p`. Each has a wrong place the record could land: as the `stfld`'s object, nowhere at
    /// all for the constructor and the delegate, and as the import's first argument.
    #[test]
    fn a_struct_local_s_address_above_the_deepest_operand_stays_in_its_place() {
        let p = || Instruction::new(Opcode::LdlocaS, Operand::Variable(0));
        let five = || Instruction::simple(Opcode::LdcI45);
        let ret = || Instruction::simple(Opcode::Ret);
        let method = |row| Operand::Token(lamella_token::Token::new(0x06, row));
        let cases: [(&str, Vec<Instruction>); 4] = [
            (
                "obj.R = ref p",
                alloc::vec![
                    Instruction::simple(Opcode::Ldarg0),
                    p(),
                    Instruction::new(Opcode::Stfld, field(20)),
                    ret()
                ],
            ),
            (
                "h.Item = new Box(5, out p)",
                alloc::vec![
                    Instruction::simple(Opcode::Ldarg0),
                    five(),
                    p(),
                    Instruction::new(Opcode::Newobj, method(9)),
                    Instruction::new(Opcode::Stfld, field(4)),
                    ret(),
                ],
            ),
            (
                "native_read(5, ref p)",
                alloc::vec![
                    five(),
                    p(),
                    Instruction::new(Opcode::Call, method(10)),
                    Instruction::simple(Opcode::Pop),
                    ret()
                ],
            ),
            (
                "d(out p)",
                alloc::vec![
                    Instruction::simple(Opcode::Ldarg0),
                    p(),
                    Instruction::new(Opcode::Callvirt, method(11)),
                    ret()
                ],
            ),
        ];
        for (case, code) in cases {
            let (func, insts) = lower_recorded(case, code);
            let obj = func.blocks[func.entry.index()].params[0];
            let address = insts
                .iter()
                .find_map(|(id, i)| match i {
                    Inst::FieldAddr { base, offset: 0 } if is_local_slot(&func, &insts, *base) => {
                        Some(*id)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{case}: `&p` is materialized as a pointer to `p`"));
            let constant_five =
                |id: ValueId| matches!(defined(&insts, id), Some(Inst::ConstInt { value: 5, .. }));
            match case {
                "obj.R = ref p" => {
                    let store = insts.iter().find_map(|(_, i)| match i {
                        Inst::FieldStore {
                            base,
                            offset: 20,
                            value,
                        } => Some((*base, *value)),
                        _ => None,
                    });
                    assert_eq!(
                        store,
                        Some((obj, address)),
                        "{case}: `&p` is stored into `obj`"
                    );
                }
                "h.Item = new Box(5, out p)" => {
                    let (ctor_args, new_obj) = insts
                        .iter()
                        .find_map(|(_, i)| match i {
                            Inst::Call { callee: 9, args } => Some((args.clone(), args[0])),
                            _ => None,
                        })
                        .unwrap_or_else(|| panic!("{case}: the constructor is called"));
                    assert!(
                        matches!(defined(&insts, new_obj), Some(Inst::Alloc { .. })),
                        "{case}: `this` is the new object"
                    );
                    assert_eq!(ctor_args.len(), 3, "{case}");
                    assert!(
                        constant_five(ctor_args[1]) && ctor_args[2] == address,
                        "{case}: the constructor gets (this, 5, &p), got {ctor_args:?}"
                    );
                    let store = insts.iter().find_map(|(_, i)| match i {
                        Inst::FieldStore {
                            base,
                            offset: 4,
                            value,
                        } => Some((*base, *value)),
                        _ => None,
                    });
                    assert_eq!(
                        store,
                        Some((obj, new_obj)),
                        "{case}: the object is stored into `h`"
                    );
                }
                "native_read(5, ref p)" => {
                    let import_args = insts
                        .iter()
                        .find_map(|(_, i)| match i {
                            Inst::PInvoke { import, args } if &**import == "native_read" => {
                                Some(args.clone())
                            }
                            _ => None,
                        })
                        .unwrap_or_else(|| panic!("{case}: the import is called"));
                    assert_eq!(import_args.len(), 2, "{case}");
                    assert!(
                        constant_five(import_args[0]) && import_args[1] == address,
                        "{case}: the import gets (5, &p), got {import_args:?}"
                    );
                }
                _ => {
                    let invoke = insts.iter().find_map(|(_, i)| match i {
                        Inst::InvokeDelegate { delegate, args, .. } => {
                            Some((*delegate, args.clone()))
                        }
                        _ => None,
                    });
                    assert_eq!(
                        invoke,
                        Some((obj, alloc::vec![address])),
                        "{case}: the delegate is invoked with `&p`"
                    );
                }
            }
        }
    }

    /// A recorded address still pending when its block ends crosses the edge on the stack.
    ///
    /// `p.X = c ? 61 : 62` is `ldloca p; ldarg c; brfalse ELSE; ldc 61; br JOIN; ELSE: ldc 62;
    /// JOIN: stfld X`. The record is pending at the `brfalse`, and the join's `stfld` needs it under
    /// the value; dropped there, the join found one value where two belonged and the method did not
    /// lower.
    #[test]
    fn a_struct_local_s_address_pending_at_a_branch_reaches_the_join_on_the_stack() {
        let code = alloc::vec![
            Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
            Instruction::simple(Opcode::Ldarg0),
            Instruction::new(Opcode::BrfalseS, Operand::Target(5)),
            Instruction::new(Opcode::LdcI4S, Operand::Int8(61)),
            Instruction::new(Opcode::BrS, Operand::Target(6)),
            Instruction::new(Opcode::LdcI4S, Operand::Int8(62)),
            Instruction::new(Opcode::Stfld, field(4)),
            Instruction::simple(Opcode::Ret),
        ];
        let (func, insts) = lower_recorded("p.X = c ? 61 : 62", code);
        let address = insts
            .iter()
            .find_map(|(id, i)| match i {
                Inst::FieldAddr { base, offset: 0 } if is_local_slot(&func, &insts, *base) => {
                    Some(*id)
                }
                _ => None,
            })
            .expect("`&p` is materialized before the branch");
        let (join, base) = func
            .blocks
            .iter()
            .enumerate()
            .find_map(|(b, block)| {
                block.insts.iter().find_map(|(_, i)| match i {
                    Inst::FieldStore {
                        base, offset: 4, ..
                    } => Some((b, *base)),
                    _ => None,
                })
            })
            .expect("the join stores `p.X`");
        assert!(
            func.blocks[join].params.contains(&base),
            "the store's base is the join's stack parameter"
        );
        let position = func.blocks[join]
            .params
            .iter()
            .position(|&param| param == base)
            .unwrap();
        let mut edges = 0;
        for block in &func.blocks {
            let jumps: Vec<&[ValueId]> = match &block.terminator {
                Some(Terminator::Jump { target, args }) if target.index() == join => {
                    alloc::vec![&args[..]]
                }
                _ => Vec::new(),
            };
            for args in jumps {
                assert_eq!(
                    args.get(position),
                    Some(&address),
                    "an edge into the join carries `&p`"
                );
                edges += 1;
            }
        }
        assert_eq!(edges, 2, "both arms reach the join");
    }

    /// A recorded address's FIELD OFFSET is part of the address its consumer takes.
    ///
    #[test]
    fn subtracting_two_field_addresses_returns_the_signed_byte_distance() {
        for (left, right, distance) in [(8, 4, 4), (4, 8, -4)] {
            let (func, insts) = lower_recorded(
                "field address difference",
                vec![
                    Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                    Instruction::new(Opcode::Ldflda, field(left)),
                    Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                    Instruction::new(Opcode::Ldflda, field(right)),
                    Instruction::simple(Opcode::Sub),
                    Instruction::simple(Opcode::Ret),
                ],
            );
            assert_eq!(func.ret, Some(MirType::NativeInt));
            let address = |word| {
                let Inst::Convert { value, kind: ConvKind::RefToInt } =
                    insts.iter().find(|(id, _)| *id == word).unwrap().1
                else { panic!("expected address bits") };
                let Inst::FieldAddr { base, offset } =
                    insts.iter().find(|(id, _)| *id == value).unwrap().1
                else { panic!("expected a field address") };
                (base, offset as i32)
            };
            let (lhs, rhs) = insts.iter().find_map(|(_, inst)| match inst {
                Inst::Binary { op: BinOp::Sub, lhs, rhs } => Some((address(*lhs), address(*rhs))),
                _ => None,
            }).expect("subtract the two addresses");
            assert_eq!(lhs.0, rhs.0);
            assert_eq!(lhs.1 - rhs.1, distance);
        }
    }

    /// `s.B.ToString()` is `ldloca s; ldflda B; call Int32::ToString`, so the `int` printed is the one
    /// at `B`'s offset; and `p.f = default` as csc writes it, `ldloca p; ldflda f; initobj T`, zeroes
    /// that field alone, through its address, leaving `p` the same slot with its other fields intact.
    #[test]
    fn a_recorded_address_s_field_offset_is_part_of_the_address() {
        struct ToStringResolver;
        impl CallResolver for ToStringResolver {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(MirType::ObjectRef),
                    has_this: true,
                    target: CallTarget::Intrinsic(Intrinsic::IntToString),
                })
            }
            fn field_offset(&self, operand: &Operand) -> Option<u32> {
                Recorded.field_offset(operand)
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: true,
            local_var_sig: None,
            code: alloc::vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Ldflda, field(4)),
                Instruction::new(
                    Opcode::Call,
                    Operand::Token(lamella_token::Token::new(0x0A, 3))
                ),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body,
            &ToStringResolver,
            &[],
            &[recorded_struct()],
            Returns::FromBody,
            Narrowing::default(),
        )
        .expect("s.B.ToString() lowers");
        let insts: Vec<(ValueId, Inst)> = func
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter().cloned())
            .collect();
        let printed = insts
            .iter()
            .find_map(|(_, i)| match i {
                Inst::IntToString { value } => Some(*value),
                _ => None,
            })
            .expect("the int is converted");
        let Some(Inst::FieldLoad { base, offset: 4 }) = defined(&insts, printed) else {
            panic!(
                "s.B.ToString(): `B` is read at its offset, got {:?}",
                defined(&insts, printed)
            );
        };
        assert!(
            is_local_slot(&func, &insts, *base),
            "s.B.ToString(): `B` is read from `s`"
        );

        let (func, insts) = lower_recorded(
            "p.f = default (csc)",
            alloc::vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(31)),
                Instruction::new(Opcode::Stfld, field(0)),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Ldflda, field(8)),
                Instruction::new(
                    Opcode::Initobj,
                    Operand::Token(lamella_token::Token::new(0x02, 5))
                ),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Ldfld, field(0)),
                Instruction::simple(Opcode::Ret),
            ],
        );
        let slots: Vec<ValueId> = insts
            .iter()
            .filter(|(id, _)| is_local_slot(&func, &insts, *id))
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(
            slots.len(),
            1,
            "p.f = default: `p` keeps its one slot rather than a fresh zeroed one"
        );
        let zeroed = insts
            .iter()
            .find_map(|(_, i)| match i {
                Inst::FillBlock { dst, .. } => Some(*dst),
                _ => None,
            })
            .expect("p.f = default: the field is zeroed through its address");
        assert_eq!(
            defined(&insts, zeroed),
            Some(&Inst::FieldAddr {
                base: slots[0],
                offset: 8
            }),
            "p.f = default: the address zeroed is `p` at `f`'s offset"
        );
        let read = insts.iter().find_map(|(id, i)| match i {
            Inst::FieldLoad { base, offset: 0 } if *base == slots[0] => Some(*id),
            _ => None,
        });
        assert!(
            read.is_some(),
            "p.f = default: `p.X` is read back from the same slot"
        );
    }

    /// A `callvirt` tests its receiver for null BEFORE the call (ECMA-335 III.4.2), in one of two
    /// shapes. With no try around it the test is an `Inst::NullCheck` just ahead of the call, in the
    /// same block: the backend's compare and branch to the function's one stub. Inside a protected try
    /// the failure must reach the handler, so the segment ends at a check whose failure edge raises
    /// NullReferenceException there. A receiver that cannot be null is not tested -- a `newobj` result
    /// or a string literal, the call taking nothing else -- nor is one behind a `constrained.` prefix,
    /// which is an address.
    #[test]
    fn a_callvirt_tests_its_receiver_before_the_call() {
        use lamella_token::Token;
        struct Method(usize);
        impl CallResolver for Method {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: self.0,
                    has_result: true,
                    result_type: Some(MirType::I32),
                    has_this: true,
                    target: CallTarget::Internal(6),
                })
            }
            fn virtual_slot(&self, _: &Operand) -> Option<usize> {
                Some(5)
            }
            fn builtin_exception_tag(&self, _: &str, name: &str) -> Option<u32> {
                (name == "NullReferenceException").then_some(0x0000_4E52)
            }
            fn exception_tag(&self, _: &Operand) -> Option<u32> {
                Some(0x0000_CA7C)
            }
            fn is_catch_all_type(&self, _: &Operand) -> bool {
                true
            }
        }
        let callvirt = Instruction::new(Opcode::Callvirt, Operand::Token(Token::new(0x0A, 2)));
        let pushed_by = |opcode: Opcode, args: usize| {
            let code = [Instruction::simple(opcode), callvirt.clone()];
            null_receiver_operands(&code, 1, &Method(args))
        };
        assert_eq!(
            pushed_by(Opcode::Ldarg1, 1),
            Some(1),
            "an argument can be null"
        );
        assert_eq!(pushed_by(Opcode::Newobj, 1), None, "a new object cannot");
        assert_eq!(
            pushed_by(Opcode::Ldstr, 1),
            None,
            "nor can a string literal"
        );
        assert_eq!(
            pushed_by(Opcode::Newobj, 2),
            Some(2),
            "a new object ABOVE the receiver is an argument"
        );
        assert_eq!(
            pushed_by(Opcode::Constrained, 1),
            None,
            "a `constrained.` receiver is an address"
        );

        let lower = |code: Vec<Instruction>, handlers: Vec<EhClause>| {
            let body = MethodBodyImage {
                max_stack: 2,
                init_locals: true,
                local_var_sig: None,
                code: code.into_boxed_slice(),
                handlers: handlers.into_boxed_slice(),
            };
            let (func, _) = lower_method_typed(
                &body,
                &Method(1),
                &[MirType::ObjectRef],
                &[],
                Returns::FromBody,
                Narrowing::default(),
            )
            .unwrap();
            assert!(lamella_ir::verify(&func).is_ok());
            func
        };
        let raises_from_a_block = |func: &Function| {
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::ConstInt { value: 0x4E52, .. }))
        };

        let func = lower(
            vec![
                Instruction::simple(Opcode::Ldarg0),
                callvirt.clone(),
                Instruction::simple(Opcode::Ret),
            ],
            Vec::new(),
        );
        let entry = &func.blocks[func.entry.index()];
        let receiver = entry.params[0];
        let position =
            |wanted: &dyn Fn(&Inst) -> bool| entry.insts.iter().position(|(_, i)| wanted(i));
        let test = position(&|i| matches!(i, Inst::NullCheck { object } if *object == receiver));
        let call = position(&|i| matches!(i, Inst::CallVirtual { slot: 5, .. }));
        assert!(
            matches!((test, call), (Some(t), Some(c)) if t < c),
            "the receiver is tested just ahead of the call, in its block: {test:?}, {call:?}"
        );
        assert!(
            !raises_from_a_block(&func),
            "the raise is the backend's stub, not a block of this function's"
        );

        let func = lower(
            vec![
                Instruction::simple(Opcode::Ldarg0),
                callvirt.clone(),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ldarg0),
                callvirt.clone(),
                Instruction::simple(Opcode::Ret),
            ],
            Vec::new(),
        );
        let tests = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|(_, i)| matches!(i, Inst::NullCheck { .. }))
            .count();
        assert_eq!(
            tests, 1,
            "a value that passed the test is not null later in its block"
        );

        let func = lower(
            vec![
                Instruction::simple(Opcode::Ldarg0),
                callvirt,
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Ret),
            ],
            vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 4 },
                handler_range: lamella_cil::InstructionRange { start: 4, end: 6 },
                kind: EhKind::Catch(Token::new(0x01, 1)),
            }],
        );
        let receiver = func.blocks[func.entry.index()].params[0];
        let insts: Vec<&(ValueId, Inst)> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(
            insts.iter().any(
                |(_, i)| matches!(i, Inst::Compare { op: CmpOp::Eq, lhs, .. } if *lhs == receiver)
            ),
            "the receiver is compared with null ahead of the call"
        );
        assert!(
            raises_from_a_block(&func),
            "the failure edge raises NullReferenceException, routed to the handler"
        );
        assert!(
            !insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::NullCheck { .. })),
            "a stub that returns would skip the handler"
        );
    }

    /// The address a `callvirt`'s receiver test materializes for an `out` argument is mapped to the
    /// call's offset even where the receiver needs no test, so every block keeps one source row per
    /// instruction: `o.Read(out a); o.Read(out b);` tests `o` once, and the second call's `&b` is mapped
    /// all the same. Unmapped, its segment comes out short and every later row of it takes its
    /// neighbor's offset.
    #[test]
    fn a_receiver_tested_once_keeps_one_source_row_per_instruction() {
        use lamella_token::Token;
        struct Read;
        impl CallResolver for Read {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 2,
                    has_result: true,
                    result_type: Some(MirType::I32),
                    has_this: true,
                    target: CallTarget::Internal(6),
                })
            }
            fn virtual_slot(&self, _: &Operand) -> Option<usize> {
                Some(5)
            }
        }
        let pair = MirType::ValueType {
            handle: lamella_ir::TypeHandle(3),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let read = Instruction::new(Opcode::Callvirt, Operand::Token(Token::new(0x0A, 2)));
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                read.clone(),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(1)),
                read,
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, source) = lower_method_typed(
            &body,
            &Read,
            &[MirType::ObjectRef],
            &[pair, pair],
            Returns::FromBody,
            Narrowing::default(),
        )
        .unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let tests = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|(_, i)| matches!(i, Inst::NullCheck { .. }))
            .count();
        assert_eq!(tests, 1, "`o` is tested at its first call only");
        let second = func
            .blocks
            .iter()
            .rposition(|b| {
                b.insts
                    .iter()
                    .any(|(_, i)| matches!(i, Inst::CallVirtual { .. }))
            })
            .expect("the second call");
        assert!(
            !source.rows[second].is_empty(),
            "the second call's segment is mapped"
        );
        for (b, block) in func.blocks.iter().enumerate() {
            let rows = source.rows[b].len();
            assert!(
                rows == 0 || rows == block.insts.len(),
                "block {b}: {rows} source rows for {} instructions",
                block.insts.len()
            );
        }
    }

    /// A `constrained.` call at a REFERENCE type is made on the object its byref holds (ECMA-335 III.2.1):
    /// the field's address an `ldflda` leaves is read, and the object read is what the call dispatches on
    /// and what the receiver test tests. Taken as the object itself, the field's address was dispatched
    /// on, so `Field.ToString()` in a `Holder<string>` answered the holder's type name.
    #[test]
    fn a_constrained_call_at_a_reference_type_calls_on_the_object_its_byref_holds() {
        use lamella_token::Token;
        struct Reference;
        impl CallResolver for Reference {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(MirType::ObjectRef),
                    has_this: true,
                    target: CallTarget::Internal(6),
                })
            }
            fn virtual_slot(&self, _: &Operand) -> Option<usize> {
                Some(5)
            }
            fn field_offset(&self, _: &Operand) -> Option<u32> {
                Some(8)
            }
            fn box_is_noop(&self, _: &Operand) -> bool {
                true
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::Ldflda, Operand::Token(Token::new(0x04, 1))),
                Instruction::new(Opcode::Constrained, Operand::Token(Token::new(0x1B, 1))),
                Instruction::new(Opcode::Callvirt, Operand::Token(Token::new(0x0A, 2))),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body,
            &Reference,
            &[MirType::ObjectRef],
            &[],
            Returns::FromBody,
            Narrowing::default(),
        )
        .unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<&(ValueId, Inst)> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        let field = insts
            .iter()
            .find_map(|(id, i)| matches!(i, Inst::FieldAddr { offset: 8, .. }).then_some(*id))
            .expect("the field's address");
        let object = insts
            .iter()
            .find_map(|(id, i)| {
                matches!(i, Inst::FieldLoad { base, offset: 0 } if *base == field).then_some(*id)
            })
            .expect("the object is read out of the field");
        assert_eq!(func.value_type(object), Some(MirType::ObjectRef));
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::NullCheck { object: tested } if *tested == object)),
            "the object is tested for null"
        );
        assert!(
            insts.iter().any(|(_, i)| {
                matches!(i, Inst::CallVirtual { slot: 5, args, .. } if args.first() == Some(&object))
            }),
            "the call dispatches on the object, not on the field's address"
        );
    }

    #[test]
    fn initobj_carries_its_type_handle() {
        use lamella_token::Token;
        struct Sized;
        impl CallResolver for Sized {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                None
            }
            fn value_type_cell(&self, _operand: &Operand) -> Option<(u32, lamella_ir::RefWords, u32)> {
                Some((8, lamella_ir::RefWords::NONE, 4))
            }
        }
        let token = Token::new(0x02, 7);
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Initobj, Operand::Token(token)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &Sized).unwrap();
        assert!(func.value_types.iter().any(|t| matches!(
            t,
            MirType::ValueType { handle, size: 8, .. } if handle.0 == token.0
        )));
        assert!(lamella_ir::verify(&func).is_ok());
    }

    #[test]
    fn lowers_external_call_to_a_pinvoke() {
        struct Ext;
        impl CallResolver for Ext {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 0,
                    has_result: true,
                    result_type: Some(MirType::I32),
                    has_this: false,
                    target: CallTarget::External("MathLib.Answer.0".into()),
                })
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Call, Operand::None),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &Ext).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::PInvoke { import, .. } if &**import == "MathLib.Answer.0"
        )));
    }

    #[test]
    fn lowers_rvalue_newobj() {
        struct Ctor;
        impl CallResolver for Ctor {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 3,
                    has_result: false,
                    result_type: None,
                    has_this: true,
                    target: CallTarget::Internal(1),
                })
            }
            fn newobj_value_type(&self, _operand: &Operand) -> Option<MirType> {
                Some(MirType::ValueType {
                    handle: lamella_ir::TypeHandle(0),
                    size: 8,
                    refs: lamella_ir::RefWords::NONE,
                    align: 4,
                })
            }
        }
        let body = MethodBodyImage {
            max_stack: 3,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4S, Operand::Int8(40)),
                Instruction::simple(Opcode::LdcI42),
                Instruction::new(Opcode::Newobj, Operand::None),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &Ctor).unwrap();
        let insts: Vec<_> = func.blocks[0].insts.iter().map(|(_, i)| i).collect();
        assert!(insts.iter().any(|i| matches!(i, Inst::InitStruct)));
        assert!(
            insts
                .iter()
                .any(|i| matches!(i, Inst::FieldAddr { offset: 0, .. }))
        );
        let call = insts.iter().find_map(|i| match i {
            Inst::Call { callee, args } => Some((*callee, args.len())),
            _ => None,
        });
        assert_eq!(call, Some((1, 3)));
        assert!(matches!(func.ret, Some(MirType::ValueType { size: 8, .. })));
        assert!(lamella_ir::verify(&func).is_ok());
    }

    #[test]
    fn lowers_debug_writeline_to_semihosting() {
        struct DebugMock;
        impl CallResolver for DebugMock {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: false,
                    result_type: None,
                    has_this: false,
                    target: CallTarget::Intrinsic(Intrinsic::DebugWriteLine),
                })
            }
            fn user_string(&self, _operand: &Operand) -> Option<Box<[u16]>> {
                Some(alloc::vec![0x48u16, 0x69].into_boxed_slice())
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Ldstr, Operand::None),
                Instruction::new(Opcode::Call, Operand::None),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &DebugMock).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let text = func.blocks[0].insts.iter().find_map(|(_, i)| match i {
            Inst::SemihostWrite { text } => Some(text.clone()),
            _ => None,
        });
        assert_eq!(text.as_deref(), Some(&b"Hi\n\0"[..]));
    }

    #[test]
    fn lowers_console_writeline_int_to_writeint() {
        struct ConsoleMock;
        impl CallResolver for ConsoleMock {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: false,
                    result_type: None,
                    has_this: false,
                    target: CallTarget::Intrinsic(Intrinsic::ConsoleWriteLineInt),
                })
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4S, Operand::Int8(42)),
                Instruction::new(Opcode::Call, Operand::None),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &ConsoleMock).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            func.blocks[0]
                .insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::WriteInt { .. }))
        );
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn lowers_ldarga_for_a_struct_argument() {
        use lamella_token::Token;
        struct Fields;
        impl CallResolver for Fields {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                None
            }
            fn field_offset(&self, _operand: &Operand) -> Option<u32> {
                Some(0)
            }
        }
        let point = MirType::ValueType {
            handle: lamella_ir::TypeHandle(2),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdargaS, Operand::Variable(0)),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(99)),
                Instruction::new(Opcode::Stfld, Operand::Token(lamella_token::Token::new(0x04, 1))),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &Fields, &[point], &[], Returns::FromBody, Narrowing::default()).unwrap();
        let arg0 = func.blocks[0].params[0];
        assert!(
            func.blocks[0]
                .insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldStore { base, .. } if *base == arg0))
        );
        assert!(lamella_ir::verify(&func).is_ok());
    }

    #[test]
    fn i64_local_through_a_merge_is_typed() {
        let i64s = [MirType::I64, MirType::I64];
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::ConvI8),
                Instruction::simple(Opcode::Stloc0),
                Instruction::new(Opcode::BrS, Operand::Target(9)),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::ConvI8),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::LdcI43),
                Instruction::simple(Opcode::ConvI8),
                Instruction::simple(Opcode::Clt),
                Instruction::new(Opcode::BrtrueS, Operand::Target(4)),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Stloc1),
                Instruction::simple(Opcode::Ldloc1),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[], &i64s, Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::I64));
    }

    #[test]
    fn brtrue_on_a_reference_argument_lowers_and_verifies() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::BrtrueS, Operand::Target(4)),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Ret),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[MirType::ObjectRef], &[], Returns::FromBody, Narrowing::default()).unwrap();
        let cond = func
            .blocks
            .iter()
            .find_map(|b| match &b.terminator {
                Some(Terminator::Branch { cond, .. }) => Some(*cond),
                _ => None,
            })
            .expect("a conditional branch");
        assert_eq!(func.value_type(cond), Some(MirType::ObjectRef));
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::I32));
    }

    fn set_through_ref_body() -> MethodBodyImage {
        MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::simple(Opcode::StindRef),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        }
    }

    #[test]
    fn stind_ref_of_a_long_is_refused_and_of_a_reference_lowers() {
        let body = set_through_ref_body();
        let at_long =
            lower_method_typed(&body, &NoCalls, &[MirType::ManagedPtr, MirType::I64], &[], Returns::FromBody, Narrowing::default());
        assert_eq!(at_long.err(), Some(CilError::NonReferenceIndirect(Opcode::StindRef)));
        let at_string =
            lower_method_typed(&body, &NoCalls, &[MirType::ManagedPtr, MirType::ObjectRef], &[], Returns::FromBody, Narrowing::default());
        assert!(at_string.is_ok());
    }

    #[test]
    fn ldind_ref_through_a_ref_long_is_refused_and_through_a_ref_string_lowers() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::LdindRef),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let at = |pointee: MirType| {
            let pointees = [Some(pointee)];
            lower_method_typed(
                &body,
                &NoCalls,
                &[MirType::ManagedPtr],
                &[],
                Returns::FromBody,
                Narrowing { pointees: &pointees, ..Narrowing::default() },
            )
        };
        assert_eq!(at(MirType::I64).err(), Some(CilError::NonReferenceIndirect(Opcode::LdindRef)));
        assert!(at(MirType::ObjectRef).is_ok());
    }

    #[test]
    fn ldind_ref_of_a_long_local_is_refused() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::simple(Opcode::LdindRef),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let refused = lower_method_typed(&body, &NoCalls, &[], &[MirType::I64], Returns::FromBody, Narrowing::default());
        assert_eq!(refused.err(), Some(CilError::NonReferenceIndirect(Opcode::LdindRef)));
    }

    #[test]
    fn brtrue_on_a_64_bit_value_consults_both_words() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI8, Operand::Int64(0x1_0000_0000)),
                Instruction::new(Opcode::Brtrue, Operand::Target(4)),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Ret),
                Instruction::new(Opcode::LdcI4, Operand::Int32(42)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[], &[], Returns::FromBody, Narrowing::default()).unwrap();
        let cond = func
            .blocks
            .iter()
            .find_map(|b| match &b.terminator {
                Some(Terminator::Branch { cond, .. }) => Some(*cond),
                _ => None,
            })
            .expect("a conditional branch");
        assert_eq!(
            func.value_type(cond),
            Some(MirType::I32),
            "a branch condition must be one word"
        );
        let compares_64 = func.blocks.iter().flat_map(|b| &b.insts).any(|(v, i)| {
            *v == cond
                && matches!(
                    i,
                    Inst::Compare { op: CmpOp::Ne, lhs, .. }
                        if func.value_type(*lhs) == Some(MirType::I64)
                )
        });
        assert!(
            compares_64,
            "the int64 is compared against zero, never truncated to its low word"
        );
        assert!(lamella_ir::verify(&func).is_ok());
    }

    #[test]
    fn initobj_on_an_address_taken_scalar_local_zeroes_the_cell() {
        use lamella_token::Token;
        struct NativePrimitive;
        impl CallResolver for NativePrimitive {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn type_operand_mir(&self, _: &Operand) -> Option<MirType> {
                Some(MirType::NativeInt)
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Ldloca, Operand::Variable(0)),
                Instruction::new(Opcode::Initobj, Operand::Token(Token::new(0x02, 1))),
                Instruction::new(Opcode::Ldloc, Operand::Variable(0)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) =
            lower_method_typed(&body, &NativePrimitive, &[], &[MirType::NativeInt], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::FillBlock { .. })),
            "initobj of the memory-backed cell must zero it with a FillBlock"
        );
        assert_eq!(func.ret, Some(MirType::NativeInt));
    }

    #[test]
    fn ldflda_on_a_reference_this_makes_a_field_address() {
        use lamella_token::Token;
        struct FieldAt0;
        impl CallResolver for FieldAt0 {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn field_offset(&self, _: &Operand) -> Option<u32> {
                Some(0)
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::Ldflda, Operand::Token(lamella_token::Token::new(0x04, 1))),
                Instruction::simple(Opcode::LdindI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &FieldAt0, &[MirType::ObjectRef], &[], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::FieldAddr { .. })),
            "ldflda on a reference base must materialize a FieldAddr pointer"
        );
        assert_eq!(func.ret, Some(MirType::I32));
    }

    #[test]
    fn ldtoken_of_a_type_pushes_its_descriptor_address() {
        use lamella_token::Token;
        struct TypeHandleFor;
        impl CallResolver for TypeHandleFor {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn runtime_type_handle(&self, _: &Operand) -> Option<lamella_ir::TypeHandle> {
                Some(lamella_ir::TypeHandle(0x0200_0037))
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Ldtoken, Operand::Token(Token::new(0x02, 55))),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &TypeHandleFor, &[], &[], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            func.blocks.iter().flat_map(|b| &b.insts).any(|(_, i)| matches!(
                i,
                Inst::TypeDescAddr { handle } if *handle == lamella_ir::TypeHandle(0x0200_0037)
            )),
            "ldtoken must lower to a TypeDescAddr of the resolved type handle"
        );
    }

    #[test]
    fn ldloca_of_a_reference_local_escaping_to_a_call_lowers() {
        struct OneArgVoid;
        impl CallResolver for OneArgVoid {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: false,
                    result_type: None,
                    has_this: false,
                    target: CallTarget::Internal(7),
                })
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Ldloca, Operand::Variable(0)),
                Instruction::new(Opcode::Call, Operand::None),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &OneArgVoid, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::FieldAddr { .. })),
            "ldloca of a memory-homed reference local must materialize a FieldAddr"
        );
        assert!(
            func.value_types
                .iter()
                .any(|t| crate::stackmaps::is_ref_cell(*t)),
            "the reference local must memory-home as a REF_CELL_HANDLE cell"
        );
    }

    /// Every method takes `arguments` values, the first of them its receiver when `receiver` says so, and returns one. A
    /// `constrained.` prefix names a reference type.
    struct Calls {
        arguments: usize,
        receiver: bool,
    }

    impl CallResolver for Calls {
        fn resolve(&self, _: &Operand) -> Option<CallInfo> {
            Some(CallInfo {
                args: self.arguments,
                has_result: true,
                result_type: Some(MirType::I32),
                has_this: self.receiver,
                target: CallTarget::Internal(7),
            })
        }
        fn field_offset(&self, _: &Operand) -> Option<u32> {
            Some(0)
        }
        fn field_type(&self, _: &Operand) -> Option<MirType> {
            Some(MirType::I32)
        }
        fn box_is_noop(&self, _: &Operand) -> bool {
            true
        }
    }

    const PAIR: MirType =
        MirType::ValueType { handle: TypeHandle(0x0200_0002), size: 8, align: 4, refs: lamella_ir::RefWords::NONE };

    fn lower_with_arguments(code: &[(Opcode, Operand)], arguments: &[MirType], calls: &Calls) -> Result<Function, CilError> {
        let body = MethodBodyImage {
            max_stack: 4,
            init_locals: false,
            local_var_sig: None,
            code: code.iter().map(|(opcode, operand)| Instruction::new(*opcode, operand.clone())).collect(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let returns = Returns::Value(MirType::I32);
        let (func, _) = lower_method_typed(&body, calls, arguments, &[], returns, Narrowing::default())?;
        assert!(lamella_ir::verify(&func).is_ok(), "{:?}", lamella_ir::verify(&func));
        Ok(func)
    }

    fn cells_of_references(func: &Function) -> usize {
        func.value_types.iter().filter(|ty| crate::stackmaps::is_ref_cell(**ty)).count()
    }

    fn instructions(func: &Function) -> impl Iterator<Item = &(ValueId, Inst)> {
        func.blocks.iter().flat_map(|block| &block.insts)
    }

    #[test]
    fn the_address_of_a_reference_argument_is_the_address_of_a_cell_that_the_collector_traces() {
        // `int M(object o) { return Foo(ref o); }`
        let func = lower_with_arguments(
            &[
                (Opcode::LdargaS, Operand::Variable(0)),
                (Opcode::Call, Operand::None),
                (Opcode::Ret, Operand::None),
            ],
            &[MirType::ObjectRef],
            &Calls { arguments: 1, receiver: false },
        )
        .unwrap();
        assert_eq!(cells_of_references(&func), 1);
        let argument = func.blocks[0].params[0];
        let filled = instructions(&func).find_map(|(_, inst)| match inst {
            Inst::FieldStore { base, value, .. } if *value == argument => Some(*base),
            _ => None,
        });
        let passed = instructions(&func).find_map(|(_, inst)| match inst {
            Inst::FieldAddr { base, .. } => Some(*base),
            _ => None,
        });
        assert!(filled.is_some(), "the cell takes the value that came in");
        assert_eq!(passed, filled, "the callee is given the address of the cell, and not one in the object");
    }

    #[test]
    fn a_generic_call_on_a_reference_argument_needs_no_cell_until_something_comes_between() {
        // `a.Equals(b)` with two values of a type parameter that is a class: the receiver is the object itself.
        let equals = |between: &[(Opcode, Operand)]| {
            let mut code = vec![(Opcode::LdargaS, Operand::Variable(0))];
            code.extend_from_slice(between);
            code.extend([
                (Opcode::Constrained, Operand::Token(lamella_token::Token::new(0x1B, 1))),
                (Opcode::Callvirt, Operand::Token(lamella_token::Token::new(0x0A, 1))),
                (Opcode::Ret, Operand::None),
            ]);
            lower_with_arguments(&code, &[MirType::ObjectRef, MirType::ObjectRef], &Calls { arguments: 2, receiver: true }).unwrap()
        };
        let plain = equals(&[(Opcode::Ldarg1, Operand::None)]);
        assert_eq!(cells_of_references(&plain), 0);
        let receiver = instructions(&plain).find_map(|(_, inst)| match inst {
            Inst::Call { args, .. } => args.first().copied(),
            _ => None,
        });
        assert_eq!(receiver, Some(plain.blocks[0].params[0]), "the call is made on the argument's own object");
        let computed = equals(&[
            (Opcode::LdcI41, Operand::None),
            (Opcode::LdcI42, Operand::None),
            (Opcode::Add, Operand::None),
            (Opcode::Box, Operand::Token(lamella_token::Token::new(0x01, 1))),
        ]);
        assert_eq!(cells_of_references(&computed), 0);

        // `a.Equals(b == null ? a : b)`: the address waits on the stack while the condition branches.
        let conditional = equals(&[
            (Opcode::Ldarg1, Operand::None),
            (Opcode::BrtrueS, Operand::Target(5)),
            (Opcode::Ldarg0, Operand::None),
            (Opcode::BrS, Operand::Target(6)),
            (Opcode::Ldarg1, Operand::None),
        ]);
        assert_eq!(cells_of_references(&conditional), 1);
    }

    #[test]
    fn an_argument_that_nothing_can_hold_in_memory_has_no_address() {
        // The address of a managed pointer: no C# source takes one, and the pointer's own value is not it.
        let refused = lower_with_arguments(
            &[
                (Opcode::LdargaS, Operand::Variable(0)),
                (Opcode::Call, Operand::None),
                (Opcode::Ret, Operand::None),
            ],
            &[MirType::ManagedPtr],
            &Calls { arguments: 1, receiver: false },
        );
        assert_eq!(refused.unwrap_err(), CilError::Unsupported(Opcode::Ldarga));
    }

    #[test]
    fn a_structure_argument_is_copied_where_it_waits_for_a_change_and_nowhere_else() {
        let copies = |code: &[(Opcode, Operand)], calls: &Calls| {
            let func = lower_with_arguments(code, &[PAIR], calls).unwrap();
            instructions(&func).filter(|(_, inst)| matches!(inst, Inst::CopyStruct { .. })).count()
        };
        let method = &Calls { arguments: 1, receiver: true };
        // `p.Raise(); return p.A;`: the field is read at once.
        let raised = [
            (Opcode::LdargaS, Operand::Variable(0)),
            (Opcode::Call, Operand::None),
            (Opcode::Pop, Operand::None),
            (Opcode::Ldarg0, Operand::None),
            (Opcode::Ldfld, Operand::None),
            (Opcode::Ret, Operand::None),
        ];
        assert_eq!(copies(&raised, method), 0);
        // `Two(p, p.Raise())`: the first `p` waits for the call of `Raise`.
        let waiting = [
            (Opcode::Ldarg0, Operand::None),
            (Opcode::LdargaS, Operand::Variable(0)),
            (Opcode::Call, Operand::None),
            (Opcode::Pop, Operand::None),
            (Opcode::Ldfld, Operand::None),
            (Opcode::Ret, Operand::None),
        ];
        assert_eq!(copies(&waiting, method), 1);
        // Reading fields through the address changes nothing.
        let reading = [
            (Opcode::Ldarg0, Operand::None),
            (Opcode::LdargaS, Operand::Variable(0)),
            (Opcode::Ldflda, Operand::None),
            (Opcode::Ldfld, Operand::None),
            (Opcode::Pop, Operand::None),
            (Opcode::Ldfld, Operand::None),
            (Opcode::Ret, Operand::None),
        ];
        assert_eq!(copies(&reading, method), 0);
    }

    #[test]
    fn a_may_trap_access_carries_the_eval_stack_below_its_operands() {
        struct TrapArray;
        impl CallResolver for TrapArray {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
                Some(0x8000_0001)
            }
        }
        let body = MethodBodyImage {
            max_stack: 4,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ldarg2),
                Instruction::simple(Opcode::LdelemI4),
                Instruction::simple(Opcode::StelemI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body,
            &TrapArray,
            &[MirType::ObjectRef, MirType::I32, MirType::I32],
            &[],
            Returns::FromBody,
            Narrowing::default(),
        )
        .unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
    }

    #[test]
    fn a_checked_conversion_outside_a_try_is_still_range_checked() {
        struct TaggedOverflow;
        const TAG: u32 = 0x00C0_FFEE;
        impl CallResolver for TaggedOverflow {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
                Some(TAG)
            }
        }
        let raises_overflow = |op: Opcode| {
            let body = MethodBodyImage {
                max_stack: 2,
                init_locals: false,
                local_var_sig: None,
                code: vec![
                    Instruction::simple(Opcode::Ldarg0),
                    Instruction::simple(op),
                    Instruction::simple(Opcode::Ret),
                ]
                .into_boxed_slice(),
                handlers: Vec::new().into_boxed_slice(),
            };
            let (func, _) = lower_method_typed(&body, &TaggedOverflow, &[MirType::I64], &[], Returns::FromBody, Narrowing::default())
                .expect("a checked narrowing lowers with no enclosing try");
            assert!(lamella_ir::verify(&func).is_ok());
            func.blocks.iter().flat_map(|b| &b.insts).any(|(_, inst)| {
                matches!(inst, Inst::ConstInt { value, .. } if *value == i64::from(TAG))
            })
        };
        assert!(
            raises_overflow(Opcode::ConvOvfI4),
            "conv.ovf.i4 with no enclosing try must still raise OverflowException on a value the \
             target cannot hold -- the exception PROPAGATES to a caller that may catch it, which is \
             why a cast is unconditional here too"
        );
        assert!(
            !raises_overflow(Opcode::ConvI4),
            "conv.i4 is unchecked and must not raise: it truncates by definition"
        );
    }


    /// A resolver that resolves nothing and tags every builtin exception, so a checked op's trap
    /// leader is emitted and findable. The shape `a_checked_conversion_outside_a_try_is_still_range_checked`
    /// uses, lifted so the width and float tests below share it.
    struct TagsEveryException;

    impl CallResolver for TagsEveryException {
        fn resolve(&self, _: &Operand) -> Option<CallInfo> {
            None
        }
        fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
            Some(0x00C0_FFEE)
        }
    }

    /// Lowers `body` with two arguments of `arg` type and returns the function.
    fn lower_two_arg(body: MethodBodyImage, arg: MirType) -> Result<Function, CilError> {
        lower_method_typed(&body, &TagsEveryException, &[arg, arg], &[], Returns::FromBody, Narrowing::default()).map(|(f, _)| f)
    }

    /// A two-argument body applying one binary opcode: `T M(T a, T b) { return a OP b; }`.
    fn binary_body(op: Opcode) -> MethodBodyImage {
        MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::simple(op),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        }
    }





    /// The multiply at the operand width must be reachable only after the overflow check.
    fn assert_multiply_is_entered_only_through_its_check(func: &Function) {
        let tag = i64::from(0x00C0_FFEE_u32);
        let holds_operation = |block: &BasicBlock| {
            block.insts.iter().any(|(value, inst)| {
                matches!(inst, Inst::Binary { op: BinOp::Mul, .. })
                    && func.value_types[value.index()] == func.value_types[func.blocks[0].params[0].index()]
            })
        };
        let operation: Vec<usize> = (0..func.blocks.len())
            .filter(|&b| holds_operation(&func.blocks[b]))
            .collect();
        assert_eq!(
            operation.len(),
            1,
            "one block holds the checked multiply, found {operation:?}"
        );
        let op = operation[0];
        let successors = |block: &BasicBlock| -> Vec<usize> {
            match &block.terminator {
                Some(Terminator::Jump { target, .. }) => vec![target.index()],
                Some(Terminator::Branch {
                    if_true, if_false, ..
                }) => vec![if_true.index(), if_false.index()],
                _ => Vec::new(),
            }
        };
        let entering: Vec<usize> = (0..func.blocks.len())
            .filter(|&b| successors(&func.blocks[b]).contains(&op))
            .collect();
        assert_eq!(
            entering.len(),
            1,
            "the multiply must be entered only through its check, but blocks {entering:?} reach it"
        );
        let Some(Terminator::Branch {
            if_true, if_false, ..
        }) = &func.blocks[entering[0]].terminator
        else {
            panic!(
                "the block entering the multiply must end in its check, got {:?}",
                func.blocks[entering[0]].terminator
            );
        };
        let failure = if if_true.index() == op {
            if_false.index()
        } else {
            if_true.index()
        };
        assert!(
            matches!(
                func.blocks[failure].insts.first(),
                Some((_, Inst::ConstInt { value, .. })) if *value == tag
            ),
            "the check's other edge must raise OverflowException"
        );
    }

    /// Lowers `code` as `int M(int a, int c)` and asserts the result verifies.
    fn lower_checked_join(code: Vec<Instruction>) -> Function {
        let body = MethodBodyImage {
            max_stack: 4,
            init_locals: false,
            local_var_sig: None,
            code: code.into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_two_arg(body, MirType::I32).expect("a checked multiply at a join lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        func
    }

    #[test]
    fn a_checked_operation_at_a_join_is_checked_on_the_arm_that_branches_to_it() {
        let func = lower_checked_join(vec![
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::Ldarg1),
            Instruction::new(Opcode::BrfalseS, Operand::Target(5)),
            Instruction::simple(Opcode::LdcI48),
            Instruction::new(Opcode::BrS, Operand::Target(6)),
            Instruction::simple(Opcode::LdcI47),
            Instruction::simple(Opcode::MulOvf),
            Instruction::simple(Opcode::Ret),
        ]);
        assert_multiply_is_entered_only_through_its_check(&func);
    }

    #[test]
    fn a_checked_operation_at_a_join_is_checked_on_a_conditional_branch_to_it() {
        let func = lower_checked_join(vec![
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::LdcI48),
            Instruction::simple(Opcode::Ldarg1),
            Instruction::new(Opcode::BrtrueS, Operand::Target(6)),
            Instruction::simple(Opcode::Pop),
            Instruction::simple(Opcode::LdcI47),
            Instruction::simple(Opcode::MulOvf),
            Instruction::simple(Opcode::Ret),
        ]);
        assert_multiply_is_entered_only_through_its_check(&func);
    }

    #[test]
    fn a_checked_operation_at_a_join_is_checked_on_a_switch_case_to_it() {
        let func = lower_checked_join(vec![
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::LdcI48),
            Instruction::simple(Opcode::Ldarg1),
            Instruction::new(Opcode::Switch, Operand::Switch(vec![6].into())),
            Instruction::simple(Opcode::Pop),
            Instruction::simple(Opcode::LdcI47),
            Instruction::simple(Opcode::MulOvf),
            Instruction::simple(Opcode::Ret),
        ]);
        assert_multiply_is_entered_only_through_its_check(&func);
    }

    #[test]
    fn a_checked_operation_at_a_join_keeps_the_value_below_its_operands() {
        let func = lower_checked_join(vec![
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::Ldarg1),
            Instruction::new(Opcode::BrfalseS, Operand::Target(6)),
            Instruction::simple(Opcode::LdcI48),
            Instruction::new(Opcode::BrS, Operand::Target(7)),
            Instruction::simple(Opcode::LdcI47),
            Instruction::simple(Opcode::MulOvf),
            Instruction::simple(Opcode::Xor),
            Instruction::simple(Opcode::Ret),
        ]);
        assert_multiply_is_entered_only_through_its_check(&func);
    }

    /// A catch-all resolver that selects the native or flat exception format.
    struct CatchAllWithMessage<const OBJECTS: bool>;

    impl<const OBJECTS: bool> CallResolver for CatchAllWithMessage<OBJECTS> {
        fn carries_exception_objects(&self) -> bool {
            OBJECTS
        }
        fn can_omit_exception_ctor(&self, _: &Operand) -> bool {
            true
        }
        fn exception_tag(&self, _: &Operand) -> Option<u32> {
            self.builtin_exception_tag("System", "Exception")
        }
        fn resolve(&self, _: &Operand) -> Option<CallInfo> {
            None
        }
        fn is_catch_all_type(&self, _: &Operand) -> bool {
            true
        }
        fn builtin_exception_tag(&self, namespace: &str, name: &str) -> Option<u32> {
            Some(lamella_metadata::exception_tag_for_name(namespace, name))
        }
        fn exception_message_offset(&self) -> Option<u32> {
            Some(4)
        }
    }

    #[test]
    fn unread_throw_stores_null_before_loading_the_tag() {
        let body = binding_handler(vec![Instruction::new(Opcode::Leave, Operand::Target(4))]);
        let (func, _) = lower_method_typed(
            &body, &CatchAllWithMessage::<true>, &[], &[MirType::ObjectRef],
            Returns::FromBody, Narrowing::default(),
        ).unwrap();
        lamella_ir::verify(&func).unwrap();
        let block = &func.blocks[0];
        let payload = stored_word(block, G_EXCEPTION_MESSAGE_OFFSET).unwrap();
        let tag = stored_word(block, G_EXCEPTION_TAG_OFFSET).unwrap();
        assert!(matches!(defined_in(&func, payload),
            Some((_, Inst::ConstInt { ty: MirType::ObjectRef, value: 0 }))));
        assert!(matches!(block.insts.as_slice(), [
            ..,
            (_, Inst::StaticStore { value, offset: G_EXCEPTION_MESSAGE_OFFSET, .. }),
            (literal, Inst::ConstInt { ty: MirType::I32, .. }),
            (_, Inst::StaticStore { offset: G_EXCEPTION_TAG_OFFSET, .. }),
        ] if *value == payload && *literal == tag));
    }

    #[test]
    fn unread_throw_numbers_the_rethrow_payload_before_dispatch() {
        let catch = EhKind::Catch(lamella_token::Token::new(0x01, 1));
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Throw),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Rethrow),
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                Instruction::simple(Opcode::LdcI44),
                Instruction::simple(Opcode::Ret),
            ].into_boxed_slice(),
            handlers: vec![
                EhClause {
                    try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                    handler_range: lamella_cil::InstructionRange { start: 2, end: 4 },
                    kind: catch.clone(),
                },
                EhClause {
                    try_range: lamella_cil::InstructionRange { start: 0, end: 4 },
                    handler_range: lamella_cil::InstructionRange { start: 4, end: 6 },
                    kind: catch,
                },
            ].into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body, &CatchAllWithMessage::<true>, &[MirType::ObjectRef], &[],
            Returns::FromBody, Narrowing::default(),
        ).unwrap();
        lamella_ir::verify(&func).unwrap();
        let rethrow = func.blocks.iter().find(|block| {
            stored_word(block, G_EXCEPTION_TAG_OFFSET).is_some()
                && block.insts.iter().any(|(_, inst)| matches!(inst,
                    Inst::StaticLoad { offset: G_EXCEPTION_MESSAGE_OFFSET, .. }))
        }).expect("the inner handler restores the saved exception");
        let Some(Terminator::Jump { target, .. }) = rethrow.terminator else { panic!() };
        let dispatch = func.blocks[target.0 as usize].insts[0].0;
        let [.., (payload, Inst::StaticStore { offset: G_EXCEPTION_MESSAGE_OFFSET, .. }),
            (tag, Inst::StaticStore { offset: G_EXCEPTION_TAG_OFFSET, .. })] = rethrow.insts.as_slice()
        else { panic!("the two stores must stay together") };
        assert!(payload.index() < dispatch.index() && dispatch.index() < tag.index());
    }

    #[test]
    fn implicit_fault_without_a_factory_arm_refuses_native_lowering() {
        let mut types = Vec::new();
        let mut insts = Vec::new();
        assert_eq!(
            emit_builtin_exception("UnknownException", &CatchAllWithMessage::<true>, &mut types, &mut insts),
            Err(CilError::UnsupportedControlFlow(ControlFlowGap::NoBuiltinExceptionTag)),
        );
        assert!(insts.is_empty());
    }

    #[test]
    fn a_catch_that_starts_with_unbox_any_checks_the_returned_object() {
        struct Guard;
        impl CallResolver for Guard {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn carries_exception_objects(&self) -> bool {
                true
            }
            fn builtin_exception_tag(&self, namespace: &str, name: &str) -> Option<u32> {
                Some(lamella_metadata::exception_tag_for_name(namespace, name))
            }
            fn exception_tag(&self, _: &Operand) -> Option<u32> {
                self.builtin_exception_tag("System", "ArgumentException")
            }
            fn is_catch_all_type(&self, operand: &Operand) -> bool {
                *operand == Operand::Token(lamella_token::Token::new(0x01, 2))
            }
            fn box_is_noop(&self, _: &Operand) -> bool {
                true
            }
            fn closed_cast_target(&self, _: &Operand) -> Option<ClosedCastTarget> {
                Some(ClosedCastTarget::Chain(lamella_ir::TypeHandle(0x02000002)))
            }
        }

        // csc starts a catch (T e) with unbox.any !0, before the first store.
        let parameter = lamella_token::Token::new(0x1b, 1);
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Throw),
                Instruction::new(Opcode::UnboxAny, Operand::Token(parameter)),
                Instruction::simple(Opcode::Stloc0),
                Instruction::new(Opcode::Leave, Operand::Target(7)),
                Instruction::simple(Opcode::Stloc0),
                Instruction::new(Opcode::Leave, Operand::Target(7)),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ret),
            ].into_boxed_slice(),
            handlers: vec![
                EhClause {
                    try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                    handler_range: lamella_cil::InstructionRange { start: 2, end: 5 },
                    kind: EhKind::Catch(parameter),
                },
                EhClause {
                    try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                    handler_range: lamella_cil::InstructionRange { start: 5, end: 7 },
                    kind: EhKind::Catch(lamella_token::Token::new(0x01, 2)),
                },
            ].into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body, &Guard, &[MirType::ObjectRef], &[MirType::ObjectRef],
            Returns::FromBody, Narrowing::default(),
        ).unwrap();
        lamella_ir::verify(&func).unwrap();
        assert!(func.blocks.iter().flat_map(|b| &b.insts).any(|(_, inst)| {
            matches!(inst, Inst::TypeDescAddr { handle } if handle.0 == 0x02000002)
        }));
    }

    #[test]
    fn implicit_fault_rethrow_skips_a_handler_that_cannot_catch_exhaustion() {
        struct NullReference;
        impl CallResolver for NullReference {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn carries_exception_objects(&self) -> bool {
                true
            }
            fn builtin_exception_tag(&self, namespace: &str, name: &str) -> Option<u32> {
                Some(lamella_metadata::exception_tag_for_name(namespace, name))
            }
            fn exception_tag(&self, _: &Operand) -> Option<u32> {
                self.builtin_exception_tag("System", "NullReferenceException")
            }
            fn is_catch_all_type(&self, operand: &Operand) -> bool {
                *operand == Operand::Token(lamella_token::Token::new(0x01, 2))
            }
        }
        check_implicit_fault_rethrow(&NullReference, false);
    }

    #[test]
    fn implicit_fault_rethrow_in_a_catch_all_uses_the_returned_objects_type() {
        check_implicit_fault_rethrow(&CatchAllWithMessage::<true>, true);
    }

    fn check_implicit_fault_rethrow(resolver: &dyn CallResolver, catches_exhaustion: bool) {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldnull),
                Instruction::simple(Opcode::Throw),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Rethrow),
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::Leave, Operand::Target(8)),
                Instruction::simple(Opcode::Ret),
            ].into_boxed_slice(),
            handlers: vec![
                EhClause {
                    try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                    handler_range: lamella_cil::InstructionRange { start: 2, end: 6 },
                    kind: EhKind::Catch(lamella_token::Token::new(0x01, 1)),
                },
                EhClause {
                    try_range: lamella_cil::InstructionRange { start: 0, end: 6 },
                    handler_range: lamella_cil::InstructionRange { start: 6, end: 8 },
                    kind: EhKind::Catch(lamella_token::Token::new(0x01, 2)),
                },
            ].into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body, resolver, &[], &[MirType::ObjectRef],
            Returns::Void, Narrowing::default(),
        ).unwrap();
        lamella_ir::verify(&func).unwrap();
        let calls: Vec<_> = func.blocks.iter().flat_map(|b| {
            b.insts.iter().filter_map(move |(id, inst)| match inst {
                Inst::PInvoke { import, args } if &**import == "__lamella_caught_exception" =>
                    Some((b, *id, args)),
                _ => None,
            })
        }).collect();
        assert_eq!(calls.len(), 1, "only the inner catch reads its binding");
        let (entry, object, args) = calls[0];
        assert_eq!(args.len(), 3);
        assert!(matches!(defined_in(&func, args[2]),
            Some((_, Inst::ConstInt { ty: MirType::I32, value })) if *value == i64::from(catches_exhaustion)));
        assert!(loads_word(&func, args[1], G_EXCEPTION_MESSAGE_OFFSET));
        assert_eq!(func.value_type(object), Some(MirType::ObjectRef));
        let rethrow = func.blocks.iter().position(|b| {
            stored_word(b, G_EXCEPTION_MESSAGE_OFFSET) == Some(object)
        }).expect("a rethrow must restore the same object");
        if catches_exhaustion {
            assert!(!matches!(entry.terminator, Some(Terminator::Branch { cond, .. }) if cond == object));
            let saved = stored_word(&func.blocks[rethrow], G_EXCEPTION_TAG_OFFSET).unwrap();
            assert_ne!(saved, args[0], "the reserve can have a different type from the initial fault");
            return;
        }
        let Some(Terminator::Branch { cond, if_true, if_false, .. }) = entry.terminator
        else { panic!("a failed allocation must bypass the rethrow") };
        assert_eq!(cond, object);
        assert!(reached_from(&func, if_true.index())[rethrow]);
        let failure = reached_from(&func, if_false.index());
        assert!(!failure[rethrow]);
        assert!(func.blocks.iter().enumerate().any(|(i, b)| {
            failure[i] && stored_word(b, G_EXCEPTION_TAG_OFFSET).is_some()
        }), "the outer catch must take the replacement exception");
    }

    #[test]
    fn exception_filters_are_refused_before_a_single_block_is_lowered() {
        check_filter_refusal(false);
    }

    #[test]
    fn exception_filters_are_refused_before_a_type_check_is_lowered() {
        check_filter_refusal(true);
    }

    fn check_filter_refusal(typed: bool) {
        use lamella_cil::InstructionRange;
        let mut code = vec![
            Instruction::simple(Opcode::Ldnull),
            Instruction::simple(Opcode::Throw),
        ];
        if typed {
            let class = lamella_token::Token::new(0x01, 1);
            code.push(Instruction::new(Opcode::Isinst, Operand::Token(class)));
            code.push(Instruction::simple(Opcode::Dup));
            code.push(Instruction::new(Opcode::BrtrueS, Operand::Target(8)));
            code.push(Instruction::simple(Opcode::Pop));
            code.push(Instruction::simple(Opcode::LdcI40));
            code.push(Instruction::new(Opcode::BrS, Operand::Target(10)));
        }
        code.push(Instruction::simple(Opcode::Pop));
        code.push(Instruction::simple(Opcode::LdcI41));
        code.push(Instruction::simple(Opcode::Endfilter));
        let start = code.len() as u32;
        code.push(Instruction::simple(Opcode::Pop));
        code.push(Instruction::new(Opcode::LeaveS, Operand::Target(start + 2)));
        code.push(Instruction::simple(Opcode::Ret));
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: true,
            local_var_sig: None,
            code: code.into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: InstructionRange { start: 0, end: 2 },
                handler_range: InstructionRange { start, end: start + 2 },
                kind: EhKind::Filter { filter_start: 2 },
            }].into_boxed_slice(),
        };
        let error = lower_method_debug_with(&body, &TagsEveryException)
            .expect_err("refuse a method with an exception filter");
        assert!(alloc::format!("{error}").contains("exception filter"), "{error}");
    }

    #[test]
    fn an_initializer_failure_needs_a_stable_wrapper_to_escape() {
        struct Initializer;
        impl CallResolver for Initializer {
            fn carries_exception_objects(&self) -> bool {
                true
            }
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 0,
                    has_result: false,
                    result_type: None,
                    has_this: false,
                    target: CallTarget::Internal(9),
                })
            }
            fn exception_tag(&self, _: &Operand) -> Option<u32> {
                self.builtin_exception_tag("System", "TypeInitializationException")
            }
            fn builtin_exception_tag(&self, namespace: &str, name: &str) -> Option<u32> {
                Some(lamella_metadata::exception_tag_for_name(namespace, name))
            }
        }

        let mut body = MethodBodyImage {
            max_stack: 1,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token::new(0x06, 9))),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Stloc1),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                Instruction::simple(Opcode::Ldloc1),
                Instruction::simple(Opcode::Ret),
            ].into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                handler_range: lamella_cil::InstructionRange { start: 2, end: 6 },
                kind: EhKind::Catch(lamella_token::Token::new(0x01, 1)),
            }].into_boxed_slice(),
        };
        let lower = |body: &MethodBodyImage| {
            lower_method_typed(
                body, &Initializer, &[MirType::ObjectRef], &[MirType::ObjectRef; 2],
                Returns::FromBody, Narrowing::default(),
            )
        };
        let check = |body: &MethodBodyImage| {
            let (func, _) = lower(body).expect("a wrapper can outlive the handler");
            lamella_ir::verify(&func).unwrap();
            assert!(func.blocks.iter().any(|block| block.insts.iter().any(|(_, inst)| {
                matches!(inst, Inst::PInvoke { import, .. } if &**import == CAUGHT_EXCEPTION)
            })));
        };
        check(&body);

        // Throwing an existing wrapper gives the handler that same object.
        body.code[0] = Instruction::simple(Opcode::Ldarg0);
        body.code[1] = Instruction::simple(Opcode::Throw);
        check(&body);
    }

    #[test]
    fn exception_format_preserves_the_object_when_a_local_outlives_the_handler() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Throw),
                Instruction::simple(Opcode::Stloc0),
                Instruction::new(Opcode::Leave, Operand::Target(4)),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ret),
            ].into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                handler_range: lamella_cil::InstructionRange { start: 2, end: 4 },
                kind: EhKind::Catch(lamella_token::Token::new(0x01, 1)),
            }].into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body, &CatchAllWithMessage::<true>, &[MirType::ObjectRef], &[MirType::ObjectRef],
            Returns::FromBody, Narrowing::default(),
        ).unwrap();
        lamella_ir::verify(&func).unwrap();
        let payload = func.blocks.iter().flat_map(|block| &block.insts).find_map(|(_, i)| {
            if let Inst::LoadTypeDesc { object } = i { Some(*object) } else { None }
        }).expect("the thrown object supplies the tag");
        assert!(func.blocks.iter().flat_map(|b| &b.insts).any(|(_, i)| matches!(
            i, Inst::StaticStore { offset: G_EXCEPTION_MESSAGE_OFFSET, value, .. } if *value == payload
        )), "throw must publish the original reference");
        assert!(func.blocks.iter().flat_map(|b| &b.insts).any(|(id, i)| matches!(
            i, Inst::StaticLoad { offset: G_EXCEPTION_MESSAGE_OFFSET, .. }
        ) && func.value_types[id.index()] == MirType::ObjectRef),
            "the handler needs the reference even if only its continuation reads the local");
    }

    #[test]
    fn a_rethrow_after_a_branch_in_its_handler_lowers_and_restores_the_message() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Throw),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::new(Opcode::BrfalseS, Operand::Target(6)),
                Instruction::simple(Opcode::Rethrow),
                Instruction::new(Opcode::Leave, Operand::Target(7)),
                Instruction::new(Opcode::LdcI4, Operand::Int32(42)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                handler_range: lamella_cil::InstructionRange { start: 2, end: 7 },
                kind: EhKind::Catch(lamella_token::Token(0x0100_0001)),
            }]
            .into_boxed_slice(),
        };
        let func = lower_method_typed(
            &body,
            &CatchAllWithMessage::<false>,
            &[MirType::ObjectRef, MirType::I32],
            &[],
            Returns::FromBody,
            Narrowing::default(),
        )
        .expect("a rethrow after a branch in its handler lowers")
        .0;
        assert!(lamella_ir::verify(&func).is_ok());
        // The object and null paths each establish their message. The rethrow restores the saved one.
        let message_stores = func
            .blocks
            .iter()
            .flat_map(|block| block.insts.iter())
            .filter(|(_, inst)| {
                matches!(
                    inst,
                    Inst::StaticStore {
                        owner: StaticOwner::Own,
                        offset: G_EXCEPTION_MESSAGE_OFFSET,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(message_stores, 3, "both throw paths set the message and the rethrow restores it");
    }

    /// A `stackalloc` SIZE IS FOLDED FROM AN EXPRESSION, not just read off a literal.
    ///
    /// A constant element count times its element size can use a fixed frame cell.
    #[test]
    fn a_stackalloc_size_folds_through_a_constant_expression() {
        let folded = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4, Operand::Int32(5)),
                Instruction::new(Opcode::LdcI4, Operand::Int32(4)),
                Instruction::simple(Opcode::Mul),
                Instruction::simple(Opcode::Localloc),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&folded, &NoCalls, &[], &[], Returns::FromBody, Narrowing::default())
            .expect("a stackalloc whose size is a constant EXPRESSION lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        let cell = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(result, inst)| match inst {
                Inst::InitStruct => func.value_types.get(result.index()).copied(),
                _ => None,
            })
            .expect("the stackalloc block is a zeroed cell");
        assert_eq!(
            cell,
            MirType::ValueType {
                handle: lamella_ir::TypeHandle(0),
                size: 27,
                refs: lamella_ir::RefWords::NONE,
                align: 4,
            },
            "the cell has 20 bytes plus room to align its base"
        );

        let runtime = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::LdcI4, Operand::Int32(4)),
                Instruction::simple(Opcode::Mul),
                Instruction::simple(Opcode::Localloc),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &runtime, &NoCalls, &[MirType::I32], &[], Returns::FromBody, Narrowing::default(),
        ).unwrap();
        assert!(func.uses_local_memory());

        let divided = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4, Operand::Int32(20)),
                Instruction::new(Opcode::LdcI4, Operand::Int32(4)),
                Instruction::simple(Opcode::Div),
                Instruction::simple(Opcode::Localloc),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &divided, &NoCalls, &[], &[], Returns::FromBody, Narrowing::default(),
        ).unwrap();
        assert!(func.uses_local_memory());
    }

    /// A rectangular array's `Address` PSEUDO-METHOD yields the element's address.
    ///
    /// A multidimensional array type declares four pseudo-methods -- `.ctor`, `Get`, `Set` and
    /// `Address` -- and the fourth is not optional surface: `fixed (int* p = m)` over a
    /// rectangular array pins it and points at element `[0, ..]` THROUGH `Address`, because the
    /// 1-D `ldelema` cannot express a rank-N index. Without it a `fixed` statement over `int[,]`
    /// does not build at all.
    ///
    /// The address is bounds-checked like the load and store beside it -- on every backend it is the
    /// same element-address computation, kept as a value rather than read through.
    #[test]
    fn a_rectangular_array_address_pseudo_method_yields_the_element_address() {
        struct A2D;
        impl CallResolver for A2D {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn array_2d_op(&self, _: &Operand) -> Option<Array2DOp> {
                Some(Array2DOp::Address { element_size: 4 })
            }
        }
        let body = MethodBodyImage {
            max_stack: 3,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdcI40),
                Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token::new(0x0A, 1))),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &A2D, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default())
            .expect("int[,]::Address lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        let addr = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(result, inst)| match inst {
                Inst::Array2DElemAddr { element_size, .. } => Some((*result, *element_size)),
                _ => None,
            })
            .expect("an Array2DElemAddr is emitted");
        assert_eq!(addr.1, 4);
        assert_eq!(
            func.value_types[addr.0.index()],
            MirType::ManagedPtr,
            "the result is a managed pointer, which is what `fixed` pins"
        );
        assert!(
            !func
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::Array2DLoad { .. })),
            "the element is addressed, never read"
        );
    }

    /// `ldsflda` ADDRESSES A STATIC FIELD RATHER THAN READING IT, and the address is the FIELD's.
    ///
    /// It is not a convenience over `ldsfld`. An instance method on a value type receives a managed
    /// pointer, so calling one on a static struct field -- `double.MaxValue.CompareTo(x)`, which csc
    /// spells `ldsflda; ldarg; call` -- has no other spelling. Loading the value and addressing a
    /// TEMPORARY would hand the callee a copy: indistinguishable for a reader, and silently wrong for
    /// anything that writes through it.
    ///
    /// The opcode had no lowering at all, so three corpus programs refused with
    /// `Unsupported(Ldsflda)` on every backend at once.
    #[test]
    fn ldsflda_addresses_the_static_field_and_runs_its_type_initializer() {
        struct AStaticAt12;
        impl CallResolver for AStaticAt12 {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn static_field_offset(&self, _: &Operand) -> Option<(lamella_ir::StaticOwner, u32)> {
                Some((lamella_ir::StaticOwner::Own, 12))
            }
        }
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Ldsflda, Operand::Token(lamella_token::Token::new(0x04, 1))),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &AStaticAt12, &[], &[], Returns::FromBody, Narrowing::default())
            .expect("ldsflda lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        let addr = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(result, inst)| match inst {
                Inst::StaticAddr { owner, offset } => Some((*result, *owner, *offset)),
                _ => None,
            });
        let (result, owner, offset) = addr.expect("a StaticAddr is emitted");
        assert_eq!(owner, lamella_ir::StaticOwner::Own);
        assert_eq!(offset, 12, "the field's own offset, not a copy's");
        assert_eq!(
            func.value_types[result.index()],
            MirType::ManagedPtr,
            "an address is a managed pointer whatever the field holds"
        );
        assert!(
            !func
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::StaticLoad { .. })),
            "the field is addressed, never read"
        );
    }

    /// `sizeof` OF A PRIMITIVE ANSWERS ITS STORAGE WIDTH, WHICH ITS STACK TYPE CANNOT GIVE.
    ///
    /// A `System` primitive is a corlib TypeRef with no layout on this side of the reference list,
    /// so `value_type_cell` declines it and the opcode refused. It is reachable prose rather than a
    /// corner: `sizeof(IntPtr)` is not a compile-time constant in C# -- its value is the target's --
    /// so a program asking the pointer width emits the opcode and both producers leave it alone.
    ///
    /// The sub-word row is the one that matters. `Boolean`, `Byte`, `Char` and `Int16` all have
    /// stack type `i32`, so an answer derived from the stack type is 4 for every one of them, and
    /// `sizeof(byte)` would silently be four times too large.
    #[test]
    fn sizeof_of_a_primitive_is_its_storage_width_not_its_stack_width() {
        struct Primitives;
        impl CallResolver for Primitives {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn primitive_sizeof(&self, op: &Operand) -> Option<u32> {
                match op {
                    Operand::Token(t) if (t.0 & 0x00FF_FFFF) == 1 => Some(1),
                    Operand::Token(t) if (t.0 & 0x00FF_FFFF) == 2 => Some(4),
                    _ => None,
                }
            }
        }
        let sized = |row: u32| {
            let body = MethodBodyImage {
                max_stack: 1,
                init_locals: false,
                local_var_sig: None,
                code: vec![
                    Instruction::new(
                        Opcode::Sizeof,
                        Operand::Token(lamella_token::Token::new(0x01, row)),
                    ),
                    Instruction::simple(Opcode::Ret),
                ]
                .into_boxed_slice(),
                handlers: Vec::new().into_boxed_slice(),
            };
            let (func, _) = lower_method_typed(&body, &Primitives, &[], &[], Returns::FromBody, Narrowing::default())
                .expect("`sizeof` of a primitive lowers");
            assert!(lamella_ir::verify(&func).is_ok());
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .find_map(|(_, i)| match i {
                    Inst::ConstInt { value, .. } => Some(*value),
                    _ => None,
                })
                .expect("a constant is pushed")
        };
        assert_eq!(sized(1), 1, "`sizeof(byte)` is 1, not its i32 stack width");
        assert_eq!(sized(2), 4, "`sizeof(IntPtr)` is the target's pointer width");

        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(
                    Opcode::Sizeof,
                    Operand::Token(lamella_token::Token::new(0x01, 9)),
                ),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        assert!(
            matches!(
                lower_method_typed(&body, &Primitives, &[], &[], Returns::FromBody, Narrowing::default()),
                Err(CilError::Unsupported(Opcode::Sizeof))
            ),
            "an unsizeable operand refuses rather than guessing a width"
        );
    }

    /// A SECOND DEFERRED ADDRESS DOES NOT CLOBBER THE FIRST -- TWO ARE LIVE AT ONCE, AND ORDER MATTERS.
    ///
    /// `ldloca`/`ldarga` record the addressed slot instead of pushing it, and the record was a single
    /// slot. CIL puts an address on the evaluation stack like any other value, so two can be live
    /// together, and a user-defined operator is the ordinary shape rather than a corner:
    /// `Vec operator +(Vec a, Vec b) { Vec r; r.X = a.X + b.X; ... }` compiles to
    /// `ldloca r; ldarga a; ldfld X; ldarga b; ldfld X; add; stfld X`. The destination address is
    /// recorded FIRST and read LAST, across two `ldarga`/`ldfld` pairs that each record one of their
    /// own -- so the `stfld` looked for a base that the first `ldarga` had overwritten.
    ///
    /// The older record is materialized at the DEPTH it was recorded, not pushed on top: it belongs
    /// beneath the sum, and pushing it would swap the operands.
    #[test]
    fn an_older_deferred_address_survives_a_second_one() {
        struct OneIntField;
        impl CallResolver for OneIntField {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn field_offset(&self, _: &Operand) -> Option<u32> {
                Some(0)
            }
            fn field_type(&self, _: &Operand) -> Option<MirType> {
                Some(MirType::I32)
            }
        }
        let struct_ty = MirType::ValueType {
            handle: lamella_ir::TypeHandle(1),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let field = || Operand::Token(lamella_token::Token::new(0x04, 1));
        let body = MethodBodyImage {
            max_stack: 3,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Ldloca, Operand::Variable(0)),
                Instruction::new(Opcode::Ldarga, Operand::Variable(0)),
                Instruction::new(Opcode::Ldfld, field()),
                Instruction::new(Opcode::Ldarga, Operand::Variable(1)),
                Instruction::new(Opcode::Ldfld, field()),
                Instruction::simple(Opcode::Add),
                Instruction::new(Opcode::Stfld, field()),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) =
            lower_method_typed(&body, &OneIntField, &[struct_ty, struct_ty], &[struct_ty], Returns::FromBody, Narrowing::default())
                .expect("two live deferred addresses lower");
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .filter(|(_, i)| matches!(i, Inst::FieldAddr { .. }))
                .count(),
            1,
            "only the clobbered record materializes"
        );
        let addr = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(result, inst)| matches!(inst, Inst::FieldAddr { .. }).then_some(*result))
            .expect("a FieldAddr is emitted");
        assert!(
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::FieldStore { base, .. } if *base == addr)),
            "the store goes through the materialized address, not through the summed value"
        );
    }

    /// A DEFERRED ADDRESS THAT ESCAPES INTO A POINTER LOCAL IS MATERIALIZED -- `S* p = &s;`.
    ///
    /// `stloc` is not a consumer of the record and takes one operand, so with nothing stacked above
    /// the record it reads exactly the position the record occupies. That is the general test: an
    /// instruction reaches the record when it takes more operands than the values stacked above it.
    #[test]
    fn a_deferred_address_stored_into_a_pointer_local_is_materialized() {
        struct NoFields;
        impl CallResolver for NoFields {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
        }
        let struct_ty = MirType::ValueType {
            handle: lamella_ir::TypeHandle(1),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Ldloca, Operand::Variable(0)),
                Instruction::new(Opcode::Stloc, Operand::Variable(1)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoFields, &[struct_ty, MirType::NativeInt], &[], Returns::FromBody, Narrowing::default())
            .expect("an address stored into a pointer local lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::FieldAddr { .. })),
            "the escaping address is materialized rather than dropped"
        );
    }

    /// THE CONTROL FOR THE TWO ABOVE: an intervening PUSH does NOT end the deferral.
    ///
    /// `ldloca s; ldc.i4 99; stfld X` is the ordinary `s.X = 99`. The constant is stacked ABOVE the
    /// record, so `stfld` -- which takes the value from the stack and the base from the record --
    /// never reads the record's position. Materializing here would form an address for a field store
    /// that does not need one, and that over-generalization was measured and rejected before the
    /// pop-count test replaced it.
    #[test]
    fn an_intervening_push_does_not_end_the_deferral() {
        struct OneIntField;
        impl CallResolver for OneIntField {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn field_offset(&self, _: &Operand) -> Option<u32> {
                Some(0)
            }
            fn field_type(&self, _: &Operand) -> Option<MirType> {
                Some(MirType::I32)
            }
        }
        let struct_ty = MirType::ValueType {
            handle: lamella_ir::TypeHandle(1),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Ldloca, Operand::Variable(0)),
                Instruction::new(Opcode::LdcI4, Operand::Int32(99)),
                Instruction::new(
                    Opcode::Stfld,
                    Operand::Token(lamella_token::Token::new(0x04, 1)),
                ),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &OneIntField, &[struct_ty], &[], Returns::FromBody, Narrowing::default())
            .expect("a field store through a deferred address lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            !func
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::FieldAddr { .. })),
            "the field store reads the record directly, with no address formed"
        );
    }

    /// A DEFERRED ADDRESS IS MATERIALIZED FOR AN OPCODE THAT IS NOT ONE OF ITS CONSUMERS.
    ///
    /// `ldloca`/`ldarga` record the addressed slot instead of pushing it and `ldflda` accumulates a
    /// field offset onto that record, so `ldarga s; ldflda f; ldfld g` reaches the field with no
    /// address materialized. Every consumer of the record has to know about it -- and an opcode that
    /// does not saw an EMPTY STACK.
    ///
    /// `s.f += 10` is that opcode: csc compiles it to `ldarga s; ldflda f; dup; ldind.i4; ldc.i4 10;
    /// add; stind.i4`, and the `dup` has to duplicate a real address. A CALL had already been given
    /// its own case for this; the rule is enumerated in ONE place now so `dup` is not the second of
    /// three.
    #[test]
    fn a_deferred_field_address_is_materialized_for_a_dup() {
        struct OneIntField;
        impl CallResolver for OneIntField {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn field_offset(&self, _: &Operand) -> Option<u32> {
                Some(0)
            }
            fn field_type(&self, _: &Operand) -> Option<MirType> {
                Some(MirType::I32)
            }
        }
        let body = MethodBodyImage {
            max_stack: 3,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdargaS, Operand::Variable(0)),
                Instruction::new(Opcode::Ldflda, Operand::Token(lamella_token::Token::new(0x04, 1))),
                Instruction::simple(Opcode::Dup),
                Instruction::simple(Opcode::LdindI4),
                Instruction::new(Opcode::LdcI4, Operand::Int32(10)),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::StindI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &OneIntField, &[PAIR], &[], Returns::FromBody, Narrowing::default())
            .expect("a compound assignment through a deferred field address lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<&Inst> = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .map(|(_, i)| i)
            .collect();
        assert!(
            insts.iter().any(|i| matches!(i, Inst::FieldAddr { .. })),
            "the deferred address is materialized"
        );
        assert!(
            insts.iter().any(|i| matches!(i, Inst::Load { .. })),
            "the duplicated address is read through"
        );
        assert!(
            insts.iter().any(|i| matches!(i, Inst::Store { .. })),
            "and written back through the duplicate"
        );
    }

    /// THE CONTROL: the deferral still happens where a consumer DOES follow, so the assertion above
    /// is about the missing case and not about the mechanism having been removed. `ldarga; ldflda;
    /// ldfld` reaches the nested field with no address materialized at all.
    #[test]
    fn a_deferred_field_address_is_still_deferred_for_its_own_consumers() {
        struct OneIntField;
        impl CallResolver for OneIntField {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn field_offset(&self, _: &Operand) -> Option<u32> {
                Some(4)
            }
            fn field_type(&self, _: &Operand) -> Option<MirType> {
                Some(MirType::I32)
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdargaS, Operand::Variable(0)),
                Instruction::new(Opcode::Ldflda, Operand::Token(lamella_token::Token::new(0x04, 1))),
                Instruction::new(Opcode::Ldfld, Operand::Token(lamella_token::Token::new(0x04, 2))),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &OneIntField, &[PAIR], &[], Returns::FromBody, Narrowing::default())
            .expect("the deferred chain lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            !func
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::FieldAddr { .. })),
            "a consumer that reads the record needs no materialized address -- the offsets fold \
             into one FieldLoad"
        );
    }

    /// A CHECKED ADD/SUB ON 64-BIT OPERANDS IS CHECKED AT 64 BITS. The overflow test is the sign-bit
    /// identity over the operation's own arithmetic -- the sum or difference, and two xors and an and
    /// over it -- and every one of those values is as wide as the operands.
    ///
    /// They were typed `I32` unconditionally, which made a 64-bit `add.ovf`/`sub.ovf` carry a 32-bit
    /// overflow SEQUENCE: ill-formed MIR that every backend's verifier refuses, and -- on any path
    /// that did not verify -- a 32-bit sign test on a 64-bit result, which is a wrong answer rather
    /// than a refusal. `checked(-long.MinValue)` is the smallest program that reaches it, and csc
    /// lowers that negation to exactly this `sub.ovf`.
    #[test]
    fn a_64_bit_checked_add_or_sub_is_checked_at_64_bit_width() {
        for op in [Opcode::AddOvf, Opcode::SubOvf, Opcode::AddOvfUn, Opcode::SubOvfUn] {
            let func = lower_two_arg(binary_body(op), MirType::I64)
                .unwrap_or_else(|e| panic!("{op:?} on i64 operands lowers: {e:?}"));
            assert!(
                lamella_ir::verify(&func).is_ok(),
                "{op:?} on i64 operands must produce well-formed MIR"
            );
            for block in &func.blocks {
                for (result, inst) in &block.insts {
                    if let Inst::Binary { lhs, .. } = inst {
                        if func.value_types[lhs.index()] == MirType::I64 {
                            assert_eq!(
                                func.value_types[result.index()],
                                MirType::I64,
                                "{op:?}: a Binary over i64 operands must yield i64"
                            );
                        }
                    }
                }
            }
        }
        let narrow = lower_two_arg(binary_body(Opcode::AddOvf), MirType::I32)
            .expect("add.ovf on i32 operands lowers");
        assert!(lamella_ir::verify(&narrow).is_ok());
        assert!(
            narrow
                .value_types
                .iter()
                .all(|t| *t != MirType::I64),
            "a 32-bit checked add introduces no 64-bit value"
        );
    }

    #[test]
    fn checked_multiply_tests_overflow_at_the_operand_width() {
        for op in [Opcode::MulOvf, Opcode::MulOvfUn] {
            for ty in [MirType::I32, MirType::I64] {
                let func = lower_two_arg(binary_body(op), ty).unwrap();
                assert_eq!(lamella_ir::verify(&func), Ok(()));
                assert_multiply_is_entered_only_through_its_check(&func);
            }
        }
    }

    /// One conversion of the method's only argument, lowered with every exception tagged -- the shape
    /// the conversion tests below read.
    fn lower_one_conversion(op: Opcode, source: MirType) -> lamella_ir::Function {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(op),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &TagsEveryException, &[source], &[], Returns::FromBody, Narrowing::default())
            .unwrap_or_else(|e| panic!("{op:?} from {source:?} lowers: {e:?}"));
        assert!(lamella_ir::verify(&func).is_ok(), "{op:?} from {source:?} verifies");
        func
    }

    /// An unsigned 32-bit target from a float takes the unsigned 32-bit conversion, which saturates at
    /// both ends of uint's range. The signed one stops at int's maximum, so `(uint)3000000000.0`
    /// answered 2147483647; through an `int64` the value wrapped, so `(uint)-1.0` answered 4294967295
    /// rather than 0. A signed target keeps the signed conversion, which is the control.
    #[test]
    fn an_unsigned_int_from_a_float_takes_the_unsigned_32_bit_conversion() {
        let kinds = |op: Opcode, source: MirType| -> Vec<ConvKind> {
            lower_one_conversion(op, source)
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .filter_map(|(_, i)| match i {
                    Inst::Convert { kind, .. } => Some(*kind),
                    _ => None,
                })
                .collect()
        };
        for (op, source, route) in [
            (Opcode::ConvU4, MirType::F64, ConvKind::Float64ToUInt),
            (Opcode::ConvU4, MirType::F32, ConvKind::Float32ToUInt),
            (Opcode::ConvOvfU4, MirType::F64, ConvKind::Float64ToUInt),
            (Opcode::ConvOvfU4, MirType::F32, ConvKind::Float32ToUInt),
        ] {
            assert_eq!(kinds(op, source), [route], "{op:?} from {source:?}");
        }
        assert_eq!(
            kinds(Opcode::ConvI4, MirType::F64),
            [ConvKind::Float64ToInt],
            "a signed target keeps the 32-bit routine"
        );
    }

    /// A native integer has 32 bits on these targets, so one from a float is what `conv.i4` and `conv.u4` make of it: truncated
    /// toward zero (ECMA-335 6th ed III.3.27, conv.<to type>), and at the end of the range where it does not fit, as .NET does.
    /// Its type is a native integer's, which is what a later merge of two paths reads.
    #[test]
    fn a_native_integer_is_converted_as_the_32_bit_one_is() {
        let converted = |op: Opcode, source: MirType| -> Vec<ConvKind> {
            let func = lower_one_conversion(op, source);
            let returned = func.blocks.iter().find_map(|block| match block.terminator {
                Some(Terminator::Return(Some(value))) => func.value_type(value),
                _ => None,
            });
            assert_eq!(returned, Some(MirType::NativeInt), "{op:?} from {source:?}");
            let insts = func.blocks.iter().flat_map(|block| &block.insts);
            insts
                .filter_map(|(_, inst)| match inst {
                    Inst::Convert { kind, .. } if *kind != ConvKind::ToNativeInt => Some(*kind),
                    _ => None,
                })
                .collect()
        };
        for (native, word) in [
            (Opcode::ConvI, Opcode::ConvI4),
            (Opcode::ConvU, Opcode::ConvU4),
            (Opcode::ConvOvfI, Opcode::ConvOvfI4),
            (Opcode::ConvOvfU, Opcode::ConvOvfU4),
        ] {
            for source in [MirType::F32, MirType::F64] {
                let of_the_word: Vec<ConvKind> = lower_one_conversion(word, source)
                    .blocks
                    .iter()
                    .flat_map(|block| &block.insts)
                    .filter_map(|(_, inst)| match inst {
                        Inst::Convert { kind, .. } => Some(*kind),
                        _ => None,
                    })
                    .collect();
                assert_eq!(converted(native, source), of_the_word, "{native:?} from {source:?}");
            }
        }
        for op in [Opcode::ConvOvfI, Opcode::ConvOvfU, Opcode::ConvOvfIUn, Opcode::ConvOvfUUn] {
            for source in [MirType::I32, MirType::I64, MirType::NativeInt] {
                converted(op, source);
            }
        }
        for (native, word) in [
            (Opcode::ConvOvfI, Opcode::ConvOvfI4),
            (Opcode::ConvOvfU, Opcode::ConvOvfU4),
            (Opcode::ConvOvfIUn, Opcode::ConvOvfI4Un),
            (Opcode::ConvOvfUUn, Opcode::ConvOvfU4Un),
        ] {
            assert_eq!(super::control_flow::checked_range(native), super::control_flow::checked_range(word), "{native:?}");
        }
    }

    /// A CHECKED CONVERSION FROM A FLOAT TRUNCATES BEFORE IT TESTS THE RANGE (ECMA-335 III.3.19), so its
    /// bounds are the integers just OUTSIDE the target's range, excluded: `checked((int)2147483647.5)` is
    /// 2147483647 on .NET. Where that integer is not exactly representable in the source float, the
    /// spacing there is wider than 1 and the range's own end is included instead -- which is how a `long`
    /// from a `double` becomes `-2^63 <= value < 2^63`, and how an `int` from a `float` builds at all.
    #[test]
    fn a_checked_conversion_from_a_float_truncates_before_it_tests_the_range() {
        let f32_bits = |x: f32| i64::from(x.to_bits());
        let f64_bits = |x: f64| x.to_bits() as i64;
        let two_63 = 9_223_372_036_854_775_808.0_f64;
        let cases = [
            (
                Opcode::ConvOvfI4,
                MirType::F64,
                (CmpOp::SignedGt, f64_bits(-2_147_483_649.0)),
                (CmpOp::SignedLt, f64_bits(2_147_483_648.0)),
            ),
            (
                Opcode::ConvOvfI4,
                MirType::F32,
                (CmpOp::SignedGe, f32_bits(-2_147_483_648.0)),
                (CmpOp::SignedLt, f32_bits(2_147_483_648.0)),
            ),
            (
                Opcode::ConvOvfU4,
                MirType::F32,
                (CmpOp::SignedGt, f32_bits(-1.0)),
                (CmpOp::SignedLt, f32_bits(4_294_967_296.0)),
            ),
            (
                Opcode::ConvOvfI8,
                MirType::F64,
                (CmpOp::SignedGe, f64_bits(-two_63)),
                (CmpOp::SignedLt, f64_bits(two_63)),
            ),
            (
                Opcode::ConvOvfU8,
                MirType::F64,
                (CmpOp::SignedGt, f64_bits(-1.0)),
                (CmpOp::SignedLt, f64_bits(2.0 * two_63)),
            ),
        ];
        for (op, source, lower, upper) in cases {
            let func = lower_one_conversion(op, source);
            let insts: Vec<&Inst> = func.blocks.iter().flat_map(|b| &b.insts).map(|(_, i)| i).collect();
            for (side, (compare, bits)) in [("lower", lower), ("upper", upper)] {
                assert!(
                    insts
                        .iter()
                        .any(|i| matches!(i, Inst::ConstInt { ty, value } if *ty == source && *value == bits)),
                    "{op:?} from {source:?}: the {side} bound's bits"
                );
                assert!(
                    insts
                        .iter()
                        .any(|i| matches!(i, Inst::Compare { op: found, .. } if *found == compare)),
                    "{op:?} from {source:?}: the {side} bound's {compare:?}"
                );
            }
        }
    }

    /// NO INTEGER BOUND IS LAID AT A WIDTH THAT CANNOT HOLD IT. The integer arm lays each bound as a
    /// constant at the SOURCE's width, so a bound beyond the source's range would not be a check but a
    /// different number: `conv.ovf.i8`'s `i64::MIN` as an `int32` constant is 0, and every negative `int`
    /// would raise. A bound the source cannot reach is skipped instead.
    #[test]
    fn a_checked_conversion_lays_no_bound_its_source_width_cannot_hold() {
        for (op, source) in [
            (Opcode::ConvOvfI8, MirType::I32),
            (Opcode::ConvOvfI8, MirType::I64),
            (Opcode::ConvOvfU8, MirType::I32),
            (Opcode::ConvOvfI4, MirType::I32),
            (Opcode::ConvOvfU4, MirType::I32),
        ] {
            let func = lower_one_conversion(op, source);
            for (_, inst) in func.blocks.iter().flat_map(|b| &b.insts) {
                if let Inst::ConstInt { ty: MirType::I32, value } = inst {
                    assert!(
                        (i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(value),
                        "{op:?} from {source:?} lays {value} as an int32"
                    );
                }
            }
        }
    }

    /// A CHECKED CONVERSION FROM A FLOAT ASKS THE NEGATION OF AN IN-RANGE TEST, WHICH IS WHAT MAKES
    /// NaN OVERFLOW. The out-of-range form asks `value < lo OR value > hi`, and for NaN both are
    /// false under the ordered comparisons a float lowers to -- so that form reports "in range" and
    /// lets the conversion proceed, where ECMA-335 III.3.19 requires OverflowException.
    ///
    /// Two things carry it: the trap leader's operand is typed at the SOURCE type, so an `F64` flows
    /// into an `F64` parameter; and each bound is laid as the IEEE BITS of a float, which is what a
    /// float compare reads.
    #[test]
    fn a_checked_conversion_from_a_float_overflows_on_nan() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::ConvOvfI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &TagsEveryException, &[MirType::F64], &[], Returns::FromBody, Narrowing::default())
            .expect("a checked narrowing from a double lowers");
        assert!(
            lamella_ir::verify(&func).is_ok(),
            "the trap leader's operand must be typed F64, not I32"
        );
        let insts: Vec<&Inst> = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .map(|(_, i)| i)
            .collect();
        for bound in [f64::from(i32::MIN) - 1.0, f64::from(i32::MAX) + 1.0] {
            assert!(
                insts.iter().any(|i| matches!(
                    i,
                    Inst::ConstInt { ty: MirType::F64, value } if *value == bound.to_bits() as i64
                )),
                "the {bound} bound is laid as the IEEE bits of a double"
            );
        }
        assert!(
            insts
                .iter()
                .any(|i| matches!(i, Inst::Compare { op: CmpOp::SignedGt, .. })),
            "the lower bound is an exclusive ordered compare"
        );
        assert!(
            insts
                .iter()
                .any(|i| matches!(i, Inst::Compare { op: CmpOp::SignedLt, .. })),
            "the upper bound is an exclusive ordered compare"
        );
        assert!(
            !insts
                .iter()
                .any(|i| matches!(i, Inst::Binary { op: BinOp::Or, .. })),
            "and NOT the out-of-range form, whose OR answers FALSE for NaN in both directions"
        );
        let (int_func, _) = lower_method_typed(&body, &TagsEveryException, &[MirType::I64], &[], Returns::FromBody, Narrowing::default())
            .expect("a checked narrowing from a long lowers");
        assert!(lamella_ir::verify(&int_func).is_ok());
        assert!(
            int_func
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|(_, i)| matches!(i, Inst::Binary { op: BinOp::Or, .. })),
            "a long source is still checked with the out-of-range form"
        );
    }

    /// POINTER ARITHMETIC KEEPS ITS `native int` STACK TYPE. ECMA-335 III.1.5: `native int + int32`
    /// is a `native int`. The operation itself still runs on reinterpreted i32 words -- a `Binary`'s
    /// result must match its operands -- so the type is restored after it by the same no-op word
    /// retype that took it away, leaving the bits alone.
    ///
    /// The stack type is what a later MERGE reads, and that is where losing it showed:
    /// `fixed (char* p = s)` branches on the pinned reference and the two arms meet at one block
    /// parameter -- one carrying the `conv.i` result (`NativeInt`), the other this sum. Typed `I32`,
    /// the two disagreed and the whole method was ill-formed.
    #[test]
    fn pointer_arithmetic_keeps_the_native_int_stack_type() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::ConvI),
                Instruction::new(Opcode::LdcI4, Operand::Int32(4)),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) =
            lower_method_typed(&body, &TagsEveryException, &[MirType::ObjectRef], &[], Returns::FromBody, Narrowing::default())
                .expect("pointer arithmetic lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        let returned = match func.blocks.last().and_then(|b| b.terminator.as_ref()) {
            Some(Terminator::Return(Some(v))) => *v,
            other => panic!("expected a returned value, got {other:?}"),
        };
        assert_eq!(
            func.value_types[returned.index()],
            MirType::NativeInt,
            "native int + int32 is a native int, and the merge downstream reads that type"
        );
    }

    #[test]
    fn a_covariant_array_store_is_type_checked_against_the_runtime_element_type() {
        struct TaggedTraps;
        impl CallResolver for TaggedTraps {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn builtin_exception_tag(&self, _: &str, name: &str) -> Option<u32> {
                match name {
                    "IndexOutOfRangeException" => Some(0x0000_1111),
                    "ArrayTypeMismatchException" => Some(0x0000_2222),
                    _ => Some(0x0000_3333),
                }
            }
            fn is_catch_all_type(&self, _: &Operand) -> bool {
                true
            }
        }
        let body = MethodBodyImage {
            max_stack: 3,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::simple(Opcode::StelemRef),
                Instruction::new(Opcode::Leave, Operand::Target(7)),
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::Leave, Operand::Target(7)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 5 },
                handler_range: lamella_cil::InstructionRange { start: 5, end: 7 },
                kind: EhKind::Catch(lamella_token::Token(0x0100_0001)),
            }]
            .into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body,
            &TaggedTraps,
            &[MirType::ObjectRef, MirType::ObjectRef],
            &[],
            Returns::FromBody,
            Narrowing::default(),
        )
        .expect("a covariant store inside a try lowers");
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<&Inst> = func.blocks.iter().flat_map(|b| &b.insts).map(|(_, i)| i).collect();
        assert!(
            insts.iter().any(|i| matches!(i, Inst::CastClassScan { .. })),
            "a covariant store must walk the value's type against the array's element type"
        );
        assert!(
            insts.iter().any(
                |i| matches!(i, Inst::ConstInt { value, .. } if *value == 0x0000_2222)
            ),
            "the failing store must raise ArrayTypeMismatchException, not the bounds check's \
             IndexOutOfRangeException"
        );
        let mut prim = body.code.to_vec();
        prim[3] = Instruction::simple(Opcode::StelemI4);
        let prim_body = MethodBodyImage {
            max_stack: 3,
            init_locals: false,
            local_var_sig: None,
            code: prim.into_boxed_slice(),
            handlers: body.handlers.clone(),
        };
        let (prim_func, _) = lower_method_typed(
            &prim_body,
            &TaggedTraps,
            &[MirType::ObjectRef, MirType::I32],
            &[],
            Returns::FromBody,
            Narrowing::default(),
        )
        .expect("a primitive element store inside a try lowers");
        let prim_insts: Vec<&Inst> =
            prim_func.blocks.iter().flat_map(|b| &b.insts).map(|(_, i)| i).collect();
        assert!(
            !prim_insts.iter().any(|i| matches!(i, Inst::CastClassScan { .. })),
            "a primitive element store must not carry a covariant type check"
        );
        assert!(
            prim_insts.iter().any(
                |i| matches!(i, Inst::ConstInt { value, .. } if *value == 0x0000_1111)
            ),
            "a primitive element store still carries its bounds check"
        );
    }

    #[test]
    fn a_predecessorless_block_lowers_to_an_unreachable_trap() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::BrtrueS, Operand::Target(4)),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::Ret),
                Instruction::simple(Opcode::LdcI42),
                Instruction::simple(Opcode::Ret),
                Instruction::simple(Opcode::LdcI43),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method_typed(&body, &NoCalls, &[MirType::I32], &[], Returns::FromBody, Narrowing::default())
            .expect("a predecessorless trailing block lowers instead of UnsupportedControlFlow")
            .0;
        assert!(lamella_ir::verify(&func).is_ok());
        let trapped = func.blocks.iter().any(|blk| {
            matches!(blk.terminator, Some(Terminator::Unreachable)) && blk.insts.is_empty()
        });
        assert!(
            trapped,
            "the predecessorless block must lower to an empty Unreachable trap"
        );
    }

    /// How many blocks lowered to a bare trap: no instructions, an `Unreachable` terminator.
    fn bare_traps(func: &Function) -> usize {
        func.blocks
            .iter()
            .filter(|blk| {
                matches!(blk.terminator, Some(Terminator::Unreachable)) && blk.insts.is_empty()
            })
            .count()
    }

    #[test]
    fn dead_code_with_a_join_of_its_own_lowers_to_bare_traps() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Stloc0),
                Instruction::new(Opcode::BrS, Operand::Target(11)),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::new(Opcode::BrfalseS, Operand::Target(8)),
                Instruction::simple(Opcode::LdcI41),
                Instruction::new(Opcode::BrS, Operand::Target(9)),
                Instruction::simple(Opcode::LdcI42),
                Instruction::simple(Opcode::Or),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method_typed(
            &body,
            &NoCalls,
            &[MirType::I32, MirType::I32],
            &[MirType::I32],
            Returns::FromBody,
            Narrowing::default(),
        )
        .expect("dead code with a join of its own lowers")
        .0;
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(bare_traps(&func), 4, "exactly the dead statement lowers to bare traps");
    }

    /// A branch from a `try` body into its own `finally` handler is refused as what it is.
    ///
    /// ECMA-335 never permits a branch to enter a handler, so the handler's first block takes the
    /// method's locals from the synthesized edge an exception or a `leave` arrives by, and a plain
    /// branch passes none. The refusal names the handler kind and both counts, and says so in words.
    #[test]
    fn a_branch_into_a_finally_handler_is_refused_as_what_it_is() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::BrtrueS, Operand::Target(5)),
                Instruction::new(Opcode::LeaveS, Operand::Target(6)),
                Instruction::simple(Opcode::Endfinally),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 5 },
                handler_range: lamella_cil::InstructionRange { start: 5, end: 6 },
                kind: EhKind::Finally,
            }]
            .into_boxed_slice(),
        };
        let error = lower_method_typed(
            &body,
            &NoCalls,
            &[MirType::I32],
            &[MirType::I32],
            Returns::FromBody,
            Narrowing::default(),
        )
        .expect_err("a branch into a handler is refused");
        let CilError::UnsupportedControlFlow(ControlFlowGap::EdgeArity { target, passed, takes }) = error
        else {
            panic!("expected the edge-arity refusal, got {error:?}");
        };
        assert_eq!(target, EdgeTarget::FinallyHandler, "the edge enters a finally handler");
        assert_eq!(passed, 0, "a branch passes no locals");
        assert!(takes >= 1, "the handler's first block takes the method's locals, got {takes}");
        let message = alloc::format!("{error}");
        for words in ["`finally` handler", "passing 0 values", "ECMA-335"] {
            assert!(message.contains(words), "the refusal says {words:?}: {message}");
        }
        assert!(!message.contains("BackEdgeNotHeader"), "{message}");
        assert_eq!(
            alloc::format!(
                "{}",
                ControlFlowGap::EdgeArity { target: EdgeTarget::Block, passed: 1, takes: 3 }
            ),
            "an edge passes 1 value to a block that takes 3"
        );
    }

    #[test]
    fn dead_code_falling_into_a_catch_handler_lowers_to_bare_traps() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Throw),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::new(Opcode::BrfalseS, Operand::Target(8)),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Nop),
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::Leave, Operand::Target(11)),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 2, end: 9 },
                handler_range: lamella_cil::InstructionRange { start: 9, end: 11 },
                kind: EhKind::Catch(lamella_token::Token(0x0100_0001)),
            }]
            .into_boxed_slice(),
        };
        let func = lower_method_typed(
            &body,
            &CatchAllWithMessage::<false>,
            &[MirType::ObjectRef, MirType::I32],
            &[MirType::I32],
            Returns::FromBody,
            Narrowing::default(),
        )
        .expect("dead code falling into a catch handler lowers")
        .0;
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(bare_traps(&func), 3, "exactly the dead statement lowers to bare traps");
    }

    #[test]
    fn a_dead_ret_after_a_constant_true_guard_returns_a_placeholder() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI41),
                Instruction::new(Opcode::BrfalseS, Operand::Target(4)),
                Instruction::simple(Opcode::LdcI45),
                Instruction::simple(Opcode::Ret),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[], &[], Returns::FromBody, Narrowing::default()).unwrap();
        assert_eq!(func.ret, Some(MirType::I32));
        assert!(
            func.blocks
                .iter()
                .all(|b| !matches!(&b.terminator, Some(Terminator::Return(None)))),
            "the dead `ret` must carry a placeholder value, not `Return(None)`"
        );
        assert!(lamella_ir::verify(&func).is_ok());
    }

    /// A resolver whose every `call` is a real managed call to function 0, and whose every catch
    /// clause is a catch-all -- the two facts the post-call exception check turns on.
    struct CatchAllCalls;

    impl CallResolver for CatchAllCalls {
        fn resolve(&self, operand: &Operand) -> Option<CallInfo> {
            let callee = match operand {
                Operand::Token(token) => token.0 & 0x00FF_FFFF,
                _ => 0,
            };
            Some(CallInfo {
                args: 0,
                has_result: false,
                result_type: None,
                has_this: false,
                target: CallTarget::Internal(callee),
            })
        }
        fn is_catch_all_type(&self, _operand: &Operand) -> bool {
            true
        }
    }

    /// `call ; ldc 4242 ; stloc.0 ; leave` inside a try, with a catch handler: the try body's CIL
    /// laid out so a marker instruction sits BETWEEN the call and the leave.
    fn call_then_marker_in_a_catch_try(handler: EhKind) -> MethodBodyImage {
        MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0001))),
                Instruction::new(Opcode::LdcI4, Operand::Int32(4242)),
                Instruction::new(Opcode::Stloc, Operand::Variable(0)),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                Instruction::new(Opcode::Ldloc, Operand::Variable(0)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 4 },
                handler_range: lamella_cil::InstructionRange { start: 4, end: 6 },
                kind: handler,
            }]
            .into_boxed_slice(),
        }
    }

    /// The block holding `Inst::Call`, and the value its terminator branches on when it is a branch.
    fn call_block(func: &Function) -> (usize, &BasicBlock) {
        func.blocks
            .iter()
            .enumerate()
            .find(|(_, blk)| {
                blk.insts
                    .iter()
                    .any(|(_, inst)| matches!(inst, Inst::Call { .. }))
            })
            .expect("the call is lowered somewhere")
    }

    #[test]
    fn a_call_in_a_try_is_followed_by_the_in_flight_tag_check() {
        let func = lower_method_typed(
            &call_then_marker_in_a_catch_try(EhKind::Catch(lamella_token::Token(0x0100_0001))),
            &CatchAllCalls,
            &[],
            &[MirType::I32],
            Returns::FromBody,
            Narrowing::default(),
        )
        .expect("a call inside a try lowers")
        .0;
        assert!(lamella_ir::verify(&func).is_ok());

        let (_, block) = call_block(&func);
        let cond = match &block.terminator {
            Some(Terminator::Branch { cond, .. }) => *cond,
            other => panic!("the call's block must end in the tag check, got {other:?}"),
        };
        assert!(
            block.insts.iter().any(|(id, inst)| *id == cond
                && matches!(
                    inst,
                    Inst::StaticLoad {
                        owner: StaticOwner::Own,
                        offset: G_EXCEPTION_TAG_OFFSET
                    }
                )),
            "the branch must test the in-flight tag the callee would have written"
        );
        assert!(
            !block
                .insts
                .iter()
                .any(|(_, inst)| matches!(inst, Inst::ConstInt { value: 4242, .. })),
            "the marker after the call must not stay in the call's block -- that is the defect"
        );
        assert!(
            func.blocks.iter().any(|blk| blk
                .insts
                .iter()
                .any(|(_, inst)| matches!(inst, Inst::ConstInt { value: 4242, .. }))),
            "the marker still runs when no exception is in flight"
        );
    }

    #[test]
    fn a_call_in_a_finally_protected_try_routes_to_the_finally() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0001))),
                Instruction::new(Opcode::LdcI4, Operand::Int32(4242)),
                Instruction::new(Opcode::Stloc, Operand::Variable(0)),
                Instruction::new(Opcode::Leave, Operand::Target(5)),
                Instruction::simple(Opcode::Endfinally),
                Instruction::new(Opcode::Ldloc, Operand::Variable(0)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 4 },
                handler_range: lamella_cil::InstructionRange { start: 4, end: 5 },
                kind: EhKind::Finally,
            }]
            .into_boxed_slice(),
        };
        let func = lower_method_typed(&body, &CatchAllCalls, &[], &[MirType::I32], Returns::FromBody, Narrowing::default())
            .expect("a call inside a try/finally lowers")
            .0;
        assert!(lamella_ir::verify(&func).is_ok());

        let (_, block) = call_block(&func);
        let taken = match &block.terminator {
            Some(Terminator::Branch { if_true, .. }) => if_true.0 as usize,
            other => panic!("the call's block must end in the tag check, got {other:?}"),
        };
        let onward = match &func.blocks[taken].terminator {
            Some(Terminator::Jump { target, args }) => {
                assert_eq!(args.len(), 1, "the finally handler takes one parameter per local");
                target.0 as usize
            }
            other => panic!("the landing must jump to the finally, got {other:?}"),
        };
        assert_eq!(
            func.blocks[onward].params.len(),
            1,
            "the finally handler's entry takes the locals as parameters"
        );
    }

    #[test]
    fn a_finally_handler_with_internal_control_flow_lowers() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Leave, Operand::Target(5)),
                Instruction::new(Opcode::LdcI4, Operand::Int32(0)),
                Instruction::new(Opcode::Brfalse, Operand::Target(4)),
                Instruction::simple(Opcode::Nop),
                Instruction::simple(Opcode::Endfinally),
                Instruction::new(Opcode::LdcI4, Operand::Int32(42)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 1 },
                handler_range: lamella_cil::InstructionRange { start: 1, end: 5 },
                kind: EhKind::Finally,
            }]
            .into_boxed_slice(),
        };
        let func = lower_method_typed(&body, &NoCalls, &[], &[], Returns::FromBody, Narrowing::default())
            .expect("a finally handler with a branch in it lowers")
            .0;
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            func.blocks
                .iter()
                .any(|b| matches!(b.terminator, Some(Terminator::Branch { .. }))),
            "the endfinally epilogue branches on the in-flight tag"
        );
    }

    #[test]
    fn a_call_a_leave_already_covers_is_not_checked_twice() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0001))),
                Instruction::new(Opcode::Leave, Operand::Target(3)),
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::LdcI4, Operand::Int32(42)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                handler_range: lamella_cil::InstructionRange { start: 2, end: 3 },
                kind: EhKind::Catch(lamella_token::Token(0x0100_0001)),
            }]
            .into_boxed_slice(),
        };
        let func = lower_method_typed(&body, &CatchAllCalls, &[], &[MirType::I32], Returns::FromBody, Narrowing::default())
            .expect("a call immediately before a leave lowers")
            .0;
        assert!(lamella_ir::verify(&func).is_ok());

        let (_, block) = call_block(&func);
        assert!(
            matches!(block.terminator, Some(Terminator::Branch { .. })),
            "the call's block still ends in a check -- the leave's"
        );
        let cascades = func
            .blocks
            .iter()
            .flat_map(|blk| blk.insts.iter())
            .filter(|(_, inst)| {
                matches!(
                    inst,
                    Inst::StaticStore {
                        owner: StaticOwner::Own,
                        offset: G_EXCEPTION_TAG_OFFSET,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(cascades, 1, "one dispatch cascade for one question, not two");
    }

    /// `try { try { T(); } finally { A(); B(); } } catch { }` -- the geometry a C# `using` inside a
    /// `try`/`catch` compiles to, with the OUTER catch's try covering the inner finally's HANDLER.
    fn a_finally_inside_a_catch_try() -> MethodBodyImage {
        MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0001))),
                Instruction::new(Opcode::Leave, Operand::Target(7)),
                Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0002))),
                Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0003))),
                Instruction::simple(Opcode::Endfinally),
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::Leave, Operand::Target(7)),
                Instruction::new(Opcode::LdcI4, Operand::Int32(0)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![
                EhClause {
                    try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                    handler_range: lamella_cil::InstructionRange { start: 2, end: 5 },
                    kind: EhKind::Finally,
                },
                EhClause {
                    try_range: lamella_cil::InstructionRange { start: 0, end: 5 },
                    handler_range: lamella_cil::InstructionRange { start: 5, end: 7 },
                    kind: EhKind::Catch(lamella_token::Token(0x0100_0001)),
                },
            ]
            .into_boxed_slice(),
        }
    }

    /// The instruction that defines `value`, and the block it stands in.
    fn defined_in(func: &Function, value: ValueId) -> Option<(usize, &Inst)> {
        func.blocks.iter().enumerate().find_map(|(b, block)| {
            block.insts.iter().find_map(|(id, inst)| (*id == value).then_some((b, inst)))
        })
    }

    /// The one block that calls `callee`.
    fn block_calling(func: &Function, callee: u32) -> usize {
        let mut calling = func.blocks.iter().enumerate().filter(|(_, block)| {
            block.insts.iter().any(|(_, inst)| matches!(inst, Inst::Call { callee: c, .. } if *c == callee))
        });
        let (at, _) = calling.next().unwrap_or_else(|| panic!("a call to {callee} is lowered somewhere"));
        assert!(calling.next().is_none(), "one call to {callee}");
        at
    }

    /// The value a block stores in the word at `offset` of the exception model, last store first.
    fn stored_word(block: &BasicBlock, offset: u32) -> Option<ValueId> {
        block.insts.iter().rev().find_map(|(_, inst)| match inst {
            Inst::StaticStore { owner: StaticOwner::Own, offset: at, value } if *at == offset => Some(*value),
            _ => None,
        })
    }

    /// Whether `value` is read from the word at `offset` of the exception model.
    fn loads_word(func: &Function, value: ValueId, offset: u32) -> bool {
        matches!(
            defined_in(func, value),
            Some((_, Inst::StaticLoad { owner: StaticOwner::Own, offset: at })) if *at == offset
        )
    }

    /// The blocks control can reach from `from`, itself included.
    fn reached_from(func: &Function, from: usize) -> Vec<bool> {
        let mut seen = alloc::vec![false; func.blocks.len()];
        let mut work = alloc::vec![from];
        while let Some(b) = work.pop() {
            if core::mem::replace(&mut seen[b], true) {
                continue;
            }
            match &func.blocks[b].terminator {
                Some(Terminator::Jump { target, .. }) => work.push(target.0 as usize),
                Some(Terminator::Branch { if_true, if_false, .. }) => {
                    work.extend([if_true.0 as usize, if_false.0 as usize]);
                }
                _ => {}
            }
        }
        seen
    }

    /// [`CatchAllCalls`] for a class library whose exceptions carry a message.
    struct CallsWithMessages;
    impl CallResolver for CallsWithMessages {
        fn resolve(&self, operand: &Operand) -> Option<CallInfo> {
            CatchAllCalls.resolve(operand)
        }
        fn is_catch_all_type(&self, operand: &Operand) -> bool {
            CatchAllCalls.is_catch_all_type(operand)
        }
        fn exception_message_offset(&self) -> Option<u32> {
            Some(0)
        }
    }

    fn lowered(body: &MethodBodyImage, resolver: &dyn CallResolver) -> Function {
        let func = lower_method_typed(body, resolver, &[], &[], Returns::FromBody, Narrowing::default())
            .expect("the body lowers")
            .0;
        assert!(lamella_ir::verify(&func).is_ok());
        func
    }

    /// A `finally` handler that calls anything keeps the passing exception, its tag and its message, in values of its own and
    /// clears the tag first. Whatever it calls then finds no exception in flight. Each method tests that word after each call it
    /// makes, so with the tag set a callee would return at its first call, and a `catch` of its own would take the passing
    /// exception.
    #[test]
    fn a_finally_that_calls_takes_the_passing_exception_out_of_flight_first() {
        let func = lowered(&a_finally_inside_a_catch_try(), &CallsWithMessages);
        let entry = &func.blocks[block_calling(&func, 2)];
        let call = entry
            .insts
            .iter()
            .position(|(_, inst)| matches!(inst, Inst::Call { callee: 2, .. }))
            .expect("found by its callee");
        let before: Vec<&Inst> = entry.insts[..call].iter().map(|(_, inst)| inst).collect();
        let at = |wanted: &dyn Fn(&Inst) -> bool| before.iter().position(|inst| wanted(inst));
        let tag = at(&|i| matches!(i, Inst::StaticLoad { offset: G_EXCEPTION_TAG_OFFSET, .. }));
        let message = at(&|i| matches!(i, Inst::StaticLoad { offset: G_EXCEPTION_MESSAGE_OFFSET, .. }));
        let cleared = at(&|i| matches!(i, Inst::StaticStore { offset: G_EXCEPTION_TAG_OFFSET, .. }));
        assert!(tag.is_some() && message.is_some(), "both words are read before the first call: {before:?}");
        assert!(cleared > tag, "and the tag is cleared after it is read: {before:?}");
        let zero = stored_word(entry, G_EXCEPTION_TAG_OFFSET).expect("the store found above");
        assert!(matches!(defined_in(&func, zero), Some((_, Inst::ConstInt { value: 0, .. }))), "with zero");
    }

    /// The end of the handler asks what the handler was entered with, not what is in flight there: that is nothing, whether an
    /// exception passes or not. When one passes, both of its words go back in flight before the search for its handler goes on.
    #[test]
    fn the_end_of_a_finally_puts_the_passing_exception_back_in_flight() {
        let func = lowered(&a_finally_inside_a_catch_try(), &CallsWithMessages);
        let entry = block_calling(&func, 2);
        let end = match &func.blocks[block_calling(&func, 3)].terminator {
            Some(Terminator::Branch { if_false, .. }) => if_false.0 as usize,
            other => panic!("the call is followed by its test, got {other:?}"),
        };
        let (passing, back) = match &func.blocks[end].terminator {
            Some(Terminator::Branch { cond, if_true, .. }) => (*cond, if_true.0 as usize),
            other => panic!("the handler ends in a branch, got {other:?}"),
        };
        assert!(loads_word(&func, passing, G_EXCEPTION_TAG_OFFSET), "it branches on the tag");
        assert_eq!(defined_in(&func, passing).map(|(b, _)| b), Some(entry), "as the handler's entry read it");
        let back = &func.blocks[back];
        assert_eq!(stored_word(back, G_EXCEPTION_TAG_OFFSET), Some(passing), "which goes back in flight");
        let message = stored_word(back, G_EXCEPTION_MESSAGE_OFFSET).expect("and so does the message");
        let Some((saved_at, Inst::Convert { value: bits, kind: ConvKind::IntToRef })) =
            defined_in(&func, message)
        else { panic!("the saved payload must be a reference") };
        assert_eq!(saved_at, entry);
        let Some((_, Inst::Binary { op: BinOp::And, lhs: raw, rhs: mask })) = defined_in(&func, *bits)
        else { panic!("an idle tag must mask the payload") };
        assert!(loads_word(&func, *raw, G_EXCEPTION_MESSAGE_OFFSET));
        let Some((_, Inst::Binary { op: BinOp::Sub, lhs: zero, rhs: active })) = defined_in(&func, *mask)
        else { panic!("the mask must be zero or all ones") };
        assert!(matches!(defined_in(&func, *zero), Some((_, Inst::ConstInt { value: 0, .. }))));
        assert!(matches!(defined_in(&func, *active),
            Some((_, Inst::Compare { op: CmpOp::Ne, lhs, rhs })) if *lhs == passing && rhs == zero));
        assert_eq!(defined_in(&func, *raw).map(|(b, _)| b), Some(entry));
    }

    /// An exception that leaves a call in a `finally` handler abandons the rest of the handler and takes the place of the one
    /// that passed (ECMA-335 6th ed I.12.4.2.5 and III.3.35): it goes to the clauses around the handler, here a `catch`, and
    /// nothing on that way puts the old one back.
    #[test]
    fn an_exception_that_leaves_a_call_in_a_finally_takes_the_place_of_the_passing_one() {
        let func = lowered(&a_finally_inside_a_catch_try(), &CallsWithMessages);
        for callee in [2, 3] {
            let block = block_calling(&func, callee);
            let (cond, taken) = match &func.blocks[block].terminator {
                Some(Terminator::Branch { cond, if_true, .. }) => (*cond, if_true.0 as usize),
                other => panic!("call {callee} is followed by the test of the tag, got {other:?}"),
            };
            assert!(loads_word(&func, cond, G_EXCEPTION_TAG_OFFSET), "call {callee}");
            assert_eq!(defined_in(&func, cond).map(|(b, _)| b), Some(block), "read after the call, not at the handler's entry");
            let reached = reached_from(&func, taken);
            assert!(!reached[block_calling(&func, 3)] || callee == 3, "the rest of the handler does not run");
            let entry = block_calling(&func, 2);
            for (b, block) in func.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
                let stored = stored_word(block, G_EXCEPTION_TAG_OFFSET);
                let old = stored.and_then(|value| defined_in(&func, value)).is_some_and(|(at, inst)| {
                    at == entry && matches!(inst, Inst::StaticLoad { .. })
                });
                assert!(!old, "block {b} puts the passing exception back");
            }
        }
        assert_ne!(block_calling(&func, 2), block_calling(&func, 3), "the first call's test ends its block");
    }

    /// `try { T(); } finally { try { A(); } finally { B(); } C(); }`: the inner handler is entered on the normal way, with the
    /// outer handler's exception waiting in the outer handler's own values. Its end has to find that it was entered with none, and
    /// control goes on to C.
    #[test]
    fn a_finally_inside_a_finally_ends_by_what_it_was_entered_with() {
        let call = |row: u32| Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0000 | row)));
        let range = |start, end| lamella_cil::InstructionRange { start, end };
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                call(1),
                Instruction::new(Opcode::Leave, Operand::Target(8)),
                call(2),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                call(3),
                Instruction::simple(Opcode::Endfinally),
                call(4),
                Instruction::simple(Opcode::Endfinally),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![
                EhClause { try_range: range(2, 4), handler_range: range(4, 6), kind: EhKind::Finally },
                EhClause { try_range: range(0, 2), handler_range: range(2, 8), kind: EhKind::Finally },
            ]
            .into_boxed_slice(),
        };
        let func = lowered(&body, &CallsWithMessages);
        let end_of = |callee| match &func.blocks[block_calling(&func, callee)].terminator {
            Some(Terminator::Branch { if_false, .. }) => if_false.0 as usize,
            other => panic!("call {callee} is followed by its test, got {other:?}"),
        };
        let (passing, normal) = match &func.blocks[end_of(3)].terminator {
            Some(Terminator::Branch { cond, if_false, .. }) => (*cond, if_false.0 as usize),
            other => panic!("the inner handler ends in a branch, got {other:?}"),
        };
        assert_eq!(
            defined_in(&func, passing).map(|(b, _)| b),
            Some(block_calling(&func, 3)),
            "the inner handler's end reads what its own entry kept"
        );
        assert!(reached_from(&func, normal)[block_calling(&func, 4)], "and its normal way goes on to C");
    }

    /// A handler whose first instruction is the head of a loop is entered once and turned many times. Its entry is a block of
    /// its own, ahead of the loop, or the second turn would read the cleared tag as the passing exception and lose it.
    #[test]
    fn a_finally_that_begins_with_a_loop_keeps_the_passing_exception_once() {
        let call = |row: u32| Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0000 | row)));
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                call(1),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                call(2),
                Instruction::new(Opcode::LdcI4, Operand::Int32(1)),
                Instruction::new(Opcode::Brtrue, Operand::Target(2)),
                Instruction::simple(Opcode::Endfinally),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                handler_range: lamella_cil::InstructionRange { start: 2, end: 6 },
                kind: EhKind::Finally,
            }]
            .into_boxed_slice(),
        };
        let func = lowered(&body, &CallsWithMessages);
        let turned = block_calling(&func, 2);
        let clears = |block: &BasicBlock| stored_word(block, G_EXCEPTION_TAG_OFFSET).is_some_and(|value| {
            matches!(defined_in(&func, value), Some((_, Inst::ConstInt { value: 0, .. })))
        });
        let entries: Vec<usize> = (0..func.blocks.len()).filter(|&b| clears(&func.blocks[b])).collect();
        assert_eq!(entries.len(), 1, "the passing exception is taken out of flight in one place");
        assert!(reached_from(&func, entries[0])[turned], "which the loop follows");
        assert!(!reached_from(&func, turned)[entries[0]], "and never comes back to");
    }

    /// A handler that can run no other managed code leaves the passing exception where it is, and its end asks the word in
    /// flight. Nothing in such a handler can see that word, so keeping the exception aside would only add code.
    #[test]
    fn a_finally_that_calls_nothing_leaves_the_passing_exception_in_flight() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0001))),
                Instruction::new(Opcode::Leave, Operand::Target(5)),
                Instruction::new(Opcode::LdcI4, Operand::Int32(7)),
                Instruction::new(Opcode::Stloc, Operand::Variable(0)),
                Instruction::simple(Opcode::Endfinally),
                Instruction::new(Opcode::Ldloc, Operand::Variable(0)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                handler_range: lamella_cil::InstructionRange { start: 2, end: 5 },
                kind: EhKind::Finally,
            }]
            .into_boxed_slice(),
        };
        let func = lower_method_typed(&body, &CallsWithMessages, &[], &[MirType::I32], Returns::FromBody, Narrowing::default())
            .expect("the body lowers")
            .0;
        assert!(lamella_ir::verify(&func).is_ok());
        let stores = func.blocks.iter().flat_map(|block| &block.insts).filter(|(_, inst)| matches!(inst, Inst::StaticStore { .. })).count();
        assert_eq!(stores, 0, "no word of the exception is written");
        let handler = func
            .blocks
            .iter()
            .position(|block| block.insts.iter().any(|(_, inst)| matches!(inst, Inst::ConstInt { value: 7, .. })))
            .expect("the handler's one constant");
        match &func.blocks[handler].terminator {
            Some(Terminator::Branch { cond, .. }) => {
                assert!(loads_word(&func, *cond, G_EXCEPTION_TAG_OFFSET), "its end asks the word in flight");
                assert_eq!(defined_in(&func, *cond).map(|(b, _)| b), Some(handler));
            }
            other => panic!("the handler ends in a branch, got {other:?}"),
        }
    }

    /// `.try { T(); } fault { F(); }`, around it a `catch`: the fault handler runs when an exception leaves its try and not when a
    /// `leave` does (ECMA-335 6th ed I.12.4.2.6), and the exception goes on to the `catch` from there.
    #[test]
    fn a_fault_handler_runs_for_an_exception_and_not_for_a_leave() {
        let call = |row: u32| Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0000 | row)));
        let range = |start, end| lamella_cil::InstructionRange { start, end };
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                call(1),
                Instruction::new(Opcode::Leave, Operand::Target(7)),
                call(2),
                Instruction::simple(Opcode::Endfinally),
                Instruction::simple(Opcode::Pop),
                call(3),
                Instruction::new(Opcode::Leave, Operand::Target(7)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![
                EhClause { try_range: range(0, 2), handler_range: range(2, 4), kind: EhKind::Fault },
                EhClause {
                    try_range: range(0, 4),
                    handler_range: range(4, 7),
                    kind: EhKind::Catch(lamella_token::Token(0x0100_0001)),
                },
            ]
            .into_boxed_slice(),
        };
        let func = lowered(&body, &CallsWithMessages);
        let (threw, left) = match &func.blocks[block_calling(&func, 1)].terminator {
            Some(Terminator::Branch { if_true, if_false, .. }) => (if_true.0 as usize, if_false.0 as usize),
            other => panic!("the call is followed by its test, got {other:?}"),
        };
        let [fault, caught] = [2, 3].map(|callee| block_calling(&func, callee));
        assert!(reached_from(&func, threw)[fault], "an exception runs the fault handler");
        assert!(!reached_from(&func, left)[fault], "and a leave does not");
        let mut cut = func.clone();
        cut.blocks[fault].terminator = Some(Terminator::Unreachable);
        assert!(reached_from(&func, fault)[caught], "the catch takes the exception from the fault handler's end");
        assert!(!reached_from(&cut, threw)[caught], "and not before it");
        let kept = stored_word(&func.blocks[fault], G_EXCEPTION_TAG_OFFSET).expect("its entry clears the tag");
        assert!(matches!(defined_in(&func, kept), Some((_, Inst::ConstInt { value: 0, .. }))));
    }

    /// `try { try { T(); } catch (Second) { } finally { F(); } } catch (First) { C(); }`: the outer clause covers the call and can
    /// take what it throws, and the finally block runs before it does (ECMA-335 6th ed I.12.4.2.5). The same holds one level out,
    /// where the end of a finally block goes on with the search and meets a clause that does not take the exception.
    #[test]
    fn a_catch_further_out_is_not_entered_past_a_finally() {
        /// Two exception types, told apart by the row of the clause's type.
        struct TwoTypes;
        impl CallResolver for TwoTypes {
            fn resolve(&self, operand: &Operand) -> Option<CallInfo> {
                CatchAllCalls.resolve(operand)
            }
            fn subtype_tags(&self, operand: &Operand) -> Vec<u32> {
                match operand {
                    Operand::Token(token) => alloc::vec![0x8000_0000 | (token.0 & 0xFF)],
                    _ => Vec::new(),
                }
            }
        }
        let call = |row: u32| Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token(0x0600_0000 | row)));
        let leave = || Instruction::new(Opcode::Leave, Operand::Target(13));
        let clause = |start, handler, end, kind| EhClause {
            try_range: lamella_cil::InstructionRange { start, end: handler },
            handler_range: lamella_cil::InstructionRange { start: handler, end },
            kind,
        };
        let catch = |row: u32| EhKind::Catch(lamella_token::Token(0x0100_0000 | row));
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                call(1),
                leave(),
                Instruction::simple(Opcode::Pop),
                leave(),
                call(2),
                Instruction::simple(Opcode::Endfinally),
                Instruction::simple(Opcode::Pop),
                leave(),
                call(3),
                Instruction::simple(Opcode::Endfinally),
                Instruction::simple(Opcode::Pop),
                call(4),
                leave(),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![
                clause(0, 2, 4, catch(2)),
                clause(0, 4, 6, EhKind::Finally),
                clause(0, 6, 8, catch(2)),
                clause(0, 8, 10, EhKind::Finally),
                clause(0, 10, 13, catch(1)),
            ]
            .into_boxed_slice(),
        };
        let func = lowered(&body, &TwoTypes);
        let [inner, outer, caught] = [2, 3, 4].map(|callee| block_calling(&func, callee));
        let only_through = |from: usize, by: usize| {
            let mut cut = func.clone();
            cut.blocks[by].terminator = Some(Terminator::Unreachable);
            assert!(reached_from(&func, from)[caught], "C is reached at all");
            !reached_from(&cut, from)[caught]
        };
        assert!(only_through(block_calling(&func, 1), inner), "from the throwing call, past the inner finally");
        assert!(only_through(inner, outer), "and from the end of that, past the outer one");
    }

    #[test]
    fn an_intervening_finally_is_not_skipped_when_a_catch_also_covers_the_call() {
        let func = lower_method_typed(
            &a_finally_inside_a_catch_try(),
            &CatchAllCalls,
            &[],
            &[],
            Returns::FromBody,
            Narrowing::default(),
        )
            .expect("a try/finally inside a try/catch lowers")
            .0;
        assert!(lamella_ir::verify(&func).is_ok());

        let finally_entry = func
            .blocks
            .iter()
            .position(|blk| {
                blk.insts
                    .iter()
                    .any(|(_, inst)| matches!(inst, Inst::Call { callee: 2, .. }))
            })
            .expect("the finally body is lowered");
        let throwing = func
            .blocks
            .iter()
            .find(|blk| {
                blk.insts
                    .iter()
                    .any(|(_, inst)| matches!(inst, Inst::Call { callee: 1, .. }))
            })
            .expect("the throwing call is lowered");
        let taken = match &throwing.terminator {
            Some(Terminator::Branch { if_true, .. }) => if_true.0 as usize,
            other => panic!("the call's block must end in the tag check, got {other:?}"),
        };
        let reached = match &func.blocks[taken].terminator {
            Some(Terminator::Jump { target, .. }) => target.0 as usize,
            other => panic!("the landing must jump onward, got {other:?}"),
        };
        assert_eq!(
            reached, finally_entry,
            "the in-flight exception must run the intervening finally, not jump past it into the catch"
        );
    }

    #[test]
    fn a_finally_that_ran_on_the_exceptional_path_resumes_the_search_at_the_enclosing_catch() {
        let func = lower_method_typed(
            &a_finally_inside_a_catch_try(),
            &CatchAllCalls,
            &[],
            &[],
            Returns::FromBody,
            Narrowing::default(),
        )
            .expect("a try/finally inside a try/catch lowers")
            .0;
        assert!(lamella_ir::verify(&func).is_ok());

        let endfinally = func
            .blocks
            .iter()
            .find(|blk| {
                blk.insts
                    .iter()
                    .any(|(_, inst)| matches!(inst, Inst::Call { callee: 3, .. }))
            })
            .expect("the finally body's last call is lowered");
        let in_flight = match &endfinally.terminator {
            Some(Terminator::Branch { if_true, .. }) => if_true.0 as usize,
            other => panic!("the endfinally must branch on the tag, got {other:?}"),
        };
        assert!(
            !matches!(func.blocks[in_flight].terminator, Some(Terminator::Return(_))),
            "a set tag must not simply return; the enclosing catch has not been searched yet"
        );
        let dispatch = &func.blocks[in_flight];
        let cond = match &dispatch.terminator {
            Some(Terminator::Branch { cond, .. }) => *cond,
            other => panic!("the resume target must be a dispatch, got {other:?}"),
        };
        assert!(
            dispatch.insts.iter().any(|(id, inst)| *id == cond
                && matches!(
                    inst,
                    Inst::StaticLoad {
                        owner: StaticOwner::Own,
                        offset: G_EXCEPTION_TAG_OFFSET
                    }
                )),
            "the dispatch tests the tag it was entered with"
        );
        let matched = match &dispatch.terminator {
            Some(Terminator::Branch { if_true, .. }) => if_true.0 as usize,
            _ => unreachable!("checked above"),
        };
        assert!(
            func.blocks[matched].insts.iter().any(|(_, inst)| matches!(
                inst,
                Inst::StaticStore {
                    owner: StaticOwner::Own,
                    offset: G_EXCEPTION_TAG_OFFSET,
                    ..
                }
            )),
            "entering the handler clears the in-flight tag"
        );
    }

    #[test]
    fn a_finally_handler_entry_is_not_mistaken_for_unreachable() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4, Operand::Int32(2)),
                Instruction::new(Opcode::Stloc, Operand::Variable(0)),
                Instruction::new(Opcode::Leave, Operand::Target(6)),
                Instruction::new(Opcode::LdcI4, Operand::Int32(40)),
                Instruction::new(Opcode::Stloc, Operand::Variable(1)),
                Instruction::simple(Opcode::Endfinally),
                Instruction::new(Opcode::Ldloc, Operand::Variable(0)),
                Instruction::new(Opcode::Ldloc, Operand::Variable(1)),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 2, end: 3 },
                handler_range: lamella_cil::InstructionRange { start: 3, end: 6 },
                kind: EhKind::Finally,
            }]
            .into_boxed_slice(),
        };
        let func = lower_method_typed(&body, &NoCalls, &[], &[MirType::I32, MirType::I32], Returns::FromBody, Narrowing::default())
            .expect("a try/finally lowers")
            .0;
        assert!(lamella_ir::verify(&func).is_ok());
        let finally_present = func.blocks.iter().any(|blk| {
            blk.insts.iter().any(
                |(_, inst)| matches!(inst, Inst::ConstInt { value: 40, .. }),
            )
        });
        assert!(
            finally_present,
            "the finally handler's body must survive lowering"
        );
        assert!(
            !func.blocks.iter().any(|blk| {
                matches!(blk.terminator, Some(Terminator::Unreachable)) && blk.insts.is_empty()
            }),
            "nothing in a straight-line try/finally is unreachable"
        );
    }

    #[test]
    fn lowers_string_op_equality_to_a_compare() {
        struct StringMock;
        impl CallResolver for StringMock {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 2,
                    has_result: true,
                    result_type: Some(MirType::I32),
                    has_this: false,
                    target: CallTarget::Intrinsic(Intrinsic::StringEquals),
                })
            }
            fn user_string(&self, _operand: &Operand) -> Option<Box<[u16]>> {
                Some(alloc::vec![0x78u16].into_boxed_slice())
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::Ldstr, Operand::None),
                Instruction::new(Opcode::Ldstr, Operand::None),
                Instruction::new(Opcode::Call, Operand::None),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &StringMock).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts = &func.blocks[0].insts;
        assert_eq!(
            insts
                .iter()
                .filter(|(_, i)| matches!(i, Inst::StringLiteral { .. }))
                .count(),
            2
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::StringEquals { .. }))
        );
        assert_eq!(func.ret, Some(MirType::I32));
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn lowers_arguments_and_locals() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.params.len(), 2);
        assert_eq!(func.ret, Some(MirType::I32));
    }

    #[test]
    fn lowers_neg() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI45),
                Instruction::simple(Opcode::Neg),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
    }

    #[test]
    fn lowers_float_neg_without_a_type_mismatch() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcR8, Operand::Float64(1.5)),
                Instruction::simple(Opcode::Neg),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::F64));
    }

    /// Runs a one-block body made of the instructions a float negation lowers to, over each value's
    /// bits (an `F64` or `I64` value is 64 bits, any other 32), and answers the returned value's
    /// bits. A float `Sub` computes in Rust's `f32`/`f64`, which round as IEC 60559 does. Any other
    /// instruction panics, so a lowering that grows a step cannot be judged by a model that skips it.
    fn run_straight_line(func: &Function) -> u64 {
        let mut values: alloc::collections::BTreeMap<u32, u64> = alloc::collections::BTreeMap::new();
        let mut cells: alloc::collections::BTreeMap<u32, [u8; 8]> = alloc::collections::BTreeMap::new();
        let width = |t: MirType| if matches!(t, MirType::F64 | MirType::I64) { 8 } else { 4 };
        let block = &func.blocks[func.entry.0 as usize];
        for (value, inst) in &block.insts {
            let bits = match inst {
                Inst::ConstInt { ty, value } if width(*ty) == 8 => *value as u64,
                Inst::ConstInt { value, .. } => u64::from(*value as u32),
                Inst::Binary { op: BinOp::Sub, lhs, rhs } => match func.value_types[lhs.index()] {
                    MirType::F64 => {
                        (f64::from_bits(values[&lhs.0]) - f64::from_bits(values[&rhs.0])).to_bits()
                    }
                    MirType::F32 => u64::from(
                        (f32::from_bits(values[&lhs.0] as u32) - f32::from_bits(values[&rhs.0] as u32))
                            .to_bits(),
                    ),
                    other => panic!("the model subtracts floats only, not {other:?}"),
                },
                Inst::Binary { op: BinOp::Xor, lhs, rhs } => values[&lhs.0] ^ values[&rhs.0],
                Inst::InitStruct => {
                    cells.insert(value.0, [0; 8]);
                    0
                }
                Inst::FieldStore { base, offset, value: stored } => {
                    let w = width(func.value_types[stored.index()]);
                    let at = *offset as usize;
                    let cell = cells.get_mut(&base.0).expect("a store into a cell");
                    cell[at..at + w].copy_from_slice(&values[&stored.0].to_le_bytes()[..w]);
                    0
                }
                Inst::FieldLoad { base, offset } => {
                    let w = width(func.value_types[value.index()]);
                    let at = *offset as usize;
                    let mut word = [0u8; 8];
                    word[..w].copy_from_slice(&cells[&base.0][at..at + w]);
                    u64::from_le_bytes(word)
                }
                other => panic!("the model does not interpret {other:?}"),
            };
            values.insert(value.0, bits);
        }
        match &block.terminator {
            Some(Terminator::Return(Some(returned))) => values[&returned.0],
            other => panic!("a one-block body returns one value, not {other:?}"),
        }
    }

    #[test]
    fn lowers_a_float_neg_as_a_sign_flip() {
        let negation = |load: Instruction| MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![load, Instruction::simple(Opcode::Neg), Instruction::simple(Opcode::Ret)]
                .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        for bits in [
            0u64,
            1 << 63,
            1.5f64.to_bits(),
            f64::INFINITY.to_bits(),
            f64::NEG_INFINITY.to_bits(),
            0x7FF8_0000_0000_0000,
            0xFFF8_0000_0000_0000,
            1,
        ] {
            let load = Instruction::new(Opcode::LdcR8, Operand::Float64(f64::from_bits(bits)));
            let func = lower_method(&negation(load)).unwrap();
            assert!(lamella_ir::verify(&func).is_ok());
            assert_eq!(func.ret, Some(MirType::F64));
            assert_eq!(run_straight_line(&func), bits ^ (1 << 63), "-({bits:#018x}) as a double");
        }
        for bits in [
            0u32,
            1 << 31,
            1.5f32.to_bits(),
            f32::INFINITY.to_bits(),
            f32::NEG_INFINITY.to_bits(),
            0x7FC0_0000,
            0xFFC0_0000,
            1,
        ] {
            let load = Instruction::new(Opcode::LdcR4, Operand::Float32(f32::from_bits(bits)));
            let func = lower_method(&negation(load)).unwrap();
            assert!(lamella_ir::verify(&func).is_ok());
            assert_eq!(func.ret, Some(MirType::F32));
            assert_eq!(
                run_straight_line(&func),
                u64::from(bits ^ (1 << 31)),
                "-({bits:#010x}) as a float"
            );
        }
    }

    #[test]
    fn lowers_a_counting_loop() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::Stloc1),
                Instruction::new(Opcode::BrS, Operand::Target(13)),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ldloc1),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldloc1),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Stloc1),
                Instruction::simple(Opcode::Ldloc1),
                Instruction::simple(Opcode::LdcI45),
                Instruction::new(Opcode::BleS, Operand::Target(5)),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert_eq!(func.blocks.len(), 5);
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(func.value_types.len() > 8);
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn threads_a_loop_local_written_in_the_condition_of_an_empty_bodied_loop() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Stloc0),
                Instruction::new(Opcode::BrS, Operand::Target(4)),
                Instruction::simple(Opcode::Nop),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Dup),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::LdcI41),
                Instruction::simple(Opcode::Clt),
                Instruction::new(Opcode::BrtrueS, Operand::Target(3)),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());

        let (condition, increment) = func
            .blocks
            .iter()
            .enumerate()
            .find_map(|(index, block)| {
                block
                    .insts
                    .iter()
                    .find_map(|(value, inst)| match inst {
                        Inst::Binary { op: BinOp::Add, .. } => Some(*value),
                        _ => None,
                    })
                    .map(|value| (index, value))
            })
            .expect("the condition block increments the local");

        let carried = func.blocks.iter().any(|block| {
            matches!(
                &block.terminator,
                Some(Terminator::Jump { args, .. }) if args.first() == Some(&increment)
            )
        });
        assert!(
            carried,
            "no edge carries the incremented local around the loop -- the loop reads its entry value \
             forever"
        );

        let body = func
            .blocks
            .iter()
            .find(|block| {
                !block.params.is_empty()
                    && matches!(
                        &block.terminator,
                        Some(Terminator::Jump { target, .. }) if target.index() == condition
                    )
            })
            .expect("the body is a parameter-taking block that jumps to the condition");
        let Some(Terminator::Jump { args, .. }) = &body.terminator else {
            unreachable!("matched above")
        };
        assert_eq!(
            args.first(),
            body.params.first(),
            "the body passes its own parameter on, which is what the split block filled"
        );
    }

    #[test]
    fn lowers_an_if_else() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI45),
                Instruction::simple(Opcode::LdcI43),
                Instruction::new(Opcode::BgtS, Operand::Target(5)),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(9)),
                Instruction::simple(Opcode::Ret),
                Instruction::simple(Opcode::LdcI47),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert_eq!(func.blocks.len(), 3);
        assert!(lamella_ir::verify(&func).is_ok());
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn lowers_a_conditional_branch_into_a_merge() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: true,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI45),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::LdcI40),
                Instruction::new(Opcode::BleS, Operand::Target(7)),
                Instruction::simple(Opcode::LdcI47),
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(Opcode::Ldloc0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.blocks.len(), 4);
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn discovers_an_if_else_cfg() {
        let code = [
            Instruction::simple(Opcode::Ldarg0),
            Instruction::simple(Opcode::LdcI40),
            Instruction::new(Opcode::BgtS, Operand::Target(5)),
            Instruction::simple(Opcode::LdcI42),
            Instruction::simple(Opcode::Ret),
            Instruction::simple(Opcode::LdcI41),
            Instruction::simple(Opcode::Ret),
        ];
        let blocks = control_flow::discover_blocks(&code, &[], &|_| false, &|_| false, &|_| false, &|_| false, &[], false);
        assert_eq!(blocks, vec![(0, 3), (3, 5), (5, 7)]);
        let preds = control_flow::predecessors(&code, &blocks);
        assert!(preds[0].is_empty());
        assert_eq!(preds[1], vec![0]);
        assert_eq!(preds[2], vec![0]);
    }

    #[test]
    fn lowers_an_entry_block_as_a_loop_header() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::BrtrueS, Operand::Target(0)),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let back_edges = func
            .blocks
            .iter()
            .filter(|b| {
                matches!(&b.terminator, Some(Terminator::Jump { target, args })
                    if *target == BlockId(0) && args.len() == 1)
            })
            .count();
        assert_eq!(back_edges, 1);
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn lowers_the_receive_core_entry_loop_shape() {
        struct Poll;
        impl CallResolver for Poll {
            fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(MirType::I32),
                    has_this: false,
                    target: CallTarget::Internal(9),
                })
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::Call, Operand::None),
                Instruction::new(Opcode::StlocS, Operand::Variable(0)),
                Instruction::new(Opcode::LdlocS, Operand::Variable(0)),
                Instruction::simple(Opcode::LdcI45),
                Instruction::new(Opcode::BeqS, Operand::Target(0)),
                Instruction::new(Opcode::LdlocS, Operand::Variable(0)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) =
            lower_method_typed(&body, &Poll, &[MirType::I32], &[MirType::I32], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let back_edges = func
            .blocks
            .iter()
            .filter(|b| {
                matches!(&b.terminator, Some(Terminator::Jump { target, args })
                    if *target == BlockId(0) && args.len() == 1)
            })
            .count();
        assert_eq!(back_edges, 1);
        let poll_result = func.blocks[0].insts.iter().find_map(|(v, i)| match i {
            Inst::Call { callee: 9, .. } => Some(*v),
            _ => None,
        });
        let returned = func.blocks.iter().find_map(|b| match &b.terminator {
            Some(Terminator::Return(Some(v))) => Some(*v),
            _ => None,
        });
        assert!(poll_result.is_some());
        assert_eq!(returned, poll_result);
    }

    #[test]
    fn a_back_edge_preserves_the_argument_cell_initialized_at_entry() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::BrtrueS, Operand::Target(0)),
                Instruction::new(Opcode::LdargaS, Operand::Variable(0)),
                Instruction::simple(Opcode::Pop),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body, &NoCalls, &[MirType::I32], &[], Returns::FromBody, Narrowing::default(),
        ).unwrap();
        assert_eq!(lamella_ir::verify(&func), Ok(()));
        let entry = &func.blocks[func.entry.index()];
        assert!(entry.insts.iter().any(|(_, inst)| matches!(inst, Inst::InitStruct)));
        for block in &func.blocks {
            match block.terminator.as_ref().unwrap() {
                Terminator::Jump { target, .. } => assert_ne!(*target, func.entry),
                Terminator::Branch { if_true, if_false, .. } => {
                    assert_ne!(*if_true, func.entry);
                    assert_ne!(*if_false, func.entry);
                }
                _ => {}
            }
        }
    }

    #[test]
    fn lowers_a_switch() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::Switch, Operand::Switch(vec![4, 6, 8].into())),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(40)),
                Instruction::simple(Opcode::Ret),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(10)),
                Instruction::simple(Opcode::Ret),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(20)),
                Instruction::simple(Opcode::Ret),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(30)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let eq_tests = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|(_, i)| matches!(i, Inst::Compare { op: CmpOp::Eq, .. }))
            .count();
        assert_eq!(eq_tests, 3);
        assert_eq!(func.blocks.len(), 7);
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn switch_splits_a_merge_case_edge() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::Switch, Operand::Switch(vec![3].into())),
                Instruction::new(Opcode::BrS, Operand::Target(3)),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(42)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.blocks.len(), 4);
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn discovers_a_switch_cfg() {
        let code = [
            Instruction::simple(Opcode::Ldarg0),
            Instruction::new(Opcode::Switch, Operand::Switch(vec![4, 6, 8].into())),
            Instruction::new(Opcode::LdcI4S, Operand::Int8(40)),
            Instruction::simple(Opcode::Ret),
            Instruction::new(Opcode::LdcI4S, Operand::Int8(10)),
            Instruction::simple(Opcode::Ret),
            Instruction::new(Opcode::LdcI4S, Operand::Int8(20)),
            Instruction::simple(Opcode::Ret),
            Instruction::new(Opcode::LdcI4S, Operand::Int8(30)),
            Instruction::simple(Opcode::Ret),
        ];
        let blocks = control_flow::discover_blocks(&code, &[], &|_| false, &|_| false, &|_| false, &|_| false, &[], false);
        assert_eq!(blocks, vec![(0, 2), (2, 4), (4, 6), (6, 8), (8, 10)]);
        let preds = control_flow::predecessors(&code, &blocks);
        assert!(preds[0].is_empty());
        assert_eq!(preds[1], vec![0]);
        assert_eq!(preds[2], vec![0]);
        assert_eq!(preds[3], vec![0]);
        assert_eq!(preds[4], vec![0]);
    }

    /// `(object[])x` READS THE ELEMENT KIND AND NEVER THE ELEMENT DESCRIPTOR, which is the whole
    /// reason it is its own arm.
    ///
    /// `element_desc@16` is ABSENT for an element no metadata row names -- a nested array -- so a
    /// chain walk from it starts at the ARRAY's own descriptor and answers a question nobody asked.
    /// `element_kind@4` is emitted unconditionally and separates a traced pointer from every value
    /// element in one compare, so `int[][]` and `string[]` are accepted and `int[]` and a struct
    /// array are refused by the same word.
    ///
    /// The negative half is the load-bearing one: if a later edit routes this through
    /// [`ArrayElementTest::Chain`] it will still pass every `string[]` row and silently start
    /// answering `(object[])int[][]` wrong, which is the row no corpus program covers.
    #[test]
    fn an_object_array_cast_reads_the_element_kind_and_not_the_element_descriptor() {
        struct ObjectArray;
        impl CallResolver for ObjectArray {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn array_cast_test(&self, _: &Operand) -> Option<ArrayCastTest> {
                Some(ArrayCastTest {
                    rank: 1,
                    element: ArrayElementTest::Reference,
                })
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldnull),
                Instruction::new(
                    Opcode::Isinst,
                    Operand::Token(lamella_token::Token::new(0x1b, 1)),
                ),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &ObjectArray).expect("isinst object[] lowers");
        assert!(lamella_ir::verify(&func).is_ok(), "the emitted MIR verifies");

        let constants: Vec<i64> = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|(_, i)| match i {
                Inst::ConstInt { value, .. } => Some(*value),
                _ => None,
            })
            .collect();
        let words: Vec<i64> = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|(_, i)| match i {
                Inst::DescriptorWord { offset, .. } => Some(i64::from(*offset)),
                _ => None,
            })
            .collect();
        assert!(
            words.contains(&i64::from(ARRAY_ELEMENT_KIND_OFFSET)),
            "the test must reach `element_kind@4`; words read were {words:?}"
        );
        assert!(
            !words.contains(&i64::from(ARRAY_ELEMENT_DESC_OFFSET)),
            "reading `element_desc@16` is the defect this arm exists to avoid -- it is ABSENT for a \
             nested array, and a walk from it lands on the array's own descriptor"
        );
        assert!(
            constants.contains(&i64::from(crate::resolver::ELEMENT_KIND_REFERENCE)),
            "the kind is compared against REFERENCE, so every value element is refused"
        );
    }

    #[test]
    fn lowers_reference_array_element_access() {
        struct Arrays;
        impl CallResolver for Arrays {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn array_element(&self, _: &Operand) -> Option<ArrayElement> {
                Some(ArrayElement {
                    component: None,
                    handle: lamella_ir::TypeHandle(9),
                    element: None,
                    element_size: 4,
                    element_kind: crate::resolver::ELEMENT_KIND_REFERENCE,
                    element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
                })
            }
            fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
                Some(1)
            }
        }
        let body = MethodBodyImage {
            max_stack: 4,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI41),
                Instruction::new(Opcode::Newarr, Operand::Token(lamella_token::Token::new(0x01, 2))),
                Instruction::simple(Opcode::Dup),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::Ldnull),
                Instruction::simple(Opcode::StelemRef),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdelemRef),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &Arrays).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::ArrayStore {
                element_size: 4,
                ..
            }
        )));
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::ArrayLoad {
                element_size: 4,
                signed: false,
                ..
            }
        )));
        assert_eq!(func.ret, Some(MirType::ObjectRef));
    }

    /// A class library with an array initializer, and one field that has this many bytes of data.
    struct Initializer {
        bytes: u8,
        read_only: bool,
    }

    impl CallResolver for Initializer {
        fn resolve(&self, _: &Operand) -> Option<CallInfo> {
            Some(CallInfo {
                args: 2,
                has_result: false,
                result_type: None,
                has_this: false,
                target: CallTarget::Intrinsic(Intrinsic::InitializeArray),
            })
        }
        fn array_element(&self, _: &Operand) -> Option<ArrayElement> {
            Some(ArrayElement {
                component: None,
                handle: lamella_ir::TypeHandle(9),
                element: None,
                element_size: 4,
                element_kind: 5,
                element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
            })
        }
        fn array_md_op(&self, _: &Operand) -> Option<ArrayMDOp> {
            Some(ArrayMDOp::New {
                handle: lamella_ir::TypeHandle(9),
                element_size: 2,
                element_kind: 3,
                element: None,
                component: None,
                element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
                rank: 3,
            })
        }
        fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
            Some(1)
        }
        fn field_data(&self, _: &Operand) -> Option<Box<[u8]>> {
            Some((1..=self.bytes).collect())
        }
        fn field_is_init_only(&self, _: &Operand) -> bool {
            self.read_only
        }
    }

    fn naming(opcode: Opcode) -> Instruction {
        Instruction::new(opcode, Operand::Token(lamella_token::Token::new(0x04, 1)))
    }

    /// `new int[3] { .. }`, as a compiler writes it for constants.
    fn array_of_three() -> Vec<Instruction> {
        vec![
            Instruction::simple(Opcode::LdcI43),
            naming(Opcode::Newarr),
            Instruction::simple(Opcode::Dup),
            naming(Opcode::Ldtoken),
            naming(Opcode::Call),
        ]
    }

    fn lowered_with(code: Vec<Instruction>, resolver: &Initializer) -> Result<Function, CilError> {
        let body = MethodBodyImage {
            max_stack: 4,
            init_locals: false,
            local_var_sig: None,
            code: code.into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        lower_method_debug_with(&body, resolver).map(|(func, _)| func)
    }

    /// An array of constants is filled with as many bytes as it takes, from a field that can have more. One with fewer raises in .NET, and the call is refused.
    #[test]
    fn an_array_of_constants_is_filled_from_its_field() {
        let mut code = array_of_three();
        code.push(Instruction::simple(Opcode::Ret));
        let func = lowered_with(code.clone(), &Initializer { bytes: 16, read_only: true }).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        let defined = |value: ValueId| insts.iter().find(|(v, _)| *v == value).map(|(_, inst)| inst).unwrap();
        let (dst, src, size) = insts
            .iter()
            .find_map(|(_, inst)| match inst {
                Inst::CopyBlock { dst, src, size } => Some((*dst, *src, *size)),
                _ => None,
            })
            .expect("the elements are copied");
        assert!(matches!(defined(dst), Inst::FieldAddr { offset: 4, .. }), "behind the length");
        assert!(matches!(defined(src), Inst::DataAddr { bytes } if bytes.len() == 16));
        assert!(matches!(defined(size), Inst::ConstInt { value: 12, .. }), "three of four bytes");
        assert!(matches!(
            lowered_with(code, &Initializer { bytes: 11, read_only: true }),
            Err(CilError::Unsupported(Opcode::Call))
        ));
    }

    /// THE SIZE IS THE ONE THAT THE INSTRUCTIONS SAY, and where they do not say one, or a jump comes in between them, there is none.
    #[test]
    fn the_size_of_an_array_of_constants_is_read_from_the_instructions_that_make_it() {
        let field = Initializer { bytes: 12, read_only: true };
        let straight = array_of_three();
        assert_eq!(array_of_constant_size(&straight, 4, &field), Some((4, 12)));

        // Another length can reach `newarr`.
        let mut entered = vec![
            Instruction::simple(Opcode::LdcI45),
            Instruction::simple(Opcode::Ldarg0),
            Instruction::new(Opcode::BrtrueS, Operand::Target(5)),
            Instruction::simple(Opcode::Pop),
        ];
        entered.extend(straight.iter().cloned());
        assert_eq!(array_of_constant_size(&entered, 8, &field), None);
        // One to the first length brings nothing of its own.
        entered[2] = Instruction::new(Opcode::BrtrueS, Operand::Target(4));
        assert_eq!(array_of_constant_size(&entered, 8, &field), Some((4, 12)));

        let mut computed = straight.clone();
        computed[0] = Instruction::simple(Opcode::Ldarg0);
        assert_eq!(array_of_constant_size(&computed, 4, &field), None);

        // `new short[2, 3, 4]`: three lengths stand before the elements.
        let lengths = [Opcode::LdcI42, Opcode::LdcI43, Opcode::LdcI44].map(Instruction::simple);
        let rectangular: Vec<_> = lengths.into_iter().chain([naming(Opcode::Newobj)]).chain(straight[2..].iter().cloned()).collect();
        assert_eq!(array_of_constant_size(&rectangular, 6, &field), Some((12, 48)));
        assert_eq!(array_of_constant_size(&rectangular[1..], 5, &field), None, "a length is missing");
    }

    /// The address of a field with data is the address of the data in the image. A field that may be written has no such place, and no other: refused.
    #[test]
    fn the_address_of_a_field_with_data_is_in_the_image() {
        let code = || vec![naming(Opcode::Ldsflda), Instruction::simple(Opcode::Pop), Instruction::simple(Opcode::Ret)];
        let func = lowered_with(code(), &Initializer { bytes: 5, read_only: true }).unwrap();
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).map(|(_, inst)| inst).collect();
        assert!(matches!(insts[..], [Inst::DataAddr { bytes }, ..] if bytes[..] == [1, 2, 3, 4, 5]), "{insts:?}");
        assert!(matches!(
            lowered_with(code(), &Initializer { bytes: 5, read_only: false }),
            Err(CilError::BadOperand)
        ));
    }

    #[test]
    fn lowers_long_array_element_access() {
        struct LongArrays;
        impl CallResolver for LongArrays {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn array_element(&self, _: &Operand) -> Option<ArrayElement> {
                Some(ArrayElement {
                    component: None,
                    handle: lamella_ir::TypeHandle(8),
                    element: None,
                    element_size: 8,
                    element_kind: crate::resolver::ELEMENT_KIND_REFERENCE,
                    element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
                })
            }
            fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
                Some(1)
            }
        }
        let body = MethodBodyImage {
            max_stack: 4,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI41),
                Instruction::new(Opcode::Newarr, Operand::Token(lamella_token::Token::new(0x01, 1))),
                Instruction::simple(Opcode::Dup),
                Instruction::simple(Opcode::LdcI40),
                Instruction::new(Opcode::LdcI8, Operand::Int64(42)),
                Instruction::simple(Opcode::StelemI8),
                Instruction::simple(Opcode::LdcI40),
                Instruction::simple(Opcode::LdelemI8),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &LongArrays).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::ArrayStore {
                element_size: 8,
                ..
            }
        )));
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::ArrayLoad {
                element_size: 8,
                ..
            }
        )));
        assert_eq!(func.ret, Some(MirType::I64));
    }

    #[test]
    fn lowers_box_and_unbox() {
        struct BoxMock;
        impl CallResolver for BoxMock {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn boxed_layout(&self, _: &Operand) -> Option<ReferenceLayout> {
                Some(ReferenceLayout {
                    handle: lamella_ir::TypeHandle(7),
                    size: 4,
                    reference_offsets: Vec::new(),
                })
            }
            fn boxed_value_type(&self, _: &Operand) -> Option<MirType> {
                Some(MirType::I32)
            }
            fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
                Some(0x8000_0001)
            }
        }
        let int = Operand::Token(lamella_token::Token::new(0x01, 7));
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4S, Operand::Int8(40)),
                Instruction::new(Opcode::Box, int.clone()),
                Instruction::new(Opcode::UnboxAny, int),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &BoxMock).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::Alloc {
                payload_size: 4,
                ..
            }
        )));
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldStore { offset: 0, .. }))
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldLoad { offset: 0, .. }))
        );
        assert_eq!(func.ret, Some(MirType::I32));
        #[cfg(feature = "arm32")]
        {
            assert!(
                matches!(
                    crate::arm32::lower_module(&[func.clone()]),
                    Err(crate::arm32::LowerError::CallUnsupported)
                ),
                "the flat path cannot box -- boxing requires the GC allocator"
            );
            let image = crate::arm32::lower_module_gc(&[func], 0x1234_ABCD)
                .expect("the GC path lowers boxing");
            let alloc_addr_le = 0x1234_ABCDu32.to_le_bytes();
            assert!(
                image.windows(4).any(|w| w == alloc_addr_le.as_slice()),
                "the lamella_gc_alloc address is emitted as the Alloc call target"
            );
        }
    }

    #[test]
    fn lowers_box_unbox_ldobj() {
        struct BoxMock;
        impl CallResolver for BoxMock {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn boxed_layout(&self, _: &Operand) -> Option<ReferenceLayout> {
                Some(ReferenceLayout {
                    handle: lamella_ir::TypeHandle(7),
                    size: 4,
                    reference_offsets: Vec::new(),
                })
            }
            fn type_operand_mir(&self, _: &Operand) -> Option<MirType> {
                Some(MirType::I32)
            }
        }
        let int = Operand::Token(lamella_token::Token::new(0x01, 7));
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4S, Operand::Int8(40)),
                Instruction::new(Opcode::Box, int.clone()),
                Instruction::new(Opcode::Unbox, int.clone()),
                Instruction::new(Opcode::Ldobj, int),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_debug_with(&body, &BoxMock).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::Alloc {
                payload_size: 4,
                ..
            }
        )));
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldStore { offset: 0, .. }))
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldLoad { offset: 0, .. }))
        );
        assert_eq!(func.ret, Some(MirType::I32));
    }

    #[test]
    fn lowers_ldc_r8_and_ignores_no_op_prefixes() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Volatile),
                Instruction::new(Opcode::LdcR8, Operand::Float64(2.5)),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::F64));
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::ConstInt { ty: MirType::F64, value } if *value == 2.5f64.to_bits() as i64
        )));
    }

    #[test]
    fn lowers_double_to_int_conversion() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcR8, Operand::Float64(42.9)),
                Instruction::simple(Opcode::ConvI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::I32));
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::Convert {
                kind: ConvKind::Float64ToInt,
                ..
            }
        )));
    }

    /// `conv.i8` from a float is a CONVERSION, not a widen of the operand's low word.
    ///
    /// The narrowing and widening kinds are register-width bit operations: they say nothing about
    /// their operand's type, so handed a float they read its IEEE encoding. `(long)3.0` answered
    /// the low 32 bits of `0x4008000000000000` -- that is, ZERO -- and `(long)3.0f` answered
    /// 1077936128, the whole float encoding sign-extended.
    #[test]
    fn lowers_a_double_to_long_conversion_rather_than_widening_its_encoding() {
        for (load, kind) in [
            (
                Instruction::new(Opcode::LdcR8, Operand::Float64(3.0)),
                ConvKind::Float64ToLong,
            ),
            (
                Instruction::new(Opcode::LdcR4, Operand::Float32(3.0)),
                ConvKind::Float32ToLong,
            ),
        ] {
            let body = MethodBodyImage {
                max_stack: 1,
                init_locals: false,
                local_var_sig: None,
                code: vec![
                    load,
                    Instruction::simple(Opcode::ConvI8),
                    Instruction::simple(Opcode::Ret),
                ]
                .into_boxed_slice(),
                handlers: Vec::new().into_boxed_slice(),
            };
            let func = lower_method(&body).unwrap();
            assert!(lamella_ir::verify(&func).is_ok());
            assert_eq!(func.ret, Some(MirType::I64));
            let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
            assert!(
                insts
                    .iter()
                    .any(|(_, i)| matches!(i, Inst::Convert { kind: k, .. } if *k == kind)),
                "a float source converts to int64 via {kind:?}"
            );
            assert!(
                !insts.iter().any(|(_, i)| matches!(i, Inst::Widen { .. })),
                "and is NOT sign-extended as though it were already an integer"
            );
        }
    }

    /// A sub-word narrowing from a float converts first and narrows second (III.3.27), so the bits
    /// the narrow reads are the value's and not the encoding's: `(byte)255.9` is 255, not 205, the
    /// low byte of `0x406FFCCCCCCCCCCD`.
    ///
    /// The conversion is to a saturated `int32`, and the narrow then keeps its low bits, so
    /// `(byte)1e10` is 255 and `(short)70000.5` is 4464 (see [`ConvKind`]). No `int64` and no
    /// truncation of one is in the way: through an `int64`, `(short)3e9` wrapped to 24064.
    #[test]
    fn a_narrowing_conversion_from_a_float_saturates_to_int_before_it_narrows() {
        let sources = [
            (Instruction::new(Opcode::LdcR8, Operand::Float64(255.9)), ConvKind::Float64ToInt),
            (Instruction::new(Opcode::LdcR4, Operand::Float32(255.9)), ConvKind::Float32ToInt),
        ];
        for (load, first) in sources {
            for (opcode, narrow) in [
                (Opcode::ConvU1, ConvKind::ZeroExtend8),
                (Opcode::ConvI1, ConvKind::SignExtend8),
                (Opcode::ConvU2, ConvKind::ZeroExtend16),
                (Opcode::ConvI2, ConvKind::SignExtend16),
            ] {
                let body = MethodBodyImage {
                    max_stack: 1,
                    init_locals: false,
                    local_var_sig: None,
                    code: vec![load.clone(), Instruction::simple(opcode), Instruction::simple(Opcode::Ret)]
                        .into_boxed_slice(),
                    handlers: Vec::new().into_boxed_slice(),
                };
                let func = lower_method(&body).unwrap();
                assert!(lamella_ir::verify(&func).is_ok());
                assert_eq!(func.ret, Some(MirType::I32));
                let kinds: Vec<ConvKind> = func
                    .blocks
                    .iter()
                    .flat_map(|b| &b.insts)
                    .filter_map(|(_, i)| match i {
                        Inst::Convert { kind, .. } => Some(*kind),
                        _ => None,
                    })
                    .collect();
                assert_eq!(kinds, vec![first, narrow], "{opcode:?} from {first:?} converts to an int before narrowing it");
                assert!(
                    !func
                        .blocks
                        .iter()
                        .flat_map(|b| &b.insts)
                        .any(|(_, i)| matches!(i, Inst::Truncate { .. })),
                    "{opcode:?} from {first:?} goes through no int64"
                );
            }
        }
    }

    #[test]
    fn address_taken_primitive_local_is_memory_backed() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcR8, Operand::Float64(42.0)),
                Instruction::new(Opcode::StlocS, Operand::Variable(0)),
                Instruction::new(Opcode::LdlocS, Operand::Variable(0)),
                Instruction::new(Opcode::StlocS, Operand::Variable(0)),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::simple(Opcode::ConvI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[], &[MirType::F64], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::I32));
        assert!(
            func.value_types
                .iter()
                .any(|t| matches!(t, MirType::ValueType { size: 8, .. }))
        );
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(i, Inst::InitStruct)));
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldStore { offset: 0, .. }))
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldLoad { offset: 0, .. }))
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldAddr { offset: 0, .. }))
        );
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::Convert {
                kind: ConvKind::RefToInt,
                ..
            }
        )));
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn ldind_r8_loads_a_double() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcR8, Operand::Float64(21.0)),
                Instruction::new(Opcode::StlocS, Operand::Variable(0)),
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::simple(Opcode::LdindR8),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[], &[MirType::F64], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::F64));
        let load = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(r, i)| match i {
                Inst::Load { width: 8, .. } => Some(*r),
                _ => None,
            })
            .expect("ldind.r8 lowers to an 8-byte Load");
        assert_eq!(func.value_types[load.index()], MirType::F64);
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn address_taken_primitive_arg_is_memory_backed() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4S, Operand::Int8(40)),
                Instruction::new(Opcode::StargS, Operand::Variable(0)),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::LdargaS, Operand::Variable(0)),
                Instruction::simple(Opcode::LdindI4),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[MirType::I32], &[], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::I32));
        assert!(
            func.value_types
                .iter()
                .any(|t| matches!(t, MirType::ValueType { size: 4, .. }))
        );
        let arg0 = func.blocks[0].params[0];
        assert!(
            func.blocks[0]
                .insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::InitStruct))
        );
        assert!(func.blocks[0].insts.iter().any(
            |(_, i)| matches!(i, Inst::FieldStore { offset: 0, value, .. } if *value == arg0)
        ));
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldLoad { offset: 0, .. }))
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldAddr { offset: 0, .. }))
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::Load { width: 4, .. }))
        );
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn written_back_primitive_arg_is_backed_without_taking_its_address() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4S, Operand::Int8(40)),
                Instruction::new(Opcode::StargS, Operand::Variable(0)),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[MirType::I32], &[], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let arg0 = func.blocks[0].params[0];
        assert!(
            func.value_types
                .iter()
                .any(|t| matches!(t, MirType::ValueType { size: 4, .. }))
        );
        assert!(
            func.blocks[0]
                .insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::InitStruct))
        );
        assert!(func.blocks[0].insts.iter().any(
            |(_, i)| matches!(i, Inst::FieldStore { offset: 0, value, .. } if *value == arg0)
        ));
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldLoad { offset: 0, .. }))
        );
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn written_reference_arg_is_promoted_to_a_threaded_local() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg1),
                Instruction::new(Opcode::StargS, Operand::Variable(0)),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body,
            &NoCalls,
            &[MirType::ObjectRef, MirType::ObjectRef],
            &[],
            Returns::FromBody,
            Narrowing::default(),
        )
        .unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(
            !insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldStore { .. } | Inst::FieldLoad { .. }))
        );
        let b_param = func.blocks[0].params[1];
        assert!(matches!(
            func.blocks[0].terminator,
            Some(Terminator::Return(Some(v))) if v == b_param
        ));
        assert!(
            func.value_types
                .iter()
                .filter(|t| matches!(t, MirType::ObjectRef))
                .count()
                >= 2
        );
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn written_reference_arg_threads_the_joined_value_through_a_merge() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg2),
                Instruction::new(Opcode::BrfalseS, Operand::Target(4)),
                Instruction::simple(Opcode::Ldarg1),
                Instruction::new(Opcode::StargS, Operand::Variable(0)),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body,
            &NoCalls,
            &[MirType::ObjectRef, MirType::ObjectRef, MirType::I32],
            &[],
            Returns::FromBody,
            Narrowing::default(),
        )
        .unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let ret_block = func
            .blocks
            .iter()
            .find(|b| matches!(b.terminator, Some(Terminator::Return(Some(_)))))
            .expect("a returning block");
        let Some(Terminator::Return(Some(ret))) = ret_block.terminator else {
            unreachable!()
        };
        assert!(
            ret_block.params.contains(&ret),
            "the return must read a threaded merge parameter, got {ret:?} params {:?}",
            ret_block.params
        );
        assert!(
            !func.blocks[0].params.contains(&ret),
            "the merged value must be a fresh merge parameter, not an incoming argument"
        );
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    /// `starg` PUTS ITS VALUE INTO THE ARGUMENT's SLOT, AND EACH LATER `ldarg` READS IT THERE (ECMA-335 6th ed III.3.61), a structure as every other
    /// value: `static int? Next(int? x) { x++; return x; }`.
    #[test]
    fn a_structure_that_is_assigned_to_a_parameter_is_read_back() {
        let pair = MirType::ValueType {
            handle: lamella_ir::TypeHandle(1),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg1),
                Instruction::new(Opcode::StargS, Operand::Variable(0)),
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[pair, pair], &[], Returns::FromBody, Narrowing::default())
            .expect("a parameter of a structure type can be assigned");
        assert_eq!(lamella_ir::verify(&func), Ok(()));
        assert_eq!(func.ret, Some(pair));
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        let stores: Vec<_> = insts
            .iter()
            .filter_map(|(_, inst)| match inst {
                Inst::FieldStore { base, offset: 0, value } => Some((*base, *value)),
                _ => None,
            })
            .collect();
        let [(cell, first), (again, second)] = stores[..] else {
            panic!("one store of what came in, and one of what is assigned: {stores:?}")
        };
        let params = &func.blocks[0].params;
        assert_eq!((again, first, second), (cell, params[0], params[1]));
        assert!(insts.iter().any(|(_, inst)| matches!(inst, Inst::FieldLoad { base, offset: 0 } if *base == cell)));
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn ldarga_of_a_double_argument_backs_an_f64_cell() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdargaS, Operand::Variable(0)),
                Instruction::simple(Opcode::LdindR8),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[MirType::F64], &[], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::F64));
        assert!(
            func.value_types
                .iter()
                .any(|t| matches!(t, MirType::ValueType { size: 8, .. }))
        );
        let arg0 = func.blocks[0].params[0];
        assert!(func.blocks[0].insts.iter().any(
            |(_, i)| matches!(i, Inst::FieldStore { offset: 0, value, .. } if *value == arg0)
        ));
        let load = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(r, i)| match i {
                Inst::Load { width: 8, .. } => Some(*r),
                _ => None,
            })
            .expect("ldind.r8 lowers to an 8-byte Load");
        assert_eq!(func.value_types[load.index()], MirType::F64);
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn constant_localloc_lowers_to_a_zeroed_frame_cell() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcI4S, Operand::Int8(16)),
                Instruction::simple(Opcode::ConvU),
                Instruction::simple(Opcode::Localloc),
                Instruction::new(Opcode::LdcI4S, Operand::Int8(4)),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::LdindI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &NoCalls, &[], &[], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert_eq!(func.ret, Some(MirType::I32));
        assert!(
            func.value_types
                .iter()
                .any(|t| matches!(t, MirType::ValueType { size: 23, .. }))
        );
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(i, Inst::InitStruct)));
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldAddr { offset: 0, .. }))
        );
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::Convert {
                kind: ConvKind::RefToInt,
                ..
            }
        )));
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn runtime_sized_localloc_returns_a_native_pointer() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::simple(Opcode::ConvU),
                Instruction::simple(Opcode::Localloc),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body, &NoCalls, &[MirType::I32], &[], Returns::FromBody, Narrowing::default(),
        ).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(func.uses_local_memory());
        assert_eq!(func.ret, Some(MirType::NativeInt));
    }

    #[test]
    fn lowers_float_to_int_conversion() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdcR4, Operand::Float32(2.5)),
                Instruction::simple(Opcode::ConvI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::ConstInt {
                ty: MirType::F32,
                ..
            }
        )));
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::Convert {
                kind: ConvKind::Float32ToInt,
                ..
            }
        )));
        assert_eq!(func.ret, Some(MirType::I32));
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn lowers_int_to_float_conversion() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::LdcI45),
                Instruction::simple(Opcode::ConvR4),
                Instruction::simple(Opcode::ConvI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let func = lower_method(&body).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::Convert {
                kind: ConvKind::IntToFloat32,
                ..
            }
        )));
        assert!(insts.iter().any(|(_, i)| matches!(
            i,
            Inst::Convert {
                kind: ConvKind::Float32ToInt,
                ..
            }
        )));
        assert_eq!(func.ret, Some(MirType::I32));
        #[cfg(feature = "arm32")]
        #[cfg(feature = "arm32")]
        assert!(crate::arm32::lower(&func).is_ok());
    }

    #[test]
    fn rejects_a_body_with_no_return() {
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: vec![Instruction::simple(Opcode::Nop)].into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        assert!(lower_method(&body).is_err());
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn ldc_add_ret_lowers_through_to_arm32() {
        let func = lower_method(&forty_plus_two()).unwrap();
        let bytes = crate::arm32::lower(&func).unwrap();
        assert_eq!(&bytes[bytes.len() - 2..], &[0x70, 0x47]);
    }

    /// A managed pointer assigned into a local the metadata DECLARES `T*` becomes a `NativeInt`,
    /// which is the moment the collector stops tracking that word. `NativeInt` and not `ManagedPtr`
    /// because the device heap is MARK-COMPACT: a word it accepts as a root is REWRITTEN to the
    /// object's new address, so an unmanaged pointer that happened to fall in the heap range would
    /// be silently corrupted rather than merely retained.
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    #[test]
    fn a_byref_assigned_to_a_pointer_local_stops_being_gc_tracked() {
        use lamella_token::Token;
        struct FieldAt0;
        impl CallResolver for FieldAt0 {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                None
            }
            fn field_offset(&self, _: &Operand) -> Option<u32> {
                Some(0)
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldarg0),
                Instruction::new(Opcode::Ldflda, Operand::Token(lamella_token::Token::new(0x04, 1))),
                Instruction::new(Opcode::StlocS, Operand::Variable(0)),
                Instruction::new(Opcode::LdlocS, Operand::Variable(0)),
                Instruction::simple(Opcode::LdindI4),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(
            &body,
            &FieldAt0,
            &[MirType::ObjectRef],
            &[MirType::NativeInt],
            Returns::FromBody,
            Narrowing::default(),
        )
        .unwrap();
        assert!(lamella_ir::verify(&func).is_ok(), "the pointer local must type-check");
        assert!(
            func.blocks.iter().flat_map(|b| &b.insts).any(|(id, i)| matches!(
                i,
                Inst::Convert { kind: ConvKind::ToNativeInt, .. }
            ) && func.value_types[id.index()] == MirType::NativeInt),
            "a byref stored into a `T*` local must be retyped to NativeInt"
        );
        let loaded_through = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(_, i)| match i {
                Inst::Load { address, .. } => Some(*address),
                _ => None,
            })
            .expect("ldind.i4 lowers to a Load");
        assert_eq!(
            func.value_types[loaded_through.index()],
            MirType::NativeInt,
            "the load must read through the untracked pointer, not the managed one"
        );
    }

    /// `p == null` on a pointer: `ldnull` pushes a REFERENCE and the pointer is a native int, and a
    /// `Compare` needs its operands to agree. Both are one word, so the comparison is on the bits.
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    #[test]
    fn a_pointer_compares_against_ldnull() {
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::simple(Opcode::Ldnull),
                Instruction::new(Opcode::StlocS, Operand::Variable(0)),
                Instruction::new(Opcode::LdlocS, Operand::Variable(0)),
                Instruction::simple(Opcode::Ldnull),
                Instruction::simple(Opcode::Ceq),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) =
            lower_method_typed(&body, &NoCalls, &[], &[MirType::NativeInt], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            func.blocks.iter().flat_map(|b| &b.insts).any(|(_, i)| matches!(
                i,
                Inst::ConstInt { ty: MirType::NativeInt, value: 0 }
            )),
            "the null pointer is a native zero"
        );
    }

    /// A `constrained. T` + `callvirt` on a value type that does NOT provide the method: the
    /// receiver is a byref, and ECMA-335 III.2.1 dereferences it, BOXES the value, and dispatches
    /// on the boxed object -- the same object the front end builds when it spells the call
    /// `ldloc; box; callvirt` instead.
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    #[test]
    fn constrained_callvirt_on_an_inherited_method_boxes_the_receiver() {
        use lamella_token::Token;
        struct Inherited;
        impl CallResolver for Inherited {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(MirType::ObjectRef),
                    has_this: true,
                    target: CallTarget::Internal(3),
                })
            }
            fn boxed_layout(&self, _: &Operand) -> Option<ReferenceLayout> {
                Some(ReferenceLayout {
                    handle: lamella_ir::TypeHandle(9),
                    size: 4,
                    reference_offsets: Vec::new(),
                })
            }
            fn virtual_slot(&self, _: &Operand) -> Option<usize> {
                Some(2)
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Constrained, Operand::Token(Token::new(0x02, 4))),
                Instruction::new(Opcode::Callvirt, Operand::Token(lamella_token::Token::new(0x0A, 2))),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &Inherited, &[], &[MirType::I32], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::Alloc { payload_size: 4, .. })),
            "an inherited target must box the byref's value"
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::FieldStore { offset: 0, .. }))
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::CallVirtual { slot: 2, .. })),
            "the boxed object dispatches through the vtable, not a direct call"
        );
    }

    /// The other half of III.2.1: where the value type ITSELF provides the method, the byref IS
    /// the receiver -- a direct call, and no allocation at all.
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    #[test]
    fn constrained_callvirt_on_a_declared_method_calls_direct_without_boxing() {
        use lamella_token::Token;
        struct Declared;
        impl CallResolver for Declared {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(MirType::ObjectRef),
                    has_this: true,
                    target: CallTarget::Internal(3),
                })
            }
            fn constrained_call(&self, _: &Operand, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(MirType::ObjectRef),
                    has_this: true,
                    target: CallTarget::Internal(11),
                })
            }
            fn boxed_layout(&self, _: &Operand) -> Option<ReferenceLayout> {
                Some(ReferenceLayout {
                    handle: lamella_ir::TypeHandle(9),
                    size: 4,
                    reference_offsets: Vec::new(),
                })
            }
            fn virtual_slot(&self, _: &Operand) -> Option<usize> {
                Some(2)
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Constrained, Operand::Token(Token::new(0x02, 4))),
                Instruction::new(Opcode::Callvirt, Operand::Token(lamella_token::Token::new(0x0A, 2))),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let (func, _) = lower_method_typed(&body, &Declared, &[], &[MirType::I32], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        assert!(
            !insts.iter().any(|(_, i)| matches!(i, Inst::Alloc { .. })),
            "a method the type declares needs no box"
        );
        assert!(
            insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::Call { callee: 11, .. })),
            "the constrained type's own implementation is what gets called"
        );
        assert!(
            !insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::CallVirtual { .. })),
            "a devirtualized constrained call must not also dispatch virtually"
        );
    }

    /// The initializer precedes a constrained call when this mock selects the value type's own
    /// method. Its other case selects an inherited method, which uses the boxing path described
    /// by ECMA-335 4th ed III.2.1. The mock does not model boxed dispatch to an own implementation.
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    #[test]
    fn a_constrained_call_runs_the_value_types_initializer_only_where_it_calls_the_types_own_method() {
        use lamella_token::Token;
        struct Precise {
            direct: bool,
        }
        impl CallResolver for Precise {
            fn resolve(&self, _: &Operand) -> Option<CallInfo> {
                Some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(MirType::I32),
                    has_this: true,
                    target: CallTarget::Internal(3),
                })
            }
            fn constrained_call(&self, _: &Operand, _: &Operand) -> Option<CallInfo> {
                self.direct.then_some(CallInfo {
                    args: 1,
                    has_result: true,
                    result_type: Some(MirType::I32),
                    has_this: true,
                    target: CallTarget::Internal(11),
                })
            }
            fn boxed_layout(&self, _: &Operand) -> Option<ReferenceLayout> {
                Some(ReferenceLayout {
                    handle: lamella_ir::TypeHandle(9),
                    size: 4,
                    reference_offsets: Vec::new(),
                })
            }
            fn virtual_slot(&self, _: &Operand) -> Option<usize> {
                Some(1)
            }
            fn type_init_thunk(&self, _: &Operand, trigger: InitTrigger) -> Option<TypeInitThunk> {
                (trigger == InitTrigger::ValueTypeCall).then_some(TypeInitThunk::Local(77))
            }
        }
        let body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: vec![
                Instruction::new(Opcode::LdlocaS, Operand::Variable(0)),
                Instruction::new(Opcode::Constrained, Operand::Token(Token::new(0x02, 4))),
                Instruction::new(Opcode::Callvirt, Operand::Token(Token::new(0x0A, 2))),
                Instruction::simple(Opcode::Ret),
            ]
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        for direct in [false, true] {
            let (func, _) = lower_method_typed(
                &body,
                &Precise { direct },
                &[],
                &[MirType::I32],
                Returns::FromBody,
                Narrowing::default(),
            )
            .unwrap();
            let callees: Vec<u32> = func
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .filter_map(|(_, inst)| match inst {
                    Inst::Call { callee, .. } => Some(*callee),
                    _ => None,
                })
                .collect();
            if direct {
                assert_eq!(callees, [77, 11], "the type's own method: its initializer, then the call");
            } else {
                assert!(!callees.contains(&77), "a boxed call runs no initializer: {callees:?}");
            }
        }
    }

    /// A catch handler whose body is `stloc.0` then the given instruction stream, wrapped in a try
    /// that throws -- the shape every binding-classification test below varies.
    fn binding_handler(after_store: Vec<Instruction>) -> MethodBodyImage {
        let mut code = vec![
            Instruction::new(Opcode::Newobj, Operand::Token(lamella_token::Token::new(0x0A, 1))),
            Instruction::simple(Opcode::Throw),
            Instruction::new(Opcode::Stloc, Operand::Variable(0)),
        ];
        let handler_len = 1 + after_store.len() as u32;
        code.extend(after_store);
        code.push(Instruction::new(Opcode::LdcI4, Operand::Int32(7)));
        code.push(Instruction::simple(Opcode::Ret));
        MethodBodyImage {
            max_stack: 4,
            init_locals: false,
            local_var_sig: None,
            code: code.into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                handler_range: lamella_cil::InstructionRange {
                    start: 2,
                    end: 2 + handler_len,
                },
                kind: EhKind::Catch(lamella_token::Token::new(0x01, 1)),
            }]
            .into_boxed_slice(),
        }
    }

    /// A resolver that names an exception type, reports a callee of the given arity, and supplies a
    /// binding layout -- enough to drive the materialization end to end.
    struct CatchBindingResolver {
        /// The arity the `call`/`callvirt` resolver reports, RECEIVER INCLUDED.
        args: usize,
        /// Whether a binding layout is available, so the tag-keeping default can be tested too.
        layout: bool,
    }

    impl CallResolver for CatchBindingResolver {
        fn resolve(&self, _operand: &Operand) -> Option<CallInfo> {
            Some(CallInfo {
                args: self.args,
                has_result: true,
                result_type: Some(MirType::ObjectRef),
                has_this: true,
                target: CallTarget::Internal(9),
            })
        }
        fn exception_tag(&self, _operand: &Operand) -> Option<u32> {
            Some(0xABCD_1234)
        }
        fn is_catch_all_type(&self, _operand: &Operand) -> bool {
            true
        }
        fn catch_binding_layout(&self, _operand: &Operand) -> Option<ReferenceLayout> {
            self.layout.then(|| ReferenceLayout {
                handle: TypeHandle(0x0200_0009),
                size: 8,
                reference_offsets: alloc::vec![0, 4],
            })
        }
        fn virtual_slot(&self, _operand: &Operand) -> Option<usize> {
            Some(3)
        }
        fn builtin_exception_tag(&self, _: &str, _: &str) -> Option<u32> {
            Some(0x00C0_FFEE)
        }
    }

    /// [`CatchBindingResolver`] with an exception's message laid at the given offset, so a materialized
    /// binding also stores the message the throw put in flight into its cell.
    struct CatchBindingWithMessage(CatchBindingResolver, u32);

    impl CallResolver for CatchBindingWithMessage {
        fn resolve(&self, operand: &Operand) -> Option<CallInfo> {
            self.0.resolve(operand)
        }
        fn exception_tag(&self, operand: &Operand) -> Option<u32> {
            self.0.exception_tag(operand)
        }
        fn is_catch_all_type(&self, operand: &Operand) -> bool {
            self.0.is_catch_all_type(operand)
        }
        fn catch_binding_layout(&self, operand: &Operand) -> Option<ReferenceLayout> {
            self.0.catch_binding_layout(operand)
        }
        fn virtual_slot(&self, operand: &Operand) -> Option<usize> {
            self.0.virtual_slot(operand)
        }
        fn builtin_exception_tag(&self, namespace: &str, name: &str) -> Option<u32> {
            self.0.builtin_exception_tag(namespace, name)
        }
        fn exception_message_offset(&self) -> Option<u32> {
            Some(self.1)
        }
    }

    /// Whether a lowered body carries the two instructions a materialization is made of.
    fn is_materialized(func: &Function) -> bool {
        let insts: Vec<_> = func.blocks.iter().flat_map(|b| &b.insts).collect();
        insts.iter().any(|(_, i)| matches!(i, Inst::InitStruct))
            && insts
                .iter()
                .any(|(_, i)| matches!(i, Inst::TypeDescAddr { .. }))
    }

    #[test]
    fn a_catch_binding_that_is_never_read_stays_a_tag() {
        let body = binding_handler(vec![Instruction::new(Opcode::Leave, Operand::Target(4))]);
        let resolver = CatchBindingResolver {
            args: 1,
            layout: true,
        };
        let (func, _) =
            lower_method_typed(&body, &resolver, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            !is_materialized(&func),
            "an unread binding must lower exactly as it did before the object model"
        );
    }

    #[test]
    fn a_catch_binding_read_by_a_nullary_call_is_materialized() {
        let body = binding_handler(vec![
            Instruction::new(Opcode::Ldloc, Operand::Variable(0)),
            Instruction::new(Opcode::Callvirt, Operand::Token(lamella_token::Token::new(0x0A, 2))),
            Instruction::simple(Opcode::Pop),
            Instruction::new(Opcode::Leave, Operand::Target(6)),
        ]);
        let resolver = CatchBindingResolver {
            args: 1,
            layout: true,
        };
        let (func, _) =
            lower_method_typed(&body, &resolver, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            is_materialized(&func),
            "a read binding needs an object: a tag cannot answer a member access"
        );
        let cell = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(v, i)| matches!(i, Inst::InitStruct).then_some(*v))
            .expect("the frame cell is defined");
        let payload = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(v, i)| match i {
                Inst::FieldAddr { base, offset: 4 } if *base == cell => Some(*v),
                _ => None,
            })
            .expect("the payload address is taken at offset 4, past the header word");
        assert!(
            func.blocks.iter().flat_map(|b| &b.insts).any(
                |(_, i)| matches!(i, Inst::CallVirtual { args, .. } if args.first() == Some(&payload))
            ),
            "the receiver must be the materialized payload pointer"
        );
    }

    #[test]
    fn a_catch_binding_that_holds_the_message_traces_that_word_and_not_its_header() {
        let body = binding_handler(vec![
            Instruction::new(Opcode::Ldloc, Operand::Variable(0)),
            Instruction::new(Opcode::Callvirt, Operand::Token(lamella_token::Token::new(0x0A, 2))),
            Instruction::simple(Opcode::Pop),
            Instruction::new(Opcode::Leave, Operand::Target(6)),
        ]);
        let resolver = CatchBindingWithMessage(
            CatchBindingResolver {
                args: 1,
                layout: true,
            },
            4,
        );
        let (func, _) =
            lower_method_typed(&body, &resolver, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        let cell = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|(v, i)| matches!(i, Inst::InitStruct).then_some(*v))
            .expect("the frame cell is defined");
        assert!(
            func.blocks.iter().flat_map(|b| &b.insts).any(|(_, i)| matches!(
                i,
                Inst::FieldStore { base, offset: 8, .. } if *base == cell
            )),
            "the message lands in the cell, past the header word"
        );
        match func.value_types[cell.0 as usize] {
            MirType::ValueType { refs, .. } => assert_eq!(
                refs,
                lamella_ir::RefWords::at_word(2),
                "the cell traces the word that holds the message, and only that word"
            ),
            other => panic!("the cell is a value-type slot, got {other:?}"),
        }
    }

    #[test]
    fn a_catch_binding_passed_as_a_call_argument_is_refused() {
        let body = binding_handler(vec![
            Instruction::new(Opcode::Ldloc, Operand::Variable(0)),
            Instruction::new(Opcode::Call, Operand::Token(lamella_token::Token::new(0x0A, 3))),
            Instruction::new(Opcode::Leave, Operand::Target(6)),
        ]);
        let escaping = CatchBindingResolver {
            args: 2,
            layout: true,
        };
        assert_eq!(
            lower_method_typed(&body, &escaping, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default()).err(),
            Some(CilError::ExceptionBindingEscapes),
            "an escaping binding is refused at compile time, not compiled to a dangling pointer"
        );
        let receiver_only = CatchBindingResolver {
            args: 1,
            layout: true,
        };
        assert!(
            lower_method_typed(&body, &receiver_only, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default()).is_ok(),
            "the refusal must come from the arity, not from the instruction pair"
        );
    }

    #[test]
    fn taking_the_address_of_a_catch_binding_is_refused() {
        let body = binding_handler(vec![
            Instruction::new(Opcode::Ldloca, Operand::Variable(0)),
            Instruction::simple(Opcode::Pop),
            Instruction::new(Opcode::Leave, Operand::Target(6)),
        ]);
        let resolver = CatchBindingResolver {
            args: 1,
            layout: true,
        };
        assert_eq!(
            lower_method_typed(&body, &resolver, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default()).err(),
            Some(CilError::ExceptionBindingEscapes),
        );
    }

    /// A method that throws in a `try`, with `handler` as the whole of its `catch` handler and `after` behind it. The handler's `leave`
    /// goes to the first instruction of `after`, which is at `2 + handler.len()`.
    fn caught(handler: Vec<Instruction>, after: Vec<Instruction>) -> MethodBodyImage {
        let mut code = vec![
            Instruction::new(Opcode::Newobj, Operand::Token(lamella_token::Token::new(0x0A, 1))),
            Instruction::simple(Opcode::Throw),
        ];
        let end = 2 + handler.len() as u32;
        code.extend(handler);
        code.extend(after);
        code.push(Instruction::new(Opcode::LdcI4, Operand::Int32(7)));
        code.push(Instruction::simple(Opcode::Ret));
        MethodBodyImage {
            max_stack: 4,
            init_locals: false,
            local_var_sig: None,
            code: code.into_boxed_slice(),
            handlers: vec![EhClause {
                try_range: lamella_cil::InstructionRange { start: 0, end: 2 },
                handler_range: lamella_cil::InstructionRange { start: 2, end },
                kind: EhKind::Catch(lamella_token::Token::new(0x01, 1)),
            }]
            .into_boxed_slice(),
        }
    }

    /// `body` lowered with one local of a class, by a resolver whose callees take their receiver alone.
    fn lowered_handler(body: &MethodBodyImage) -> Result<Function, CilError> {
        let resolver = CatchBindingResolver { args: 1, layout: true };
        lower_method_typed(body, &resolver, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default()).map(|(func, _)| func)
    }

    fn call_on_the_receiver() -> Instruction {
        Instruction::new(Opcode::Callvirt, Operand::Token(lamella_token::Token::new(0x0A, 2)))
    }

    /// A HANDLER CAN USE ITS EXCEPTION WHERE IT FINDS IT, ON THE STACK (ECMA-335 6th ed I.12.4.2.5). C#'s compiler writes
    /// `catch (Exception e) { return e.Message; }` so when it optimizes: a variable that is used once has no store. The use needs the
    /// object, as one behind a store does.
    #[test]
    fn a_handler_that_uses_its_exception_from_the_stack_has_an_object() {
        let leave = |target| Instruction::new(Opcode::Leave, Operand::Target(target));
        for (what, handler) in [
            ("a call", vec![call_on_the_receiver(), Instruction::simple(Opcode::Pop), leave(5)]),
            ("a call behind a nop", vec![Instruction::simple(Opcode::Nop), call_on_the_receiver(), Instruction::simple(Opcode::Pop), leave(6)]),
        ] {
            let func = lowered_handler(&caught(handler, Vec::new())).unwrap_or_else(|error| panic!("{what}: {error:?}"));
            assert!(lamella_ir::verify(&func).is_ok(), "{what}");
            assert!(is_materialized(&func), "{what}");
            let insts = || func.blocks.iter().flat_map(|block| &block.insts);
            let cell = insts().find_map(|(value, inst)| matches!(inst, Inst::InitStruct).then_some(*value)).expect("the object has a place");
            let object = insts().find_map(|(value, inst)| match inst {
                Inst::FieldAddr { base, offset: 4 } if *base == cell => Some(*value),
                _ => None,
            });
            assert!(
                insts().any(|(_, inst)| matches!(inst, Inst::CallVirtual { args, .. } if args.first() == object.as_ref())),
                "{what}: the method is called on the object"
            );
        }
        let test = vec![
            Instruction::simple(Opcode::Ldnull),
            Instruction::simple(Opcode::CgtUn),
            Instruction::simple(Opcode::Pop),
            leave(6),
        ];
        assert!(lowered_handler(&caught(test, Vec::new())).is_ok(), "a comparison with null keeps nothing");
    }

    /// WHAT DROPS THE EXCEPTION, OR THROWS IT AGAIN AS IT IS, NEEDS NO OBJECT.
    #[test]
    fn a_handler_that_drops_its_exception_or_throws_it_keeps_the_tag() {
        let leave = Instruction::new(Opcode::Leave, Operand::Target(4));
        for (what, handler) in [
            ("dropped", vec![Instruction::simple(Opcode::Pop), leave]),
            ("thrown", vec![Instruction::simple(Opcode::Throw)]),
            ("thrown again", vec![Instruction::simple(Opcode::Pop), Instruction::simple(Opcode::Rethrow)]),
        ] {
            let func = lowered_handler(&caught(handler, Vec::new())).unwrap_or_else(|error| panic!("{what}: {error:?}"));
            assert!(!is_materialized(&func), "{what}");
        }
    }

    /// WHAT COULD KEEP THE EXCEPTION IS REFUSED FROM THE STACK AS IT IS FROM A VARIABLE: a store to a static field, a type test, a second copy, and anything
    /// that is pushed above it, because the exception is an argument then.
    #[test]
    fn a_handler_that_hands_its_exception_on_from_the_stack_is_refused() {
        let token = |table, row| Operand::Token(lamella_token::Token::new(table, row));
        for (what, first) in [
            ("a static field", Instruction::new(Opcode::Stsfld, token(0x04, 1))),
            ("a type test", Instruction::new(Opcode::Isinst, token(0x01, 1))),
            ("a second copy", Instruction::simple(Opcode::Dup)),
            ("a constructor", Instruction::new(Opcode::Newobj, token(0x0A, 1))),
            ("another argument", Instruction::new(Opcode::LdcI4, Operand::Int32(1))),
        ] {
            let handler = vec![first, Instruction::simple(Opcode::Pop), Instruction::new(Opcode::Leave, Operand::Target(5))];
            assert_eq!(lowered_handler(&caught(handler, Vec::new())).err(), Some(CilError::ExceptionBindingEscapes), "{what}");
        }
    }

    /// A VARIABLE THAT OUTLIVES THE HANDLER IS READ BEHIND IT. `catch (Exception e) { saved = e; }` has one variable for both when C#'s compiler optimizes, so
    /// the handler itself reads nothing. A use of the object there is refused. A test for null is answered, and what another store put there is
    /// another value.
    #[test]
    fn a_caught_exception_that_is_used_behind_its_handler_is_refused() {
        let load = || Instruction::new(Opcode::Ldloc, Operand::Variable(0));
        let store = || Instruction::new(Opcode::Stloc, Operand::Variable(0));
        let handler = || vec![store(), Instruction::new(Opcode::Leave, Operand::Target(4))];
        let used = vec![load(), call_on_the_receiver(), Instruction::simple(Opcode::Pop)];
        assert_eq!(lowered_handler(&caught(handler(), used)).err(), Some(CilError::ExceptionBindingEscapes), "a call");
        let tested = vec![load(), Instruction::simple(Opcode::Ldnull), Instruction::simple(Opcode::CgtUn), Instruction::simple(Opcode::Pop)];
        assert!(lowered_handler(&caught(handler(), tested)).is_ok(), "a test for null");
        let stored = vec![Instruction::simple(Opcode::Ldnull), store(), load(), call_on_the_receiver(), Instruction::simple(Opcode::Pop)];
        assert!(lowered_handler(&caught(handler(), stored)).is_ok(), "another store");
    }

    #[test]
    fn a_resolver_with_no_binding_layout_keeps_the_tag() {
        let body = binding_handler(vec![
            Instruction::new(Opcode::Ldloc, Operand::Variable(0)),
            Instruction::new(Opcode::Callvirt, Operand::Token(lamella_token::Token::new(0x0A, 2))),
            Instruction::simple(Opcode::Pop),
            Instruction::new(Opcode::Leave, Operand::Target(6)),
        ]);
        let resolver = CatchBindingResolver {
            args: 1,
            layout: false,
        };
        let (func, _) =
            lower_method_typed(&body, &resolver, &[], &[MirType::ObjectRef], Returns::FromBody, Narrowing::default()).unwrap();
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(!is_materialized(&func));
    }
}
