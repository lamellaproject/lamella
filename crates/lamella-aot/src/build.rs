//! The AOT build entry point: compile a CIL assembly to a target's native bytes in one call. This is
//! the library face of the pipeline the `wasm-program`/`deploy-microbit` examples drive -- the
//! website's client-side `lamella_aot_build(cil, target)` exporter (a wasm binding around this) turns
//! a C# assembly into a `.wasm` widget OR a flashable chip image in the browser. No filesystem or
//! `std`: it takes the CIL bytes and returns the output bytes, so it runs inside the compile-only wasm.

#[cfg(any(feature = "arm32", feature = "riscv32"))]
pub(crate) mod worker_stacks;

#[cfg(feature = "wasm")]
use alloc::format;
#[cfg(feature = "wasm")]
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use lamella_ir::{
    BasicBlock, BinOp, BlockId, CmpOp, ConvKind, Function, Inst, MirType, StaticOwner, Terminator,
    TypeHandle, ValueId,
};
use lamella_metadata::tables::table;
use lamella_metadata::{Assembly, SigType, TargetLayout};
#[cfg(any(feature = "arm32", feature = "riscv32"))]
use lamella_metadata::ToldApart;
use lamella_token::Token;

#[cfg(feature = "arm32")]
use crate::arm32;
use crate::cil;
pub use crate::BuildKind;
use crate::resolver::{ELEMENT_KIND_REFERENCE, MetadataResolver};
#[cfg(feature = "riscv32")]
use crate::riscv32;
#[cfg(feature = "wasm")]
use crate::wasm;

#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
mod array_conversions;
#[cfg(any(feature = "arm32", feature = "riscv32"))]
mod caught_exception;
mod delegates;
mod entry_arguments;
#[cfg(any(feature = "arm32", feature = "riscv32"))]
mod gc;
#[cfg(feature = "linked")]
mod generic_share;
#[cfg(any(feature = "arm32", feature = "riscv32"))]
pub(crate) mod reflection;
#[cfg(any(feature = "arm32", feature = "riscv32"))]
mod type_names;
#[cfg(any(feature = "arm32", feature = "riscv32"))]
use type_names::{LibraryReferences, TypeNames};
mod value_equals;
mod vector_interfaces;

#[cfg(feature = "linked")]
pub use generic_share::GenericShare;

/// Why an AOT build failed.
#[derive(Debug)]
pub enum BuildError {
    /// The CIL assembly's metadata could not be read.
    Parse,
    /// The assembly demands that its consumer understand something this backend does not implement
    /// -- a required custom modifier (ECMA-335 II.7.1.1) or a `CompilerFeatureRequiredAttribute`.
    ///
    /// **The decision is `lamella_metadata::demands`, not a copy of it here.** That crate is where
    /// signatures and custom attributes are read, so this backend and the interpreter's loader --
    /// which have no code in common -- answer the identical question from the identical lists. A
    /// refusal present in one tier and absent in the other makes the lenient tier the one nobody
    /// tests.
    UnmetDemand(alloc::string::String),
    /// The target string is not one this build supports.
    UnsupportedTarget,
    /// The objects and the runtime-support archive did not link into one image.
    #[cfg(feature = "linked")]
    Link(lamella_linker::LinkError),
    /// An object or archive THIS BUILD JUST PRODUCED could not be read back for the link step. It is
    /// not an input error: the bytes came from `build_object_with_corlib` / `build_library_object` a
    /// moment earlier, so this reports an emitter and a reader disagreeing about the format rather
    /// than anything a caller passed in.
    #[cfg(feature = "linked")]
    ObjectRead(alloc::string::String),
    /// The bus table given for the board the build names is not one the image could serve: it
    /// fails the same check the bake and the interpreter make (`lamella_board_buses::check`), so
    /// it is refused here, by name, rather than linked for a driver to misread.
    #[cfg(feature = "linked")]
    BoardBusTable(lamella_board_buses::Fault),
    /// The image is larger than the flash the board has for it ([`BoardFacts::flash_room`]).
    #[cfg(feature = "linked")]
    FlashRoom {
        /// The bytes the image needs.
        needed: u32,
        /// The bytes of flash the board has for it.
        room: u32,
        /// What the program's generic instantiations take of the image.
        generics: GenericShare,
    },
    /// The statics are larger than the RAM the part has for them. They are the static fields of the
    /// program and its libraries, and the runtime-support archive's own zero-initialized data.
    #[cfg(feature = "linked")]
    StaticsRoom {
        /// The bytes the statics need.
        needed: u32,
        /// The bytes of RAM the part has for them.
        room: u32,
        /// What the program's generic instantiations take of the statics.
        generics: GenericShare,
    },
    /// The program's static fields are larger than the RAM that an image which is built without a link
    /// ([`build_cortex_m`]) has for them on the part.
    #[cfg(feature = "arm32")]
    FlatStaticsRoom {
        /// The bytes the static fields need.
        needed: u32,
        /// The bytes of RAM the part has for them.
        room: u32,
    },
    /// Two libraries of the program each show a type of one full name, by which the link finds its methods. A type that a library
    /// hides has its library's name beside its own there, and two of those do not meet.
    #[cfg(feature = "linked")]
    TwoTypesOfOneName {
        /// The type, with its namespace and the types around it: `Stock.Shelf.Item`.
        name: alloc::string::String,
        /// The first of the two libraries, in the order of the link.
        first: alloc::string::String,
        /// The other.
        second: alloc::string::String,
    },
    /// A static field that holds a reference stands behind more static fields than the collector's record
    /// reaches, so a collection would free or move the object that only the field holds.
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    StaticReferenceUnrecorded {
        /// Where the reference stands, in bytes from the start of its assembly's static fields, or of its
        /// constructed type's.
        at: u32,
    },
    /// The program uses the network that its board's archive brings, and the part has too little RAM left
    /// for it: the network's memory lies between the program's statics and its heap.
    #[cfg(feature = "linked")]
    NetworkMemory {
        /// The bytes the network needs.
        needed: u32,
        /// The bytes left above the program's statics, the program's heap included.
        room: u32,
    },
    /// A function could not be lowered to the WASM target.
    #[cfg(feature = "wasm")]
    LowerWasm(wasm::LowerError),
    /// A function could not be lowered to the ARM32 target.
    #[cfg(feature = "arm32")]
    LowerArm(arm32::LowerError),
    /// A function could not be lowered to the RISC-V (RV32IM) target.
    #[cfg(feature = "riscv32")]
    LowerRiscv(riscv32::LowerError),
    /// The assembly declares no static `Main`, so there is no entry point to build a runnable object
    /// around. (`build_object_riscv` requires one; a library object has no entry -- that path differs.)
    #[cfg(feature = "riscv32")]
    NoEntryPoint,
    /// The entry point reads its argument vector and the build cannot resolve its element type.
    EntryArgumentUnavailable,
    /// The host arguments cannot be represented in the target image.
    InvalidEntryArguments(alloc::string::String),
    /// The program names an assembly the build was never given, so every type and member it declares
    /// resolves to nothing.
    ///
    /// **IT NAMES THE MISSING ASSEMBLY, BECAUSE NOTHING FURTHER DOWN CAN.** Without the supplying
    /// assembly a call into it lowers as a bad operand, and a failure reported that way names no
    /// assembly, no library and no tier -- so someone who factored a helper into a library reads it
    /// as a defect in their own code, or in this compiler, rather than as a reference the build was
    /// not handed.
    ///
    /// The name can only come from here. A caller can refuse a library file that does not exist or
    /// cannot be read, but not one that was simply never mentioned -- only the program's own
    /// `AssemblyRef` table records what it expected to be given.
    UnresolvedAssemblyReference {
        /// Every assembly the program references that the build was not given, in table order.
        missing: alloc::vec::Vec<alloc::string::String>,
        /// Every assembly the build WAS given, in the order the resolver searches them (corlib
        /// first). Named because the useful question is which reference is absent FROM THIS SET,
        /// and a caller that passed the wrong build of the right library sees it here.
        supplied: alloc::vec::Vec<alloc::string::String>,
    },
    /// A method's CIL body could not be lowered to MIR (e.g. an unsupported construct). Reported rather
    /// than silently leaving the method an empty stub, which would miscompile the program -- a stubbed
    /// `Main` returns nothing.
    LowerCil {
        /// The MethodDef row of the method whose body failed to lower.
        rid: u32,
        /// The same method by name, as `Namespace.Type::Method`.
        method: alloc::string::String,
        /// The CIL-lowering error.
        error: cil::CilError,
    },
    /// Emitted code CALLS a `[RuntimeProvided]` seam this build does not synthesize, whose default is
    /// not declared `[IntendedDefault]`, and which is not trapped -- so the call would link (a static
    /// placeholder is exported like any other method) and then answer a constant the caller cannot
    /// tell from a real result. Refused rather than shipped: an unmarked seam is UNDECLARED, not
    /// assumed safe, and a build is entitled to say so. Marking the seam, synthesizing it, or gating
    /// its callers out of the profile all clear it -- silence does not.
    SilentSeamCallEdge {
        /// The calling method's readable name (`Namespace.Type::Method`).
        caller: alloc::string::String,
        /// The seam's readable name.
        seam: alloc::string::String,
        /// How many such edges the build found; the named pair is the first.
        total: usize,
    },
    /// A LIBRARY METHOD COULD NOT BE EMITTED: its body failed verification, the target could not
    /// lower it, or the object could not encode with it in. A bare return in its place would answer
    /// the method's first argument at every call while the build reported success, and a program
    /// build refuses the same method -- so a library build refuses it too, for the reason
    /// [`Self::SilentSeamCallEdge`] is refused: the failure mode is a confident wrong answer. A core
    /// library -- the assembly that defines `System.Object` -- reports such methods instead.
    StubbedLibraryMethod {
        /// The first such method's readable name (`Namespace.Type::Method`).
        method: alloc::string::String,
        /// Why it could not be emitted: the lowering error, as text.
        reason: alloc::string::String,
        /// How many methods the build could not emit; the named one is the first.
        total: usize,
    },
    /// A LIBRARY METHOD'S BODY NEVER BECAME MIR, so the method kept the assembly's placeholder body,
    /// which answers a constant at every call. A program build refuses the same method
    /// ([`Self::LowerCil`]), so a library build refuses it too, as it refuses a method it could not
    /// emit ([`Self::StubbedLibraryMethod`]). A core library -- the assembly that defines
    /// `System.Object` -- reports such methods instead.
    PlaceholderLibraryMethod {
        /// The first such method's readable name (`Namespace.Type::Method`).
        method: alloc::string::String,
        /// Why its body did not lower: the CIL-lowering error, as text.
        reason: alloc::string::String,
        /// How many methods kept a placeholder; the named one is the first.
        total: usize,
    },
    /// THE PROGRAM CAN REACH A LIBRARY METHOD WHOSE BODY THIS BUILD COULD NOT PRODUCE.
    ///
    /// A library is built before any program that uses it, so on the linked tier it emits such a
    /// method as a TRAP under its own symbol instead of refusing the whole library, and the link
    /// decides: the dead-strip removes a trap nothing reaches, and one that survives it is refused
    /// here. A library with one method this build cannot lower therefore still serves every program
    /// that does not reach that method.
    ///
    /// "Reach" is the linker's: a virtual method is reached through the type descriptor of any type
    /// the program allocates, whether or not the program calls it.
    #[cfg(feature = "linked")]
    UnlowerableMethodReached {
        /// The first such method's readable name: `Namespace.Type::Method`, or
        /// `Instantiation::Method` for a monomorphized body.
        method: alloc::string::String,
        /// Why its body could not be produced, as text.
        reason: alloc::string::String,
        /// How many such methods the image would keep; the named one is the first.
        total: usize,
    },
    /// THE PROGRAM CAN REACH A LIBRARY METHOD THAT USES AN ASSEMBLY THE BUILD WAS NOT GIVEN.
    ///
    /// Without that assembly every type it declares resolves to nothing, so the method's body did
    /// not lower. Naming the operand that failed would send a reader to the method; what is missing
    /// is a reference. [`Self::UnresolvedAssemblyReference`] is the same refusal for the program's
    /// own code.
    #[cfg(feature = "linked")]
    UnsuppliedLibraryReference {
        /// The first such method's readable name (`Namespace.Type::Method`).
        method: alloc::string::String,
        /// The assemblies its body uses that the build was not given, as its library's
        /// `AssemblyRef` rows name them.
        missing: alloc::vec::Vec<alloc::string::String>,
        /// How many methods the image would keep that use an assembly the build was not given;
        /// the named one is the first.
        total: usize,
    },
    /// TWO BODIES WERE WRITTEN FOR ONE MethodDef ROW. A program is a `Vec<Function>` indexed by rid
    /// and every emitted symbol is `f<rid>`, so a second body does not collide -- it REPLACES the
    /// first, and the image is built around whichever won with no diagnostic anywhere. Refused
    /// rather than shipped, for the same reason [`Self::SilentSeamCallEdge`] is: the failure mode is
    /// a confident wrong answer, not a crash.
    ///
    /// Unreachable from well-formed C# 1.0 metadata today -- one row, one method, one body. A
    /// monomorphizer meets it immediately, because N instantiations of one generic method all share
    /// a single MethodDef rid.
    DuplicateMethodBody {
        /// The MethodDef row a second body was written to; the first is the one that was lost.
        rid: u32,
        /// How many rows this build found; `rid` is the first.
        total: usize,
    },
    /// A MONOMORPHIZED BODY the plan named could not be produced: its definition method, its
    /// `TypeSpec`'s arguments, or one of its substituted slot types did not resolve.
    ///
    /// It is an error rather than a skipped body for the reason the whole emission path is shaped
    /// around: a planned index whose slot is never written stays a `stub()` on the RISC-V object
    /// path, and a stub RETURNS. A call to it would answer zero and keep going, which is the silent
    /// wrong answer this tier refuses to ship. A build that cannot emit a body it promised must
    /// stop.
    MonomorphizedBody {
        /// The function index the plan assigned the body.
        index: u32,
        /// The instantiation's canonical spelling.
        instantiation: alloc::string::String,
        /// The method's name.
        method: alloc::string::String,
        /// What could not be resolved.
        reason: MonoGap,
    },
    /// THE INSTANTIATION SET COULD NOT BE PLANNED: a method signature did not decode, so a body
    /// could not be keyed for its call sites.
    ///
    /// Refused rather than planned partially. A missing body is not an absent feature -- the call
    /// to it lands on a `stub()` that returns, which is a wrong answer the program cannot see. The
    /// collector's own refusals (growth on a cycle, a handle collision) arrive here too.
    Instantiations(crate::generics::Refusal),
    /// A LOCAL OR ARGUMENT SLOT IS AN INSTANTIATION OF A VALUE TYPE (`Holder<int>`), whose MIR type
    /// this tier cannot supply: it carries a SIZE and a trace map, and both come from the
    /// substituted layout that monomorphizing value types would produce.
    ///
    /// The twin of [`cil::CilError::GenericValueTypeSlot`], raised from the typing the IMAGE is
    /// emitted from rather than from the one a diagnostic reads. It exists as a separate error
    /// because the two paths are separate, and only one of them refusing is a defect of its own: a
    /// fallback to `int32` gives an eight-byte struct a four-byte cell (the second field's store
    /// runs off the end of it) under `TypeHandle(0)`, the anonymous no-type handle, which makes two
    /// instantiations of one definition into one type that is no type.
    ///
    /// **Such an image BUILDS, LINKS and RUNS**, which is why this is a refusal: it is the honest
    /// answer about the value-type generics this tier cannot type.
    ValueTypeInstantiationSlot {
        /// The instantiation's canonical spelling (`generics::spell_sig`), so the build names what
        /// it refused instead of reporting that something somewhere did not type.
        instantiation: alloc::string::String,
    },
    /// AN INSTANTIATION THE PLAN CARRIES HAS NO DESCRIPTOR, because its dispatch tables -- a vtable
    /// and itable built from SUBSTITUTED signatures -- could not be produced. An instantiation whose
    /// LAYOUT stops at a field is [`Self::UnlaidInstantiationField`] instead.
    ///
    /// **THIS REFUSES THE BUILD BECAUSE DROPPING THE DESCRIPTOR IS NOT ENOUGH.** An instantiation
    /// with no descriptor is filtered out of the emitted descriptors, which keeps a WRONG one out of
    /// the image and does nothing about the code that allocates it and dispatches through it.
    UndispatchableInstantiation {
        /// The instantiation's canonical spelling, so the refusal names what cannot be dispatched.
        instantiation: alloc::string::String,
    },
    /// AN INSTANTIATION THE PLAN CARRIES HAS NO DESCRIPTOR BECAUSE ONE OF ITS FIELDS HAS NO LAYOUT,
    /// so there is no instance size and no trace map to allocate it by. It is refused for the reason
    /// [`Self::UndispatchableInstantiation`] is, and names the field and its type.
    UnlaidInstantiationField {
        /// The instantiation's canonical spelling.
        instantiation: alloc::string::String,
        /// The field that stops the layout, as `Namespace.Type::field`.
        field: alloc::string::String,
        /// That field's type, in this tier's canonical spelling.
        field_type: alloc::string::String,
    },
    /// AN INSTANTIATION THE PLAN CARRIES WHOSE INTERFACE ENTRIES CANNOT BE KEYED: a generic type
    /// another assembly declares, closed over a type that assembly does not declare, implementing a
    /// generic interface over its own type parameters -- `List<Node>` for a program's `Node`, and the
    /// enumerator its `GetEnumerator` returns. The entries would be keyed under a spelling no call
    /// site produces, so a call through the interface would find none and fault; the build is
    /// refused instead. See [`MetadataResolver::unkeyable_interface_instantiation`].
    UnkeyableInterfaceInstantiation {
        /// The instantiation's canonical spelling.
        instantiation: alloc::string::String,
        /// The generic interface whose entries cannot be keyed, as `Namespace.Type`.
        interface: alloc::string::String,
        /// The type argument the generic type's assembly does not declare.
        argument: alloc::string::String,
    },
    /// A value type's GC trace map does not fit [`lamella_ir::RefWords`]' 32-word bound -- a struct
    /// larger than 128 bytes with a reference past its 31st word, in a frame.
    ///
    /// **IT REFUSES RATHER THAN TRUNCATING, AND THE DIFFERENCE IS A COLLECTED-WHILE-LIVE OBJECT.** A
    /// narrowed map is a reference the collector never visits on a mark-compact heap; a refusal is a
    /// build that stops. If this ever fires on real code the answer is a wider representation, not a
    /// wider bound.
    ValueTypeTraceMap {
        /// The value type, spelled.
        type_name: alloc::string::String,
        /// Its size in bytes, so the refusal says how far past the bound it is.
        size: u32,
    },
}

/// Why an AOT build failed, as a sentence naming WHAT could not be built and WHERE.
///
/// **A refusal names the thing, not the variant.** This text is what reaches a caller -- the CLI
/// renders a build failure with `{error}` -- so an arm that adds nothing leaves someone compiling a
/// program holding two enum names -- no method, no assembly, no remedy. Every arm below spends the
/// payload its variant already carries, as [`BuildError::UnresolvedAssemblyReference`] spends the
/// library list rather than naming the method that tripped over the gap.
impl core::fmt::Display for BuildError {
    #[allow(clippy::too_many_lines)]
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BuildError::Parse => write!(f, "the assembly's metadata could not be read"),
            BuildError::UnmetDemand(what) => write!(
                f,
                "the assembly requires something this backend does not implement: {what}",
            ),
            BuildError::UnsupportedTarget => {
                write!(f, "the target named is not one this build supports")
            }
            #[cfg(feature = "linked")]
            BuildError::Link(error) => write!(
                f,
                "the objects and the runtime-support archive did not link into one image: {error}",
            ),
            #[cfg(feature = "linked")]
            BuildError::ObjectRead(what) => write!(
                f,
                "an object this build had just produced could not be read back for linking: {what} \
                 -- the emitter and the reader disagree about the format, so this is not something a \
                 caller passed in",
            ),
            #[cfg(feature = "linked")]
            BuildError::BoardBusTable(fault) => {
                write!(f, "the board's bus table cannot be linked into the image: {fault}")
            }
            #[cfg(feature = "linked")]
            BuildError::FlashRoom { needed, room, generics } => write!(
                f,
                "the image needs {needed} bytes of flash, and the board has {room} for it: {} too many{}",
                needed.saturating_sub(*room),
                generics.after("the image"),
            ),
            #[cfg(feature = "linked")]
            BuildError::StaticsRoom { needed, room, generics } => write!(
                f,
                "the statics need {needed} bytes of RAM, and the part has {room} for them: {} too many{}",
                needed.saturating_sub(*room),
                generics.after("the statics"),
            ),
            #[cfg(feature = "arm32")]
            BuildError::FlatStaticsRoom { needed, room } => write!(
                f,
                "the static fields need {needed} bytes of RAM, and an image without a link has {room} for them on this part",
            ),
            #[cfg(feature = "linked")]
            BuildError::TwoTypesOfOneName { name, first, second } => write!(
                f,
                "the libraries `{first}` and `{second}` each have a public type `{name}`, and a compiled program finds a type's methods by \
                 its full name. Rename one of the two types, or make one of them internal",
            ),
            #[cfg(any(feature = "arm32", feature = "riscv32"))]
            BuildError::StaticReferenceUnrecorded { at } => write!(
                f,
                "a static field that holds a reference stands {at} bytes into the static fields that are laid with it, \
                 and the garbage collector's record of them reaches {} bytes: declare it before the large ones",
                crate::stackmaps::STATICS_RECORD_REACH,
            ),
            #[cfg(feature = "linked")]
            BuildError::NetworkMemory { needed, room } => write!(
                f,
                "the program uses the network, which needs {needed} bytes of RAM, and the program's statics \
                 leave {room}",
            ),
            #[cfg(feature = "wasm")]
            BuildError::LowerWasm(error) => {
                write!(f, "the WASM backend could not lower a function: {error}")
            }
            #[cfg(feature = "arm32")]
            BuildError::LowerArm(error) => {
                write!(f, "the ARM32 backend could not lower a function: {error}")
            }
            #[cfg(feature = "riscv32")]
            BuildError::LowerRiscv(error) => {
                write!(f, "the RISC-V backend could not lower a function: {error}")
            }
            #[cfg(feature = "riscv32")]
            BuildError::NoEntryPoint => write!(
                f,
                "the assembly declares no static `Main`, so there is no entry point to build a \
                 runnable image around",
            ),
            BuildError::InvalidEntryArguments(reason) => write!(f, "invalid entry arguments: {reason}"),
            BuildError::EntryArgumentUnavailable => write!(
                f,
                "`Main` reads its `string[] args`, and this build links no class library, so it \
                 has no `string[]` to give it: the empty array a program run with no arguments is \
                 given cannot be made",
            ),
            BuildError::UnresolvedAssemblyReference { missing, supplied } => write!(
                f,
                "the program references {} that the build was not given, and was given {}",
                NameList(missing),
                NameList(supplied),
            ),
            BuildError::LowerCil { rid, method, error } => {
                write!(f, "the CIL body of `{method}` (method {rid}) did not lower: {error}")
            }
            BuildError::SilentSeamCallEdge { caller, seam, total } => write!(
                f,
                "`{caller}` calls the runtime seam `{seam}`, which this build does not synthesize \
                 and which is not marked as having an intended default -- so the call would link \
                 and then answer a constant the caller cannot tell from a real result{}",
                AndOthers(*total),
            ),
            BuildError::StubbedLibraryMethod { method, reason, total } => write!(
                f,
                "the library method `{method}` could not be emitted ({reason}), and a bare return \
                 in its place would answer its first argument at every call{}",
                AndOthers(*total),
            ),
            BuildError::PlaceholderLibraryMethod { method, reason, total } => write!(
                f,
                "the library method `{method}` kept the assembly's placeholder body, which answers \
                 a constant at every call, because its own body did not lower ({reason}){}",
                AndOthers(*total),
            ),
            #[cfg(feature = "linked")]
            BuildError::UnlowerableMethodReached { method, reason, total } => write!(
                f,
                "the program can reach the method `{method}`, whose body this build could not produce ({reason}){}",
                AndOthers(*total),
            ),
            #[cfg(feature = "linked")]
            BuildError::UnsuppliedLibraryReference { method, missing, total } => write!(
                f,
                "the program can reach the library method `{method}`, which uses {} that the build \
                 was not given{}",
                NameList(missing),
                AndOthers(*total),
            ),
            BuildError::DuplicateMethodBody { rid, total } => {
                write!(f, "two bodies were written for method {rid}{}", AndOthers(*total))
            }
            BuildError::MonomorphizedBody {
                reason: reason @ (MonoGap::EndlessCall { .. } | MonoGap::EndlessType { .. }),
                ..
            } => write!(f, "{reason}"),
            BuildError::MonomorphizedBody { index, instantiation, method, reason } => write!(
                f,
                "the monomorphized body {index} of `{method}` for `{instantiation}` did not \
                 resolve: {reason}",
            ),
            BuildError::Instantiations(crate::generics::Refusal::HandleCollision { first, second, .. }) => write!(
                f,
                "`{}` and `{}` cannot be in one program: a program tells its constructed types apart by 24 bits \
                 of a hash of their names, and these two have the same. Rename a type that one of them names",
                crate::generics::csharp_spelling(first),
                crate::generics::csharp_spelling(second),
            ),
            BuildError::Instantiations(crate::generics::Refusal::OneFullName { first, second }) => write!(
                f,
                "`{}` and `{}` cannot be in one program: a compiled program finds each by the full names of its type \
                 arguments, and here two types of two assemblies have the same full name. Rename one of those two \
                 types",
                crate::generics::csharp_spelling(first),
                crate::generics::csharp_spelling(second),
            ),
            BuildError::Instantiations(crate::generics::Refusal::OneTableEntry { method, first, second }) => write!(
                f,
                "two methods `{method}` differ in nothing but the assembly of a type, `{first}` and `{second}`: a compiled program \
                 finds a virtual method by the full names of its types. Rename one of the two types, or one of the methods",
            ),
            BuildError::Instantiations(crate::generics::Refusal::TooMany { most, .. }) => write!(
                f,
                "the generic `{}` instantiates itself without end, in several ways at once: each instantiation of it \
                 needs more of them, and a compiled program would have to hold them all",
                crate::generics::csharp_spelling(most),
            ),
            BuildError::Instantiations(refusal) => {
                write!(f, "the generic instantiations could not be planned: {refusal:?}")
            }
            BuildError::ValueTypeInstantiationSlot { instantiation } => write!(
                f,
                "`{instantiation}` needs a value-type slot this build cannot lay out",
            ),
            BuildError::UndispatchableInstantiation { instantiation } => {
                write!(f, "`{instantiation}` has no dispatchable form in this build")
            }
            BuildError::UnkeyableInterfaceInstantiation {
                instantiation,
                interface,
                argument,
            } => write!(
                f,
                "`{instantiation}` cannot be called through `{interface}` in this build: its type \
                 argument `{argument}` is declared in another assembly than the generic type",
            ),
            BuildError::UnlaidInstantiationField {
                instantiation,
                field,
                field_type,
            } => write!(
                f,
                "`{instantiation}` cannot be laid out: its field `{field}`, of type `{field_type}`, \
                 has no layout in this build",
            ),
            BuildError::ValueTypeTraceMap { type_name, size } => write!(
                f,
                "the value type `{type_name}` is {size} bytes, which is past the bound this \
                 build's trace map can represent",
            ),
        }
    }
}

/// A comma-separated list of names for a message, or `none` when the list is empty.
///
/// **`none` rather than nothing**, because an empty list is the interesting case in
/// [`BuildError::UnresolvedAssemblyReference`]: "and was given" followed by silence reads as a
/// truncated message rather than as the fact that no library was supplied at all.
struct NameList<'a>(&'a [alloc::string::String]);

impl core::fmt::Display for NameList<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0.is_empty() {
            return write!(f, "none");
        }
        for (i, name) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "`{name}`")?;
        }
        Ok(())
    }
}

/// The tail a message gets when the named item is the FIRST of several, and nothing at all when it
/// is the only one -- so one occurrence does not read as "and 0 others".
struct AndOthers(usize);

impl core::fmt::Display for AndOthers {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            0 | 1 => Ok(()),
            n => write!(f, "; it is the first of {n}"),
        }
    }
}

/// Which part of a monomorphized body did not resolve, for a [`BuildError::MonomorphizedBody`] that
/// names a defect rather than reporting a count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonoGap {
    /// The plan's `MethodDef` rid names no method, or one with no CIL body.
    NoDefinitionBody,
    /// The plan's `TypeSpec` did not decode to a generic instantiation, so there are no arguments
    /// to substitute.
    NoArguments,
    /// A parameter, local or return type still mentioned a type parameter after substitution, or
    /// did not resolve to a MIR type. It REFUSES rather than falling back to `int32`: a `!0` that
    /// silently became an `I32` would type `Box<string>`'s field as an integer, and the difference
    /// between an integer and a reference is the GC TRACE MAP -- invisible to every size.
    UnsubstitutedSlot,
    /// The definition's CIL did not lower under this instantiation.
    LowerCil(cil::CilError),
    /// The body calls a generic method that instantiates itself without end, `Depth<T>` that calls
    /// `Depth<Gate<T>>`, at the first instantiation that the build makes no body for
    /// ([`CYCLE_DEPTH`](crate::generics::CYCLE_DEPTH)). A compiled program holds a body for each
    /// instantiation that a call in it names, and here each body names one more.
    EndlessCall {
        /// The body that makes the call, as C# writes it: `Program.Depth<int>`.
        caller: alloc::string::String,
        /// The instantiation that has no body, the same way.
        callee: alloc::string::String,
    },
    /// The body needs a constructed type that instantiates itself without end, `Sub<S>` that calls a method of
    /// `Sub<Gate<S>>`, at the first instantiation that the build has no type for
    /// ([`CYCLE_DEPTH`](crate::generics::CYCLE_DEPTH)).
    EndlessType {
        /// The method that needs it, as C# writes it: `Sub<Gate<int>>.Deeper`.
        user: alloc::string::String,
        /// The type, the same way.
        ty: alloc::string::String,
    },
    /// The body is stamped [`BodyOwner::Reference`](crate::generics::BodyOwner::Reference) at an
    /// ordinal that names no attached reference, or at one with no file bytes to derive its symbol
    /// family from. A plan built against one reference list and consumed against another is a WRONG
    /// BIND rather than a lookup miss, which is why it refuses instead of falling back to the
    /// module's own tables.
    CrossAssemblyOwner,
    /// **A CROSS-ASSEMBLY INSTANTIATION WHOSE TYPE ARGUMENT NAMES A TYPE, WHICH IS THE HALF OF
    /// THIS CAPABILITY THAT IS NOT BUILT.** A type argument is only token-bearing when it is NAMED:
    /// `Box<int>` and `Box<string>` carry no token at all, so the owner's CIL can be lowered under
    /// them with nothing of the caller's to read. `Box<MyProgramClass>` carries a token of the
    /// CALLER's, and the owner's resolver would read that number out of the OWNER's tables -- a real,
    /// unrelated type, named plausibly. The two are different problems and this refusal is what
    /// keeps them from being one.
    CrossAssemblyNamedArgument {
        /// The argument's spelling as the CALLER writes it, so the refusal names the type.
        argument: alloc::string::String,
    },
    /// **A CROSS-ASSEMBLY INSTANTIATION WHOSE VALUE-TYPE ARGUMENT NAMES A ROW THAT MEANS NOTHING IN
    /// THE WORLD THAT WROTE IT.** A `Class` argument needs no assembly to interpret -- it is a
    /// reference, four bytes and one traced word wherever it came from -- which is why
    /// `Box<MyProgramClass>` builds. A `ValueType` argument is LAID OUT: its width, its field offsets
    /// and its reference map come from a `TypeDef` row, and the row number is the CALLER's while the
    /// assembly the body is read against is the OWNER's.
    ///
    /// **THE ORDINARY VALUE-TYPE ARGUMENT IS CARRIED RATHER THAN REFUSED, AND THAT IS WHY THIS IS
    /// NARROW.** An enum is re-expressed as its underlying primitive and a struct's token is MARKED
    /// (`resolver::ARGUMENT_WORLD_BIT`), so each layout reader resolves it where it was written.
    /// What is left for this refusal is an argument that resolves to no value type AT ALL in the
    /// caller's own world -- refused here rather than downstream because here the argument can still
    /// be named in the message.
    ///
    /// **IT IS SEPARATE FROM [`Self::CrossAssemblyNamedArgument`] BECAUSE IT FIRES FOR A DIFFERENT
    /// REASON AND AT A DIFFERENT TIME.** That one asks what the lowered BODY did -- it refuses a body
    /// that minted an identity out of the owner's tables. This one asks about the ARGUMENT, before
    /// any body is lowered. An ENUM argument is why the two cannot be one rule: it erases to its
    /// underlying integer, so it mints no identity for the other refusal to key on.
    CrossAssemblyValueTypeArgument {
        /// The argument's spelling as the CALLER writes it, so the refusal names the type.
        argument: alloc::string::String,
    },
    /// A lowered cross-assembly body still carries an identity that has no caller-side spelling --
    /// see [`crate::resolver::rebased_handle`]. The refusal is the BACKSTOP for the whole rebase:
    /// what it catches would otherwise be a descriptor named for whichever of the caller's types
    /// shares that row.
    CrossAssemblyIdentity {
        /// The offending handle, as the owner minted it.
        handle: u32,
    },
    /// A lowered cross-assembly body still addresses its OWN static region. Word 0 is the reserved
    /// EH-tag marker, which is one global per image and stays own; anything else would send the
    /// owner's `ldsfld` into the caller's region, where the same slot belongs to whatever field the
    /// caller happens to declare there.
    CrossAssemblyStatic {
        /// The byte offset into the region the body addressed.
        offset: u32,
    },
}

impl core::fmt::Display for MonoGap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MonoGap::EndlessType { user, ty } => write!(
                f,
                "`{user}` needs `{ty}`, and the type instantiates itself without end: each \
                 instantiation of it needs one more, and a compiled program would have to hold them all",
            ),
            MonoGap::EndlessCall { caller, callee } => write!(
                f,
                "`{caller}` calls `{callee}`, and the method instantiates itself without end: each \
                 instantiation of it needs one more, and a compiled program would have to hold them all",
            ),
            other => write!(f, "{other:?}"),
        }
    }
}

/// Reads an assembly this backend is about to compile, refusing one its author marked unusable by a
/// consumer that does not understand it.
///
/// Every parse this backend performs goes through here, so a demand is read the same way whether it
/// came from the program, the corlib or a library. The check itself is `lamella_metadata::demands`,
/// shared with the interpreter's loader.
fn read_assembly(bytes: &[u8]) -> Result<Assembly<'_>, BuildError> {
    let assembly = Assembly::read(bytes).map_err(|_| BuildError::Parse)?;
    if let Some(message) = lamella_metadata::demands::unmet_demand(&assembly) {
        return Err(BuildError::UnmetDemand(message));
    }
    Ok(assembly)
}

/// [`read_assembly`] for a library, the class library too: in its own build, in the build of each assembly that references it, and in the
/// link.
///
/// A type that is not seen outside the library has the library's name before its own in all three ([`Assembly::telling_apart`]). Two libraries, or
/// a library and the program, can each have an internal class `Cell<T>`, and every assembly has the anonymous types that its compiler
/// made for it. A friend of the library calls such a type so as well ([`rows_of_hidden_types`]).
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn read_library(bytes: &[u8]) -> Result<Assembly<'_>, BuildError> {
    Ok(read_assembly(bytes)?.telling_apart(ToldApart::Hidden))
}

/// For `own` and then for each of `libraries`, the assemblies that one build reads: its rows that name a type which one of `libraries` hides from
/// all but its friends ([`Assembly::rows_of_hidden_types`]).
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn rows_of_hidden_types(own: &Assembly<'_>, libraries: &[Assembly<'_>]) -> Vec<Vec<u32>> {
    let assemblies: Vec<&Assembly<'_>> = core::iter::once(own).chain(libraries).collect();
    let mut hidden = alloc::vec![Vec::new(); assemblies.len()];
    for library in libraries {
        let friends = library.friend_assemblies();
        for (assembly, rows) in assemblies.iter().zip(&mut hidden) {
            let is_friend = |name: &str| friends.iter().any(|friend| friend.eq_ignore_ascii_case(name));
            if assembly.assembly_name().is_some_and(is_friend) {
                rows.extend(assembly.rows_of_hidden_types(library));
            }
        }
    }
    hidden.iter_mut().for_each(|rows| rows.sort_unstable());
    hidden
}

/// The rows of the types of `program` that it has to tell from a type of `references` with the same full name, in order: for
/// [`ToldApart::Rows`]. No other assembly names a program's types, so its build alone has to call them alike.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn rows_of_known_names(program: &Assembly<'_>, references: &[&Assembly<'_>]) -> Vec<u32> {
    let mut own: alloc::collections::BTreeMap<&str, Vec<Token>> = alloc::collections::BTreeMap::new();
    for type_def in program.type_defs() {
        if let Some(name) = type_def.name() {
            own.entry(name.name).or_default().push(type_def.token());
        }
    }
    let mut rows = alloc::collections::BTreeSet::new();
    for reference in references {
        for known in reference.type_defs() {
            let Some(alike) = known.name().and_then(|name| own.get(name.name)) else {
                continue;
            };
            if reference.qualifier(known.token()).is_none() {
                let same = |&&token: &&Token| reference.has_the_full_name_of(known.token(), program, token);
                rows.extend(alike.iter().filter(same).map(|token| token.row()));
            }
        }
    }
    rows.into_iter().collect()
}

/// Compiles a CIL assembly to native bytes for `target`. `target = "wasm"` emits a WebAssembly module
/// with the embedding ABI (per-method exports + `alloc`/`dealloc` + memory) -- the C# -> `.wasm`
/// widget. A chip `target` ("microbit" for the nRF51 Cortex-M0, "rp2040" for the Pico / Pico H
/// Cortex-M0+, "rp2350" for the Pico 2 / Pico 2 W Cortex-M33) emits a flashable bare-metal image --
/// the flat, linker-free fast path. `"qemu-riscv32"` emits the RV32IM twin of that image for QEMU's
/// `virt` machine, and `"ch32v003"` the RV32EC twin for the CH32V003's 16 KB flash at `0x0000_0000`.
///
/// `kind` is the program's [`BuildKind`]. These images carry no debug information, so what it
/// changes is what an unread `Main(string[] args)` is given (see [`BuildKind`]); a `.wasm` widget,
/// which has no entry point to give anything, is the same either way.
pub fn build(cil: &[u8], target: &str, kind: BuildKind) -> Result<Vec<u8>, BuildError> {
    match target {
        #[cfg(feature = "wasm")]
        "wasm" => build_wasm(cil),
        #[cfg(feature = "arm32")]
        t if CORTEX_M_TARGETS.contains(&t) => build_cortex_m(cil, t, kind),
        #[cfg(feature = "riscv32")]
        "qemu-riscv32" => build_riscv32(cil, target, kind),
        #[cfg(feature = "riscv32")]
        "ch32v003" => build_ch32v003(cil, kind),
        _ => Err(BuildError::UnsupportedTarget),
    }
}

/// QEMU `virt` RAM base. `-bios`/`-kernel` loads the image here and the hart begins at the FIRST
/// INSTRUCTION -- there is no vector table to place, which is why this image has no [SP][reset]
/// prologue like the Cortex-M ones. RISC-V has no hardware SP init either, so the stub sets `sp`
/// before it calls anything that opens a frame.
#[cfg(feature = "riscv32")]
pub const RISCV_VIRT_LOAD_ADDR: u32 = 0x8000_0000;
/// The stack descends from 2 MiB into RAM -- clear of the image at the base of RAM. The same value
/// the `qemu-riscv` harness has used since the backend's first RISC-V program.
#[cfg(feature = "riscv32")]
const RISCV_VIRT_SP_TOP: u32 = 0x8020_0000;
/// The `virt` board's SiFive test finisher: a word written here terminates QEMU. `0x5555` exits 0;
/// `(code << 16) | 0x3333` exits with `code`. This is how the image reports the entry's result --
/// the RISC-V analogue of the RP2350 mailbox, and cheaper, because the machine can simply exit.
#[cfg(feature = "riscv32")]
const RISCV_VIRT_FINISHER: u32 = 0x0010_0000;

/// Compiles a CIL assembly to a runnable bare-metal RV32IM image for QEMU's `virt` machine: the same
/// front end the Cortex-M path uses, laid out by [`riscv32::lower_module`], behind a boot stub that
/// sets `sp`, calls the entry, and EXITS QEMU WITH THE ENTRY'S RETURN VALUE through the SiFive test
/// finisher. So `qemu-system-riscv32 -machine virt -bios <out.bin> -nographic` exits 42 for a `Main`
/// returning 42, with no probe, mailbox read or semihosting.
///
/// This is the flat, linker-free fast path, exactly as [`build_cortex_m`] is: no external calls, so
/// no soft-float helpers, no GC seam, no P/Invoke. The linked object pipeline for this backend is
/// [`riscv32::lower_object`] plus `lamella-linker`, which is what the differential harness drives.
///
/// **It is QEMU, not silicon.** The RV32IM code it emits is the same code the 519-row differential
/// runs, but a real RISC-V part boots its own way (an ESP32-C6 wants an ESP image header and its
/// bootloader; a CH32V003 wants the RV32EC profile and flash at 0). Wiring those is a per-part boot
/// image beside this one, not a change to the lowering.
#[cfg(feature = "riscv32")]
pub fn build_riscv32(cil: &[u8], target: &str, kind: BuildKind) -> Result<Vec<u8>, BuildError> {
    if target != "qemu-riscv32" {
        return Err(BuildError::UnsupportedTarget);
    }
    let assembly = read_assembly(cil)?;
    let entry = find_main(&assembly);
    let (funcs, plan) = lower_assembly(&assembly, entry, &[], kind)?;
    let code = riscv32::lower_module(&funcs).map_err(BuildError::LowerRiscv)?;
    let statics_words = crate::resolver::static_region_words(&assembly, &plan, &[]);
    Ok(riscv_virt_boot_image(&code, statics_words))
}

/// Wraps RV32IM code whose function 0 is the entry in a QEMU `virt` boot image. Single-sourced here
/// so [`build_riscv32`] and any harness that wants the same shape agree by construction, the way
/// [`rp2350_boot_image`] serves both the browser export and the object-path flasher.
///
/// `statics_words` is the module's static region in words, which the stub CLEARS before it calls the
/// entry -- the RISC-V half of what [`nordic_flat_image`] does, and for the same reason: the region's
/// word 0 is the exception tag every call site tests on return, and a flat image has no linker and no
/// crt0 to have written RAM before managed code reads it. An emulator that hands out zeroed RAM hides
/// the difference; a part does not.
#[cfg(feature = "riscv32")]
pub fn riscv_virt_boot_image(code: &[u8], statics_words: u32) -> Vec<u8> {
    use lamella_asm_riscv32::{BranchCond, Encoder, Reg};
    let mut enc = Encoder::new();
    let entry = enc.new_label();
    let pass = enc.new_label();
    let write = enc.new_label();
    let halt = enc.new_label();
    enc.li(Reg::SP, RISCV_VIRT_SP_TOP as i32);
    enc.li(Reg::T0, riscv32::STATIC_FIELD_BASE as i32);
    let end = riscv32::STATIC_FIELD_BASE + statics_words * 4;
    let upper = ((i64::from(end) + 0x800) >> 12) as u32;
    enc.lui(Reg::T1, upper);
    enc.addi(Reg::T1, Reg::T1, (end as i32).wrapping_sub((upper << 12) as i32));
    let clear = enc.new_label();
    enc.bind_label(clear);
    enc.sw(Reg::ZERO, Reg::T0, 0);
    enc.addi(Reg::T0, Reg::T0, 4);
    enc.branch(BranchCond::LtU, Reg::T0, Reg::T1, clear);
    enc.jal(Reg::RA, entry);
    enc.branch(BranchCond::Eq, Reg::A0, Reg::ZERO, pass);
    enc.slli(Reg::T2, Reg::A0, 16);
    enc.li(Reg::T0, 0x3333);
    enc.or(Reg::T2, Reg::T2, Reg::T0);
    enc.j(write);
    enc.bind_label(pass);
    enc.li(Reg::T2, 0x5555);
    enc.bind_label(write);
    enc.lui(Reg::T1, RISCV_VIRT_FINISHER >> 12);
    enc.sw(Reg::T2, Reg::T1, 0);
    enc.bind_label(halt);
    enc.j(halt);
    enc.bind_label(entry);
    let stub = enc.finish().expect("the riscv virt boot stub assembles").bytes;
    let mut image = Vec::with_capacity(stub.len() + code.len());
    image.extend_from_slice(&stub);
    image.extend_from_slice(code);
    image
}

/// CH32V003 reset vector. The 16 KB flash executes from `0x0000_0000` on reset -- the boot alias of
/// the `0x0800_0000`-native flash (CH32V003RM) -- so the image is linked to run from zero and the
/// reset stub must lay out first.
#[cfg(feature = "riscv32")]
pub const CH32V003_FLASH_BASE: u32 = 0x0000_0000;
/// Top of the CH32V003's 2 KB SRAM at `0x2000_0000`; the stack grows down from it. RISC-V has no
/// hardware SP init, so the boot stub sets `sp` before it calls anything that opens a frame.
///
/// Public alongside [`CH32V003_FLASH_BASE`] so the LINKED pipeline ([`build_object_riscv_profile`]
/// plus `lamella-linker`) and this flat one cannot disagree about the part's memory map. The two
/// emit different images by design; the chip they describe is the same one, and it should be
/// written down once.
#[cfg(feature = "riscv32")]
pub const CH32V003_SRAM_TOP: u32 = 0x2000_0800;

/// Compiles a CIL assembly to a flashable bare-metal image for the CH32V003 (QingKe RV32EC): the
/// same front end every other target uses, laid out by [`riscv32::lower_module_profile`] under
/// [`riscv32::RiscvProfile::Rv32ec`] (x0-x15 only, no M-extension), behind a reset stub that sets
/// `sp` and calls the entry. Flash the result to `0x0000_0000` with a WCH-LinkE and reset.
///
/// **This is the flat, linker-free fast path**, exactly as [`build_riscv32`] and [`build_cortex_m`]
/// are: a whole program with no external calls. On RV32EC that bound is TIGHTER than on the other
/// targets, and it is worth stating rather than discovering: the profile lowers scalar `mul`/`div`/
/// `rem` to `__mulsi3`/`__divsi3`-style soft-routine CALLS, and a flat image has nothing to resolve
/// them against, so a program that multiplies or divides is REFUSED with
/// [`riscv32::LowerError::ControlFlowUnsupported`] rather than mislinked. Array access is
/// unaffected, by two different mechanisms: a single-dimension index scales by a power-of-two
/// element size, which is a shift, and the multi-dimensional index/alloc arithmetic goes through an
/// INLINE shift-and-add multiply instead of the routine. The linked pipeline that DOES resolve those
/// routines is [`build_object_riscv_profile`] plus `lamella-linker`.
#[cfg(feature = "riscv32")]
pub fn build_ch32v003(cil: &[u8], kind: BuildKind) -> Result<Vec<u8>, BuildError> {
    let assembly = read_assembly(cil)?;
    let entry = find_main(&assembly);
    let (funcs, _plan) = lower_assembly(&assembly, entry, &[], kind)?;
    let code = riscv32::lower_module_profile(&funcs, riscv32::RiscvProfile::Rv32ec)
        .map_err(BuildError::LowerRiscv)?;
    Ok(ch32v003_boot_image(&code))
}

/// Wraps RV32EC code whose function 0 is the entry in a CH32V003 boot image. Single-sourced here so
/// [`build_ch32v003`] and any harness wanting the same shape agree by construction, the way
/// [`rp2350_boot_image`] and [`riscv_virt_boot_image`] already do.
///
/// The stub sets `sp` to the top of SRAM and calls the entry trampoline; a `Main` that returns lands
/// in the spin below it. A real chip has no SiFive finisher to write a pass/fail word to, so unlike
/// [`riscv_virt_boot_image`] there is nowhere to report a result -- the image parks instead.
///
#[cfg(feature = "riscv32")]
pub fn ch32v003_boot_image(code: &[u8]) -> Vec<u8> {
    use lamella_asm_riscv32::{Encoder, Reg};
    let mut enc = Encoder::new();
    let entry = enc.new_label();
    let spin = enc.new_label();
    enc.li(Reg::SP, CH32V003_SRAM_TOP as i32);
    enc.jal(Reg::RA, entry);
    enc.bind_label(spin);
    enc.j(spin);
    enc.bind_label(entry);
    let stub = enc.finish().expect("the ch32v003 boot stub assembles").bytes;
    let mut image = Vec::with_capacity(stub.len() + code.len());
    image.extend_from_slice(&stub);
    image.extend_from_slice(code);
    image
}

/// Compiles a CIL assembly to a WebAssembly module: every method lowered through the same
/// `resolver` + `cil` front end the ARM/RISC-V backends use, then `wasm::lower_module_with_exports`.
/// Exports every public static method by name (the widget surface) plus `main` for the entry, if any.
#[cfg(feature = "wasm")]
pub fn build_wasm(cil: &[u8]) -> Result<Vec<u8>, BuildError> {
    let assembly = read_assembly(cil)?;
    let entry = find_main(&assembly);
    let (mut funcs, _maps, fails, duplicates, plan, thunks) =
        lower_assembly_debug(&assembly, entry, &[], BuildKind::Release)?;
    refuse_duplicate_bodies(&duplicates)?;
    if let Some((rid, error)) = fails.into_iter().next() {
        return Err(lower_cil_error(&assembly, rid, error));
    }
    let exports = method_exports(&assembly, entry.is_some());
    let export_refs: Vec<(&str, u32)> = exports.iter().map(|(n, i)| (n.as_str(), *i)).collect();
    let static_region = crate::resolver::static_region_words(&assembly, &plan, &[]) * 4;
    let resolver = MetadataResolver::new(&assembly).with_monomorphized(plan).with_type_init_thunks(thunks);
    let addressed = called_unasked(&resolver, &funcs);
    let named = exports.iter().map(|(_, index)| *index).filter(|index| !addressed.contains(index));
    guard_statics(&resolver, &mut funcs, &mut [], named);
    let mut descriptors = resolver.image_descriptors();
    value_equals::append(&resolver, &mut funcs, &mut descriptors, "");
    append_reference_descriptors(&funcs, &resolver, &mut descriptors)?;
    let string_handle = resolver.string_type_handle().map(|handle| handle.0);
    wasm::lower_module_with_exports(
        &funcs,
        &export_refs,
        &descriptors,
        string_handle,
        Some(static_region),
    )
    .map_err(BuildError::LowerWasm)
}

/// Compiles a CIL assembly to a flashable bare-metal image for a Cortex-M chip `target` (e.g.
/// "microbit"): every method lowered through the same front end and laid out by `arm32::lower_module`,
/// the entry's trampoline at code offset 0, behind a minimal vector table (initial SP, then a reset
/// vector pointing at that trampoline, Thumb bit set). The entry method IS the program -- it should
/// loop forever, since an embedded reset handler never returns.
///
/// This is the flat, linker-free fast path: it cannot resolve external or cross-object calls, so float
/// helpers, the GC seam, P/Invoke, and `CallNative` are unavailable. That limit is inherent rather than
/// unfinished -- a path that resolves no external symbol cannot reach a seam defined outside the object
/// -- and it is why this function takes no input but the program, which is what a browser or any other
/// caller with nothing else on hand needs.
///
/// **Those capabilities are reached by the linked path instead**, which is three steps rather than one:
/// [`build_object_with_corlib`] lowers the assembly to a relocatable object, `lamella-linker` resolves it
/// against the corlib object and the runtime-support archive built for the target's ISA, and a per-part
/// boot image builder ([`rp2350_boot_image`], [`rp2040_boot_image`]) wraps the linked text in that
/// part's vector table and reset stub.
///
/// The reset stub is not packaging. It seeds the allocator's heap window and clears the statics band
/// before managed code runs, and an image without it links cleanly and then fails at its first
/// allocation -- so a boot image builder is part of the linked path rather than a wrapper over it.
#[cfg(feature = "arm32")]
pub fn build_cortex_m(cil: &[u8], target: &str, kind: BuildKind) -> Result<Vec<u8>, BuildError> {
    if !CORTEX_M_TARGETS.contains(&target) {
        return Err(BuildError::UnsupportedTarget);
    }
    let assembly = read_assembly(cil)?;
    let entry = find_main(&assembly);
    let (funcs, plan) = lower_assembly(&assembly, entry, &[], kind)?;
    let code = arm32::lower_module(&funcs).map_err(BuildError::LowerArm)?;
    let statics_words = crate::resolver::static_region_words(&assembly, &plan, &[]);
    let (needed, room) = (statics_words.saturating_mul(4), flat_statics_room(target));
    if needed > room {
        return Err(BuildError::FlatStaticsRoom { needed, room });
    }
    cortex_m_boot_image(target, &code, statics_words)
}

/// The least stack that the static fields of a flat Nordic image leave. The stack comes down to them from the end of RAM.
#[cfg(feature = "arm32")]
const FLAT_STACK_BYTES: u32 = 0x400;

/// The bytes of RAM that a flat image for `target` has for the program's static fields, from
/// [`arm32::STATIC_FIELD_BASE`]: up to the stack on a Nordic part, and up to the heap, which has an address of its own, on the
/// RP2040 and the RP2350.
#[cfg(feature = "arm32")]
fn flat_statics_room(target: &str) -> u32 {
    let end = match target {
        "rp2040" => RP2040_HEAP_BASE,
        "rp2350" => RP2350_HEAP_BASE,
        _ => nordic_flat_sp(target) - FLAT_STACK_BYTES,
    };
    end - arm32::STATIC_FIELD_BASE
}

/// Where the stack of a flat Nordic image starts: the end of the part's RAM.
#[cfg(feature = "arm32")]
fn nordic_flat_sp(target: &str) -> u32 {
    match target {
        "nrf52833" => 0x2002_0000,
        _ => 0x2000_4000,
    }
}

/// The Cortex-M chips this crate can shape a boot image for. Both the up-front validation in
/// [`build_cortex_m`]/[`build_py`] and [`cortex_m_boot_image`]'s arms are driven from this one list,
/// so a chip cannot be accepted by the guard and then fall through unhandled -- the test below walks
/// it and requires an image from every entry.
#[cfg(feature = "arm32")]
pub const CORTEX_M_TARGETS: [&str; 4] = ["microbit", "nrf52833", "rp2040", "rp2350"];

/// Wraps Cortex-M `code` whose function 0 is the entry in `target`'s boot image. Single-sourced here
/// so every front end reaching this backend -- CIL through [`build_cortex_m`], Python through
/// [`build_py`] -- gets the SAME bytes in front of the same code, the way [`rp2350_boot_image`],
/// [`riscv_virt_boot_image`] and [`ch32v003_boot_image`] already serve their own callers.
#[cfg(feature = "arm32")]
fn cortex_m_boot_image(
    target: &str,
    code: &[u8],
    statics_words: u32,
) -> Result<Vec<u8>, BuildError> {
    Ok(match target {
        "rp2350" => rp2350_boot_image(0, code),
        "rp2040" => rp2040_boot_image(0, code),
        "microbit" | "nrf52833" => {
            nordic_flat_image(nordic_flat_sp(target), code, statics_words)
        }
        _ => return Err(BuildError::UnsupportedTarget),
    })
}

/// Where a Nordic image's startup and fault handler live: after the sixteen-entry vector table and
/// before the text, in the same place on both tiers.
#[cfg(feature = "arm32")]
const NORDIC_STUB_BASE: u32 = 0x40;
/// Where a Nordic image's module text begins -- FLAT AND LINKED ALIKE. One layout for both tiers,
/// so the question "which shape am I in" has one answer.
#[cfg(feature = "arm32")]
const NORDIC_TEXT_BASE: u32 = 0x100;
/// Three words at the base of RAM where the fault handler records what it caught: the stacked PC,
/// the stacked LR, and a magic written LAST as the commit flag. Free on both tiers -- the linked
/// heap cursor starts at `0x2000_0100` and the flat statics at `0x2000_1000` -- and readable over
/// SWD WITHOUT halting, which matters because halting is how a core leaves Lockup and loses the
/// evidence.
#[cfg(feature = "arm32")]
const NORDIC_FAULT_RECORD: u32 = 0x2000_0000;
/// Stamped over the record's third word once the first two are written, so a reader can tell a
/// fault THIS run from an uncleared one left by whatever ran before -- the startup clears the record
/// precisely so the distinction exists.
#[cfg(feature = "arm32")]
const NORDIC_FAULT_MAGIC: u32 = 0xFA17_1EDD;

/// Emits the fault handler every Nordic image vectors its NMI, HardFault and the rest to: it records
/// the exception frame's PC and LR into [`NORDIC_FAULT_RECORD`], stamps the magic, and parks.
///
/// **Without it a fault has nowhere to go.** A two-word vector table leaves words 2 to 15 -- NMI,
/// HardFault, SVCall, PendSV, SysTick -- as whatever bytes follow, which for a flat image is the
/// program's own code read as addresses: the core jumps into them and the second fault escalates to
/// Lockup, where the PC reads as `0xFFFFFFFE` and the instruction that started it is gone. With the
/// handler the same fault stops at a known address and leaves the faulting PC in RAM.
///
/// On exception entry the core stacks `{R0-R3, R12, LR, PC, xPSR}`, so the return address is at
/// `SP+24` and the interrupted `LR` at `SP+20`; the handler runs on the same stack and pushes
/// nothing before reading them.
///
/// **An image with a console ring also ends the ring** (`ring_end`): the exit code
/// [`lamella_console_ring::abort::FAULT`], a barrier, then the aborted magic, so a reader following
/// the ring sees the program aborted by a fault rather than a ring that stopped moving. Still with
/// plain stores and no push, because the fault may be the stack's.
#[cfg(feature = "arm32")]
fn emit_fault_handler(
    enc: &mut lamella_asm_arm32::Encoder,
    record_word: lamella_asm_arm32::Label,
    magic_word: lamella_asm_arm32::Label,
    ring_end: Option<&FaultRingEnd>,
) {
    use lamella_asm_arm32::Reg;
    enc.ldr_sp(Reg::R0, 24).unwrap();
    enc.ldr_literal(Reg::R1, record_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_sp(Reg::R0, 20).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 4).unwrap();
    enc.ldr_literal(Reg::R0, magic_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 8).unwrap();
    emit_fault_ending(enc, ring_end);
}

/// What every fault handler does once its record is written: it ends the console ring, where the image has one, as
/// aborted by a fault, and parks. Plain stores and no push, as [`emit_fault_handler`] says.
#[cfg(feature = "arm32")]
fn emit_fault_ending(enc: &mut lamella_asm_arm32::Encoder, ring_end: Option<&FaultRingEnd>) {
    use lamella_asm_arm32::Reg;
    if let Some(end) = ring_end {
        enc.ldr_literal(Reg::R1, end.ring_word).unwrap();
        enc.movs_imm(Reg::R0, lamella_console_ring::abort::FAULT as u8).unwrap();
        enc.str_imm(Reg::R0, Reg::R1, lamella_console_ring::EXIT_CODE_OFFSET as u16).unwrap();
        enc.emit_thumb32(0xF3BF, 0x8F5F);
        enc.ldr_literal(Reg::R0, end.aborted_word).unwrap();
        enc.str_imm(Reg::R0, Reg::R1, lamella_console_ring::MAGIC_OFFSET as u16).unwrap();
    }
    let park = enc.new_label();
    enc.bind_label(park);
    enc.b(park);
}

/// The fault handler of a linked RP2350 image: the record of [`emit_fault_handler`], and the core's fault status
/// (`CFSR`) in the word after the magic, whose bit 20 (`STKOF`) says that a stack ran over its limit.
///
/// The image gives each stack a limit, and the core writes nothing below one, the frame of the fault itself
/// included. Where that frame had no room, the core leaves the stack pointer on the limit and there is no PC to
/// read, so the record keeps the zeros the startup wrote there (Armv8-M Architecture Reference Manual,
/// `PushStack`). The handler pushes nothing, so it runs on the stack that is full.
#[cfg(feature = "linked")]
fn emit_rp2350_fault_handler(
    enc: &mut lamella_asm_arm32::Encoder,
    record_word: lamella_asm_arm32::Label,
    magic_word: lamella_asm_arm32::Label,
    status_word: lamella_asm_arm32::Label,
    ring_end: Option<&FaultRingEnd>,
) {
    use lamella_asm_arm32::{Cond, Reg};
    let no_frame = enc.new_label();
    enc.ldr_literal(Reg::R1, record_word).unwrap();
    enc.emit_thumb32(0xF3EF, 0x820A);
    enc.mov_reg(Reg::R3, Reg::SP);
    enc.cmp_reg(Reg::R3, Reg::R2).unwrap();
    enc.b_cond(Cond::Eq, no_frame);
    enc.ldr_sp(Reg::R0, 24).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_sp(Reg::R0, 20).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 4).unwrap();
    enc.bind_label(no_frame);
    enc.ldr_literal(Reg::R2, status_word).unwrap();
    enc.ldr_imm(Reg::R0, Reg::R2, 0).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 12).unwrap();
    enc.ldr_literal(Reg::R0, magic_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 8).unwrap();
    emit_fault_ending(enc, ring_end);
}

/// The two literals a fault handler loads to end the console ring ([`emit_fault_handler`]): the
/// ring's address and the aborted magic, which the caller places in its pool.
#[cfg(feature = "arm32")]
struct FaultRingEnd {
    ring_word: lamella_asm_arm32::Label,
    aborted_word: lamella_asm_arm32::Label,
}

/// Clears the three words of [`NORDIC_FAULT_RECORD`] before managed code runs, so a record left by
/// a PREVIOUS program cannot be read as this run's.
///
/// **RAM survives the reset a deploy ends with**, and the workflow that reads this record is deploy,
/// then peek -- so an uncleared record is not a stale curiosity, it is the default reading.
#[cfg(feature = "arm32")]
fn emit_fault_record_clear(
    enc: &mut lamella_asm_arm32::Encoder,
    record_word: lamella_asm_arm32::Label,
) {
    use lamella_asm_arm32::Reg;
    enc.movs_imm(Reg::R0, 0).unwrap();
    enc.ldr_literal(Reg::R1, record_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 4).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 8).unwrap();
}

/// Assembles a Nordic image: the sixteen-entry vector table, the stub region at
/// [`NORDIC_STUB_BASE`] holding the startup and the fault handler, and the text at
/// [`NORDIC_TEXT_BASE`].
///
/// `fault_offset` is where the handler sits WITHIN `stub`, which is what the fault vectors point at.
/// Sixteen entries and not forty-eight: the external IRQs would take the table to `0xC0` and leave
/// too little for the startups, and neither tier enables an interrupt -- a system reset clears the
/// NVIC enables, so no external IRQ can fire.
#[cfg(feature = "arm32")]
fn nordic_image(initial_sp: u32, fault_offset: u32, stub: &[u8], text: &[u8]) -> Vec<u8> {
    use lamella_asm_arm32::Encoder;
    assert!(
        NORDIC_STUB_BASE as usize + stub.len() <= NORDIC_TEXT_BASE as usize,
        "the startup and fault handler must fit between the vector table and the text"
    );
    let mut enc = Encoder::new();
    enc.emit_word(initial_sp);
    enc.emit_word(NORDIC_STUB_BASE | 1);
    for _ in 2..16 {
        enc.emit_word((NORDIC_STUB_BASE + fault_offset) | 1);
    }
    let table = enc.finish().expect("the nordic vector table assembles").bytes;
    debug_assert_eq!(table.len(), NORDIC_STUB_BASE as usize);

    let mut image = alloc::vec![0u8; NORDIC_TEXT_BASE as usize];
    image[..table.len()].copy_from_slice(&table);
    image[NORDIC_STUB_BASE as usize..NORDIC_STUB_BASE as usize + stub.len()].copy_from_slice(stub);
    image.extend_from_slice(text);
    image
}

/// The Nordic flat image: the vector table, a startup that CLEARS THE STATIC REGION and enters the
/// module at [`NORDIC_TEXT_BASE`], and the fault handler both tiers share.
///
/// **The startup is where a linked image's crt0 would be.** These parts boot a raw binary from flash
/// with no linker and no runtime startup, so nothing in the image writes RAM before managed code
/// reads it -- and SRAM powers up undefined and keeps whatever was there. The static region's word 0
/// is `g_exception_tag` (`cil::G_EXCEPTION_TAG_OFFSET`), which EVERY call site tests once its callee
/// returns, so an undefined word there reads as an exception in flight: the first call in `Main`
/// takes the method's propagation exit, and the program returns having done nothing. The type
/// initializer flags in the same region read the same way -- a set flag means "already run", so a
/// type would answer from storage its `.cctor` never wrote. [`rp2040_boot_image`] and
/// [`rp2350_boot_image`] clear their band for this reason; so does [`riscv_virt_boot_image`].
///
/// The entry is entered with a bare `BX`, with `LR` exactly as reset left it, because on this path
/// the entry IS the reset handler and its contract is that it never returns.
#[cfg(feature = "arm32")]
fn nordic_flat_image(initial_sp: u32, code: &[u8], statics_words: u32) -> Vec<u8> {
    use lamella_asm_arm32::{Encoder, Reg};
    let mut enc = Encoder::new();
    let zero_start_word = enc.new_label();
    let zero_end_word = enc.new_label();
    let record_word = enc.new_label();
    let magic_word = enc.new_label();
    let entry_word = enc.new_label();

    emit_fault_record_clear(&mut enc, record_word);
    emit_zero_band(&mut enc, zero_start_word, zero_end_word);
    enc.ldr_literal(Reg::R0, entry_word).unwrap();
    enc.bx(Reg::R0);
    let fault_offset = enc.position();
    emit_fault_handler(&mut enc, record_word, magic_word, None);
    enc.align_to_word();
    enc.bind_label(zero_start_word);
    enc.emit_word(arm32::STATIC_FIELD_BASE);
    enc.bind_label(zero_end_word);
    enc.emit_word(arm32::STATIC_FIELD_BASE + statics_words * 4);
    enc.bind_label(record_word);
    enc.emit_word(NORDIC_FAULT_RECORD);
    enc.bind_label(magic_word);
    enc.emit_word(NORDIC_FAULT_MAGIC);
    enc.bind_label(entry_word);
    enc.emit_word(NORDIC_TEXT_BASE | 1);
    let stub = enc.finish().expect("the nordic startup assembles").bytes;

    nordic_image(initial_sp, fault_offset, &stub, code)
}

/// Emits the band-clearing loop a reset stub runs before managed code: with `start_word` and
/// `end_word` bound to literals holding the two addresses, it stores zero over `[start, end)` a word
/// at a time, clobbering R0, R1 and R2. The first store is unconditional, which is right for every
/// band this backend clears -- each is at least the one reserved word.
///
/// One copy for all three stubs: the rule that power-on RAM is cleared before managed code reads it
/// gains its next chip in this function rather than in whichever stub the chip was added to.
#[cfg(feature = "arm32")]
fn emit_zero_band(
    enc: &mut lamella_asm_arm32::Encoder,
    start_word: lamella_asm_arm32::Label,
    end_word: lamella_asm_arm32::Label,
) {
    use lamella_asm_arm32::{Cond, Reg};
    enc.movs_imm(Reg::R0, 0).unwrap();
    enc.ldr_literal(Reg::R1, start_word).unwrap();
    enc.ldr_literal(Reg::R2, end_word).unwrap();
    let zero_loop = enc.new_label();
    enc.bind_label(zero_loop);
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.adds_imm8(Reg::R1, 4).unwrap();
    enc.cmp_reg(Reg::R1, Reg::R2).unwrap();
    enc.b_cond(Cond::CarryClear, zero_loop);
}

/// The entry symbol every object path names: the program's function 0.
#[cfg(feature = "linked")]
const LINKED_ENTRY_SYMBOL: &str = "f0";
/// The board's startup hook: the function a board build's runtime archive defines to bring its part
/// up, such as applying the board's clock plan and starting its timebase, before managed code runs.
/// A linked startup calls it when the link kept one; an archive that defines none builds exactly the
/// image it built before.
#[cfg(feature = "linked")]
const BOARD_INIT_SYMBOL: &str = "lamella_board_init";
/// The console ring's arm hook: the function a runtime archive built with a console ring
/// (`console-memory`) defines to arm the ring for this boot. A linked startup calls it after the clear
/// and before the board's hook, when the link kept one, so the ring reads as running before the
/// program prints anything.
#[cfg(feature = "linked")]
const CONSOLE_ARM_SYMBOL: &str = "lamella_console_arm";
/// The console ring's finish hook, which the same archive defines: a linked startup calls it once the
/// entry point returns, with the entry's result and the in-flight exception word, when the link kept
/// one, and the ring then says whether the program returned or was ended by an exception.
#[cfg(feature = "linked")]
const CONSOLE_FINISH_SYMBOL: &str = "lamella_console_finish";
/// The function that starts the image's network, runs the program it is given, ends the network, and
/// answers what the program answered. A runtime archive that has a network of its own defines it
/// (`own-network`). The link keeps it for a program that uses the network, and [`install_network_run`]
/// then enters the program through it.
#[cfg(feature = "linked")]
const NETWORK_RUN_SYMBOL: &str = "lamella_run_with_network";
/// The RAM an image gives its network ([`network_run`]): the stack, the buffers of its sockets, and
/// everything else that the network allocates.
#[cfg(feature = "linked")]
const NETWORK_MEMORY_BYTES: u32 = 64 * 1024;
/// The same function of an archive that has a TLS engine besides (`tls-rustls`): it starts the engine after
/// the network. The link keeps it for a program that can speak TLS, and the image then enters through it.
#[cfg(feature = "linked")]
const TLS_RUN_SYMBOL: &str = "lamella_run_with_tls";
/// The RAM that a program which can speak TLS gets beyond [`NETWORK_MEMORY_BYTES`]: the engine's state, its
/// keys among it, and its 64 KB stack. Only a board with a PSRAM has the engine, and its program's heap lies
/// there.
#[cfg(feature = "linked")]
const TLS_MEMORY_BYTES: u32 = 128 * 1024;
/// The bump allocator's cursor word: the fixed address the runtime-support archive reads, with its
/// limit in the word directly above it.
#[cfg(feature = "linked")]
const NORDIC_HEAP_PTR: u32 = 0x2000_0100;
/// Where RAM starts on every Nordic part.
#[cfg(feature = "linked")]
const NORDIC_RAM_BASE: u32 = 0x2000_0000;
/// The lowest address a linked Nordic image lays statics at: above the fault record at the base of
/// RAM and the allocator's seed words at [`NORDIC_HEAP_PTR`].
#[cfg(feature = "linked")]
const NORDIC_LOW_STATICS_BASE: u32 = 0x2000_0200;
/// The smallest layout also keeps the original statics and heap addresses
/// in an image that cannot start a worker. Larger stacks move the bands
/// above them only when the trimmed program can call Thread.Start.
#[cfg(feature = "linked")]
const COMPACT_WORKERS: worker_stacks::WorkerStacks =
    worker_stacks::WorkerStacks::new(worker_stacks::ARM_WORKERS, 16 * 1024);

/// Compiles a CIL assembly to a flashable bare-metal image for a Nordic Cortex-M chip, LINKED
/// against `corlib` and the target ISA's runtime-support archive -- **the tier that has the class
/// library on the chip.**
///
/// This is the three-step path the flat [`build_cortex_m`] cannot reach, offered as ONE call:
/// [`build_object_with_corlib`] and [`build_library_object`] lower the program and the library to
/// relocatable objects, `garbage_collect` drops what the entry cannot reach, `link_with_archives_ram`
/// resolves the rest against the archive and places the statics window, and [`nordic_linked_image`]
/// wraps the result in the part's vector table and startup.
///
/// **What it buys, measured rather than claimed:** a program that allocates, reads a static, indexes
/// an array and calls `Console.Write` builds and runs here, and is REFUSED outright by the flat path
/// (`LowerArm(CallUnsupported)`), which resolves no call outside the program.
///
/// `corlib` and `archive` are the caller's to supply: the assembly this program was compiled
/// against, and `liblamella_runtime_support.a` built for the target's ISA. A caller with neither on
/// hand wants [`build_cortex_m`] and its limits.
#[cfg(feature = "linked")]
pub fn build_linked_cortex_m(
    cil: &[u8],
    corlib: &[u8],
    archive: &[u8],
    target: &str,
    kind: BuildKind,
) -> Result<Vec<u8>, BuildError> {
    build_linked_cortex_m_with_libraries(cil, corlib, &[], archive, target, kind)
}

/// [`build_linked_cortex_m`], with USER CLASS LIBRARIES beside the corlib -- the tier a board
/// reaches, taking a program that was factored into more than one assembly.
///
/// `libraries` are the assemblies BESIDE `corlib`, in the order the resolver should search them;
/// a cross-assembly name resolves to the FIRST declarer. One that stands before another it references
/// is searched behind it. Passing `&[]` is exactly [`build_linked_cortex_m`], which delegates here.
///
/// # Only the libraries the program references are lowered and linked
///
/// The image carries the libraries the program references, directly or through one another
/// ([`Assembly::referenced_assemblies`]), as a .NET program loads only the assemblies it
/// references. So a caller may hand over every library a program was compiled against, and a
/// library a board's assembly references is found without the program naming it.
///
/// # Why corlib is a separate parameter rather than element zero
///
/// An ordered set whose first element happened to be a user library would build an image whose
/// static initializers never run: the `.cctor` chain is threaded from corlib's presence, so corlib
/// has to be identifiable rather than merely first by convention. Keeping it its own parameter makes
/// that a type error instead of a silent one.
///
/// # Each library is lowered against the ones it references
///
/// A library object is built with references `[corlib]` and the libraries IT references, directly
/// or through one another, in the order given. The order the libraries are given in therefore
/// changes nothing a library binds to. A library built against the whole list including itself
/// would resolve its own names through a second identity for the same rows, and its own name is
/// never in its closure.
#[cfg(feature = "linked")]
pub fn build_linked_cortex_m_with_libraries(
    cil: &[u8],
    corlib: &[u8],
    libraries: &[&[u8]],
    archive: &[u8],
    target: &str,
    kind: BuildKind,
) -> Result<Vec<u8>, BuildError> {
    build_linked_cortex_m_with_board(cil, corlib, libraries, archive, target, BoardFacts::default(), kind)
}

/// [`build_linked_cortex_m_with_libraries`] for a build that names a board, with what the caller knows
/// of that board: the bus table its image carries, and the flash it has for the image ([`BoardFacts`]).
///
/// **THE BOARD's OWN FLASH AND RAM ARE THE ONLY LIMITS ON A PROGRAM'S SIZE.** An image that does not fit
/// is refused with both sizes ([`BuildError::FlashRoom`]), and so are statics that the part's RAM has no
/// room for ([`BuildError::StaticsRoom`]). Each names the largest generic instantiations, because their
/// code, descriptors and statics are what a program can most often do without.
///
/// `kind` is the program's [`BuildKind`], and the image is that kind's. An image a board is written
/// with for a debugging session is the one [`build_linked_cortex_m_debug_with_board`] describes only
/// when both are given the same kind.
#[cfg(feature = "linked")]
pub fn build_linked_cortex_m_with_board(
    cil: &[u8],
    corlib: &[u8],
    libraries: &[&[u8]],
    archive: &[u8],
    target: &str,
    board: BoardFacts<'_>,
    kind: BuildKind,
) -> Result<Vec<u8>, BuildError> {
    build_linked_part(linked_part(target)?, cil, corlib, libraries, archive, board, kind)
}

/// [`build_linked_cortex_m_with_libraries`] for an STM32 row whose image is MOVED: its vector table and
/// text linked at `code_base` rather than at the part's flash, and its main stack started from
/// `ram_top` rather than from the top of the part's band. The rest of the plan is every STM32 row's:
/// the statics from above the archive's fixed bands, and the heap everything between their end and
/// the stack's floor.
///
/// **FOR RUNNING A ROW WHERE THERE IS NO BOARD, NEVER AN IMAGE FOR ONE.** QEMU has no machine for these
/// parts, but it has their cores, and a machine whose code memory starts at `code_base` and whose RAM
/// runs from `0x2000_0000` to `ram_top` runs a row's startup and text as the part would.
///
/// A target with no STM32 row is [`BuildError::UnsupportedTarget`], and so is a `ram_top` that leaves
/// the plan no room above the archive's bands.
#[cfg(feature = "linked")]
#[allow(clippy::too_many_arguments)]
pub fn build_linked_cortex_m_moved(
    cil: &[u8],
    corlib: &[u8],
    libraries: &[&[u8]],
    archive: &[u8],
    target: &str,
    code_base: u32,
    ram_top: u32,
    kind: BuildKind,
) -> Result<Vec<u8>, BuildError> {
    if !matches!(linked_part(target)?, LinkedPart::Stm32(_)) {
        return Err(BuildError::UnsupportedTarget);
    }
    let moved = Stm32Part { flash_base: code_base, ram_top, statics_base: STM32_STATICS_BASE };
    if moved.statics_capacity().is_none() {
        return Err(BuildError::UnsupportedTarget);
    }
    build_linked_part(LinkedPart::Stm32(moved), cil, corlib, libraries, archive, BoardFacts::default(), kind)
}

/// The linked image of `cil` for `part`, as [`build_linked_cortex_m_with_board`] builds it.
#[cfg(feature = "linked")]
fn build_linked_part(
    part: LinkedPart,
    cil: &[u8],
    corlib: &[u8],
    libraries: &[&[u8]],
    archive: &[u8],
    board: BoardFacts<'_>,
    kind: BuildKind,
) -> Result<Vec<u8>, BuildError> {
    let libraries = referenced_libraries(cil, libraries)?;
    let (program_object, deferred) =
        build_linked_program_object(cil, corlib, &libraries, None, part.wide(), kind)?;
    let inputs = generic_share::LinkInputs { program: cil, corlib, libraries: &libraries };
    link_linked_image(part, &program_object, deferred, &inputs, archive, board).map(|(image, _)| image)
}

/// The libraries of `libraries` that the program `cil` references, directly or through one another
/// ([`Assembly::referenced_assemblies`]): what a linked build lowers and links beside the corlib.
///
/// They come in the order given, but a library comes behind each one that it references. The program's build reads a
/// library's generic code and its handlers with the libraries before it in this list, and a project names its libraries in any
/// order. Libraries that reference each other in a circle keep the order given.
///
/// **ONE COPY FOR BOTH LINKED ENTRY POINTS**, so the image a board is written with and the ELF a
/// debugger is given carry the same libraries.
#[cfg(feature = "linked")]
fn referenced_libraries<'a>(
    cil: &[u8],
    libraries: &[&'a [u8]],
) -> Result<Vec<&'a [u8]>, BuildError> {
    let program = read_assembly(cil)?;
    let available: Vec<Assembly> = libraries
        .iter()
        .map(|bytes| read_assembly(bytes))
        .collect::<Result<_, _>>()?;
    let taken = Assembly::referenced_assemblies(&program, &available);
    let references: Vec<Vec<usize>> =
        available.iter().map(|library| Assembly::referenced_assemblies(library, &available)).collect();
    let mut order: Vec<usize> = Vec::with_capacity(taken.len());
    while let Some(next) = taken.iter().copied().find(|library| {
        let placed = |other: &usize| {
            !taken.contains(other) || order.contains(other) || references[*other].contains(library)
        };
        !order.contains(library) && references[*library].iter().all(placed)
    }) {
        order.push(next);
    }
    debug_assert_eq!(order.len(), taken.len(), "each library that the program references is placed");
    Ok(order.into_iter().map(|position| libraries[position]).collect())
}

/// A Nordic part's RAM on the linked tier: where its main stack starts and how far down it has room,
/// where the link lays the statics, and where the heap ends. The heap starts where the link says the
/// statics end, rounded up to 8, so it is every byte the statics leave between their base and its end.
#[cfg(feature = "linked")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NordicRam {
    /// The main stack's top: the boot image's initial SP.
    initial_sp: u32,
    /// The lowest address the main stack has room for, so its reserve is `initial_sp - stack_floor`.
    stack_floor: u32,
    /// Where the link lays the statics window.
    statics_base: u32,
    /// One past the last byte the heap may hold, which is also where the statics window ends: the
    /// link refuses statics that reach it.
    heap_end: u32,
}

/// The micro:bit v2's nRF52833: 128 KiB of RAM from `0x2000_0000`.
///
/// **The main stack keeps 8 KiB directly above the worker stacks, and the statics and the heap take
/// everything above it, to the end of RAM**: the heap spans 109 KiB less the statics and any extra space for workers.
/// Below the worker stacks, `0x2000_0200` to `0x2000_2000` holds nothing.
///
/// 8 KiB is more than half again the 5 KiB the micro:bit v1 runs the same programs in, and more than
/// twice what a program that collects dozens of times was measured to reach.
///
/// **What an overflow of the main stack runs into:** the worker stacks, which hold anything only in a
/// program that started a thread; then the empty band; then the allocator's seed words, which nothing
/// reads once the heap is adopted, and the fault record; then the end of RAM, below which the part
/// maps nothing, so the next push faults and the core stops. The statics and the heap lie above the
/// stack, where an overflow cannot reach them.
#[cfg(feature = "linked")]
const NRF52833_RAM: NordicRam = NordicRam {
    initial_sp: COMPACT_WORKERS.end() + 0x2000,
    stack_floor: COMPACT_WORKERS.end(),
    statics_base: COMPACT_WORKERS.end() + 0x2000,
    heap_end: NORDIC_RAM_BASE + 0x2_0000,
};

/// The micro:bit v1's nRF51822: 16 KiB of RAM from `0x2000_0000`.
///
/// **The main stack keeps the 5 KiB above the worker stacks, to the end of RAM, and the statics and
/// the heap take everything below the worker stacks**: the statics from `0x2000_0200`, the heap from
/// their end to `0x2000_2000`, so 7.5 KiB less what the statics need.
///
/// **What an overflow of the main stack runs into:** the worker stacks, which hold anything only in a
/// program that started a thread; then the heap's top, where the collector keeps its mark bitmap, then
/// the heap's free space, then its newest objects.
#[cfg(feature = "linked")]
const NRF51822_RAM: NordicRam = NordicRam {
    initial_sp: NORDIC_RAM_BASE + 0x4000,
    stack_floor: COMPACT_WORKERS.end(),
    statics_base: NORDIC_LOW_STATICS_BASE,
    heap_end: COMPACT_WORKERS.base,
};

/// The linked tier's Nordic parts, each with its RAM plan.
///
/// **A PART IS A ROW HERE, NOT A SECOND PIPELINE.** Everything after the plan is the same for every
/// row, so a Nordic part the linked tier gains is a row and the RAM plan behind it.
#[cfg(feature = "linked")]
const NORDIC_LINKED_PARTS: &[(&str, NordicRam)] = &[("nrf52833", NRF52833_RAM), ("microbit", NRF51822_RAM)];

/// An STM32 part on the linked tier: where its flash begins, and the top of the band of SRAM its RAM
/// plan spans.
///
/// **NARROW, AS THE NORDIC ROWS ARE.** The objects are Thumb-1 and the runtime archive is the thumbv6m
/// one the micro:bits link, whose code the M4, the M7 and the M33 all run unchanged.
///
/// **ONE RAM PLAN FOR EVERY ROW, WHOSE TOP IS THE PART's, AND THE HEAP HAS ALL THE REST.** Each row's
/// band starts at `0x2000_0000`, where the archive keeps its fixed bands up to [`STM32_STATICS_BASE`].
/// The statics are laid from there, the main stack descends from [`Self::ram_top`] with
/// [`STM32_STACK_BYTES`] of room, and the heap is everything between the statics' end and the stack's
/// floor.
#[cfg(feature = "linked")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stm32Part {
    /// Where the image is loaded: its vector table, then the startup, then the text
    /// [`STM32_TEXT_OFFSET`] bytes in.
    flash_base: u32,
    /// The main stack's top: one past the last byte of the band of SRAM, from `0x2000_0000`, that the
    /// part has clocked from reset.
    ram_top: u32,
    /// First address above the reserved runtime bands.
    statics_base: u32,
}

#[cfg(feature = "linked")]
impl Stm32Part {
    /// Where the text is linked.
    fn text_base(self) -> u32 {
        self.flash_base + STM32_TEXT_OFFSET
    }

    /// The lowest address the main stack has room for, [`STM32_STACK_BYTES`] below its top: where the
    /// heap ends.
    fn stack_floor(self) -> u32 {
        self.ram_top - STM32_STACK_BYTES
    }

    /// The statics window's capacity in bytes: from [`Self::statics_base`] to the stack's floor, so the
    /// heap laid after the statics always ends below the stack. `None` for a plan whose top leaves no
    /// room above the statics' base.
    fn statics_capacity(self) -> Option<u32> {
        let room = self.ram_top.checked_sub(STM32_STACK_BYTES)?.checked_sub(self.statics_base)?;
        (room >= 8).then_some(room & !7)
    }

    /// The heap an image whose statics end at `statics_end` hands its collector, `(base, end)`: from
    /// there, rounded up to 8, to the stack's floor.
    fn heap(self, statics_end: u32) -> (u32, u32) {
        (statics_end.next_multiple_of(8), self.stack_floor())
    }
}

/// Where every STM32 row's flash begins: the image is linked and written here, and these parts boot
/// from this flash as they leave the factory. The STM32F769 reads its vector table through the flash's
/// ITCM alias at `0x0020_0000`, and the addresses in it run the same bytes from here (RM0410 2.5).
#[cfg(feature = "linked")]
const STM32_FLASH_BASE: u32 = 0x0800_0000;
/// Where an STM32 image's startup and fault handler begin, relative to the flash base: after the
/// sixteen system entries of the vector table.
#[cfg(feature = "linked")]
const STM32_STUB_OFFSET: u32 = 0x40;
/// Where an STM32 image's text begins, relative to the flash base.
#[cfg(feature = "linked")]
const STM32_TEXT_OFFSET: u32 = 0x100;
/// Where an STM32 row lays its statics: just above the bands the runtime archive fixes at the base of
/// SRAM, which are the fault record at `0x2000_0000`, the heap's seed words at `0x2000_0100` and the
/// smallest worker band. A threaded link raises this to the actual end of the stacks.
#[cfg(feature = "linked")]
const STM32_STATICS_BASE: u32 = COMPACT_WORKERS.end();
/// How much of an STM32 row's band the main stack keeps below its top: more than three times the
/// 5 KiB a micro:bit v1 runs the same programs in.
#[cfg(feature = "linked")]
const STM32_STACK_BYTES: u32 = 16 * 1024;

/// The STM32F769 (Cortex-M7): 512 KB of SRAM from `0x2000_0000`, the 128 KB DTCM followed by SRAM1 at
/// `0x2002_0000` and SRAM2 at `0x2007_C000`, all of it clocked from reset (RM0410 2.3).
#[cfg(feature = "linked")]
const STM32F769: Stm32Part = Stm32Part {
    flash_base: STM32_FLASH_BASE,
    statics_base: STM32_STATICS_BASE,
    ram_top: 0x2008_0000,
};
/// The STM32F746 (Cortex-M7): 320 KB of SRAM from `0x2000_0000`, the 64 KB DTCM followed by SRAM1 at
/// `0x2001_0000` and SRAM2 at `0x2004_C000`, up to `0x2005_0000`, where the reserved range begins
/// (RM0385 2.3 and Figure 2). All of it is clocked from reset: SRAM1 and SRAM2 have no clock enable,
/// and RCC_AHB1ENR's reset value, 0x0010 0000, sets DTCMRAMEN (RM0385 5.3.10).
#[cfg(feature = "linked")]
const STM32F746: Stm32Part = Stm32Part {
    flash_base: STM32_FLASH_BASE,
    statics_base: STM32_STATICS_BASE,
    ram_top: 0x2005_0000,
};
/// The STM32U5A5 (Cortex-M33): SRAM1, SRAM2, SRAM3 and SRAM5 run on from `0x2000_0000` to
/// `0x2027_0000`, 2,496 KB, and all four are clocked from reset (RM0456 2.3.2, 11.8.29 to 11.8.31).
#[cfg(feature = "linked")]
const STM32U5A5: Stm32Part = Stm32Part {
    flash_base: STM32_FLASH_BASE,
    statics_base: STM32_STATICS_BASE,
    ram_top: 0x2027_0000,
};
/// The STM32U585 (Cortex-M33): SRAM1, SRAM2 and SRAM3 run on from `0x2000_0000` to `0x200C_0000`,
/// 768 KB, all three clocked from reset (RM0456 2.3.2, 11.8.29 and 11.8.30).
#[cfg(feature = "linked")]
const STM32U585: Stm32Part = Stm32Part {
    flash_base: STM32_FLASH_BASE,
    statics_base: STM32_STATICS_BASE,
    ram_top: 0x200C_0000,
};
/// The STM32H747's Cortex-M7: its band is the 128 KB DTCM at `0x2000_0000` (RM0399 2.4), and it boots
/// from the flash's base, where BOOT_CM7_ADD0's factory value points (RM0399 4.4.4). The AXI SRAM at
/// `0x2400_0000` and the D2 domain's SRAMs lie outside this band.
#[cfg(feature = "linked")]
const STM32H747_CM7: Stm32Part = Stm32Part {
    flash_base: STM32_FLASH_BASE,
    statics_base: STM32_STATICS_BASE,
    ram_top: 0x2002_0000,
};

/// The linked tier's STM32 parts, each with its row. A dual-core part names its core.
#[cfg(feature = "linked")]
const STM32_LINKED_PARTS: &[(&str, Stm32Part)] = &[
    ("stm32f746", STM32F746),
    ("stm32f769", STM32F769),
    ("stm32u5a5", STM32U5A5),
    ("stm32u585", STM32U585),
    ("stm32h747-cm7", STM32H747_CM7),
];

/// A part the linked tier builds for: which boot image wraps the link, where the text is linked,
/// and how the objects are encoded.
#[cfg(feature = "linked")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkedPart {
    /// A Nordic part: the vector table at address 0, and the part's RAM plan.
    Nordic(NordicRam),
    /// The RP2350 (Cortex-M33): XIP flash at `0x1000_0000`, and objects built WIDE, as Thumb-2 --
    /// the encoding the RP2350 harness proved on silicon, and the one a far branch or a long
    /// literal needs where Thumb-1 would refuse the method.
    Rp2350,
    /// An STM32 part: the vector table at the part's flash, objects built narrow as on a Nordic
    /// part, and the RAM plan its row states.
    Stm32(Stm32Part),
}

#[cfg(feature = "linked")]
impl LinkedPart {
    /// Whether this part's objects are built as Thumb-2.
    fn wide(self) -> bool {
        matches!(self, LinkedPart::Rp2350)
    }

    /// Where the link places the text, which is also what every RAM symbol in the link is recorded
    /// relative to.
    fn text_base(self) -> u32 {
        match self {
            LinkedPart::Nordic(_) => NORDIC_TEXT_BASE,
            LinkedPart::Rp2350 => RP2350_CODE_BASE,
            LinkedPart::Stm32(part) => part.text_base(),
        }
    }

    /// Where the image is loaded: its first byte's address.
    fn image_base(self) -> u32 {
        match self {
            LinkedPart::Nordic(_) => NORDIC_IMAGE_BASE,
            LinkedPart::Rp2350 => RP2350_CODE_REGION,
            LinkedPart::Stm32(part) => part.flash_base,
        }
    }

    /// Size the stacks from the contiguous RAM the boot plan can use.
    /// The placement follows the reserved bands below the statics.
    fn workers(self) -> worker_stacks::WorkerStacks {
        use worker_stacks::{ARM_BASE, ARM_HIGH_WORKERS, ARM_WORKERS, WorkerStacks};
        let (base, top) = match self {
            Self::Nordic(ram) => (ARM_WORKERS, ram.heap_end.max(ram.initial_sp)),
            Self::Stm32(part) => (ARM_WORKERS, part.ram_top),
            Self::Rp2350 => (ARM_HIGH_WORKERS, RP2350_LINKED_SP_TOP),
        };
        WorkerStacks::new(base, top - ARM_BASE)
    }

    /// Only a retained call can start a worker. An unused declaration in
    /// a library's symbol table reserves nothing. Preserve the size of
    /// Main's stack when the whole band above the workers moves up.
    fn for_program(self, objects: &[lamella_elf::Object]) -> Self {
        let starts_threads = objects.iter().any(|obj| obj.relocations.iter().any(|r| {
            obj.symbols.get(r.symbol as usize).is_some_and(|s| s.name == "lamella_thread_start")
        }));
        if !starts_threads {
            return self;
        }
        let end = self.workers().end();
        match self {
            Self::Nordic(mut ram) => {
                let extra = end - ram.stack_floor;
                ram.stack_floor = end;
                ram.initial_sp += extra;
                ram.statics_base += extra;
                Self::Nordic(ram)
            }
            Self::Stm32(mut part) => {
                part.statics_base = end;
                Self::Stm32(part)
            }
            Self::Rp2350 => self,
        }
    }

    /// The RAM window the link lays this part's statics in, as `(base, capacity in bytes)`: the
    /// managed statics and every zero-initialized static of the runtime archive, which the startup
    /// clears and the heap is laid above.
    fn statics_window(self) -> (u32, u32) {
        match self {
            LinkedPart::Nordic(ram) => (ram.statics_base, ram.heap_end - ram.statics_base),
            LinkedPart::Rp2350 => (
                RP2350_STATICS_BASE,
                RP2350_STACK_FLOOR - RP2350_STATICS_BASE,
            ),
            LinkedPart::Stm32(part) => (part.statics_base, part.statics_capacity().unwrap_or(0)),
        }
    }
}

/// Whether the linked tier has an image plan for `target`: the RP2350, a Nordic part, or an STM32 row.
#[cfg(feature = "linked")]
#[must_use]
pub fn links(target: &str) -> bool {
    linked_part(target).is_ok()
}

/// The part `target` names, or [`BuildError::UnsupportedTarget`] for a target the linked tier has no
/// row for.
///
/// Asked BEFORE any object is built, so an unsupported target is the answer even for a program
/// that would also have failed to lower.
#[cfg(feature = "linked")]
fn linked_part(target: &str) -> Result<LinkedPart, BuildError> {
    if target == "rp2350" {
        return Ok(LinkedPart::Rp2350);
    }
    if let Some(&(_, part)) = STM32_LINKED_PARTS.iter().find(|(name, _)| *name == target) {
        return Ok(LinkedPart::Stm32(part));
    }
    NORDIC_LINKED_PARTS
        .iter()
        .find(|(part, _)| *part == target)
        .map(|&(_, ram)| LinkedPart::Nordic(ram))
        .ok_or(BuildError::UnsupportedTarget)
}

/// The symbol a board's bus table is laid at, which the runtime-support archive's two lookups read.
/// The archive defines it too, as a WEAK one-word default with no table header, so an image built
/// with no table links and every bus reads as absent.
#[cfg(feature = "linked")]
pub const BOARD_BUSES_SYMBOL: &str = "lamella_board_buses";

/// What a build that names a board knows of it. The default is a build that names none.
#[cfg(feature = "linked")]
#[derive(Clone, Copy, Debug, Default)]
pub struct BoardFacts<'a> {
    /// The board's bus table, laid into the image at [`BOARD_BUSES_SYMBOL`]: the table
    /// `Lamella.Hardware.BoardBuses` reads for `System.Device`'s factories. `None` lays nothing, and the
    /// runtime-support archive's one-word default then reads as no table, so every bus is absent.
    ///
    /// The table is checked as the bake checks the one it writes into an image, and a table that fails is
    /// [`BuildError::BoardBusTable`].
    pub buses: Option<&'a [u32]>,
    /// The bytes of flash the board has for the image: its flash, less a bootloader that stays there. A
    /// larger image is refused ([`BuildError::FlashRoom`]). `None` where the caller knows no size, and
    /// then nothing is compared.
    pub flash_room: Option<u32>,
}

/// The bus table `words`, checked, as a relocatable object defining [`BOARD_BUSES_SYMBOL`]: a
/// STRONG global data symbol over the words, little-endian, in a read-only allocated section of its
/// own (`.rodata.lamella_board_buses`), aligned to a word. Strong, so it wins over the archive's weak
/// default at the link; read-only and allocated, so it is laid with the code, in flash.
///
/// The check is the one the bake and the interpreter make (`lamella_board_buses::check`), so the
/// archive's lookups, which read the symbol with no length beside it, only ever walk a table whose
/// header and rows describe it.
#[cfg(feature = "linked")]
fn board_buses_object(words: &[u32]) -> Result<lamella_elf::Object, BuildError> {
    const SHF_ALLOC: u32 = 0x2;
    lamella_board_buses::check(words).map_err(BuildError::BoardBusTable)?;
    let data: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let object = lamella_elf::write_relocatable_object_with_sections(
        lamella_elf::Machine::Arm,
        &[],
        &[lamella_elf::Symbol {
            name: BOARD_BUSES_SYMBOL,
            value: 0,
            size: data.len() as u32,
            binding: lamella_elf::Binding::Global,
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::InSection(0),
        }],
        &[],
        &[lamella_elf::Section {
            name: ".rodata.lamella_board_buses",
            flags: SHF_ALLOC,
            addralign: 4,
            data: &data,
            relocations: &[],
        }],
    );
    lamella_elf::read_object(&object).map_err(|e| BuildError::ObjectRead(alloc::format!("{e:?}")))
}

/// Links the lowered object of the PROGRAM of `inputs` into `part`'s boot image: corlib's object and each
/// user library's beside it, the runtime-support `archive` on demand, dead-stripped, linked at the
/// part's text base and wrapped by [`nordic_linked_image`], [`rp2350_linked_image`] or
/// [`stm32_linked_image`]. Returns the image and the link it was cut from.
///
/// `deferred` is what [`build_linked_program_object`] deferred while building the program object,
/// and the link refuses it on the same terms as the libraries' own ([`reachable_objects`]).
///
/// **ONE PIPELINE, FOR THE IMAGE THAT SHIPS AND THE ONE THAT IS DEBUGGED.** The callers differ only
/// in how the program object was built, so everything after that is here once -- and a caller that
/// wants the link's debug sections takes them from the same link as the bytes.
///
/// `board` is what the caller knows of the board: its bus table is laid by [`board_buses_object`], and an
/// image larger than the flash it has is refused here.
#[cfg(feature = "linked")]
fn link_linked_image(
    part: LinkedPart,
    program_object: &[u8],
    deferred: Vec<DeferredBody>,
    inputs: &generic_share::LinkInputs<'_>,
    archive: &[u8],
    board: BoardFacts<'_>,
) -> Result<(Vec<u8>, lamella_linker::LinkedImage), BuildError> {
    let mut trimmed =
        reachable_objects(program_object, deferred, inputs.corlib, inputs.libraries, part.wide())?;
    inputs.refuse_a_shared_handle(&trimmed)?;
    let part = part.for_program(&trimmed);
    if let Some(words) = board.buses {
        trimmed.push(board_buses_object(words)?);
    }
    let support = lamella_elf::read_archive(archive)
        .map_err(|e| BuildError::ObjectRead(alloc::format!("{e:?}")))?;
    let mut linked = link_part_image(part, &trimmed, &[support], LINKED_ENTRY_SYMBOL).map_err(|error| {
        match error {
            lamella_linker::LinkError::StaticsOverflow { needed, cap } => BuildError::StaticsRoom {
                needed,
                room: cap,
                generics: inputs.share_of_statics(&trimmed),
            },
            lamella_linker::LinkError::DuplicateSymbol(symbol) => match inputs.type_behind(&symbol) {
                Some((name, first, second)) => BuildError::TwoTypesOfOneName { name, first, second },
                None => BuildError::Link(lamella_linker::LinkError::DuplicateSymbol(symbol)),
            },
            other => BuildError::Link(other),
        }
    })?;
    install_heap_failure_reporter(&mut linked, part.text_base());
    let mut statics_end = linked_statics_end(&linked, part.text_base());
    if let Some(run) = network_run(part, &linked)? {
        install_network_run(&mut linked, part.text_base(), run);
        statics_end = Some(run.memory + run.bytes);
    }
    let board_init = linked_board_init(&linked, part.text_base());
    let console = linked_console(&linked, part.text_base());
    let image = match part {
        LinkedPart::Nordic(ram) => nordic_linked_image(
            ram,
            linked.entry_offset,
            &linked.text,
            statics_end,
            board_init,
            console,
        ),
        LinkedPart::Rp2350 => rp2350_linked_image(
            linked.entry_offset,
            &linked.text,
            statics_end.unwrap_or(RP2350_STATICS_BASE),
            board_init,
            linked_data_run(&linked, part.text_base()),
            console,
        ),
        LinkedPart::Stm32(stm32) => stm32_linked_image(
            stm32,
            linked.entry_offset,
            &linked.text,
            statics_end.map_or(stm32.statics_base, |end| end.max(stm32.statics_base)),
            board_init,
            console,
        ),
    };
    let needed = u32::try_from(image.len()).unwrap_or(u32::MAX);
    if let Some(room) = board.flash_room
        && needed > room
    {
        let generics = inputs.share_of_image(&trimmed, &linked);
        return Err(BuildError::FlashRoom { needed, room, generics });
    }
    Ok((image, linked))
}

/// Wraps the managed entry when the image carries the allocator's failure record.
/// Keeping the wrapper after the text leaves the fixed reset stub and its literals in place.
#[cfg(feature = "linked")]
fn install_heap_failure_reporter(image: &mut lamella_linker::LinkedImage, text_base: u32) {
    use lamella_asm_arm32::{Encoder, Reg};
    let mut enc = Encoder::new();
    let entry = enc.new_label();
    enc.push_registers(1 << 4, true);
    enc.ldr_literal(Reg::R2, entry).unwrap();
    enc.blx(Reg::R2);
    if !crate::arm32::emit_unhandled_heap_failure(&mut enc, &image.symbols, text_base) {
        return;
    }
    enc.pop_registers(1 << 4, true);
    enc.align_to_word();
    enc.bind_label(entry);
    enc.emit_word((text_base + image.entry_offset) | 1);
    let offset = image.text.len().next_multiple_of(4);
    image.text.resize(offset, 0);
    image.text.extend_from_slice(&enc.finish().expect("heap failure reporter assembles").bytes);
    image.entry_offset = offset as u32;
}

/// How an image enters a program that uses the network ([`network_run`]).
#[cfg(feature = "linked")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NetworkRun {
    /// The address of the archive's function that starts the network, runs the program and ends the network.
    function: u32,
    /// Where the network's memory starts.
    memory: u32,
    /// How many bytes it has.
    bytes: u32,
}

/// The function that the image enters its program through, and the memory of its network
/// ([`NETWORK_MEMORY_BYTES`], and [`TLS_MEMORY_BYTES`] with a TLS engine), or `None` for an image without a
/// network of its own. The memory lies above everything that the link laid in RAM, on 16 bytes.
///
/// **THE LINK DECIDES WHICH PROGRAMS GET A NETWORK**, and it says so by what it kept. The function that
/// starts the network ([`NETWORK_RUN_SYMBOL`]) is no root of the link. Only the archive's calls that
/// open a socket or look up a name refer to it, so the link of a program that makes none of them does
/// not keep it, and that program's heap has all the RAM it would have without a network in the archive.
/// The one that starts a TLS engine too ([`TLS_RUN_SYMBOL`]) is kept the same way, by the calls that begin a
/// TLS session. `HttpWebRequest` makes them for an `https` address, so a program that uses that class keeps
/// the engine whatever address it asks for.
///
/// **THE MEMORY IS THE IMAGE's AND NOT A STATIC OF THE ARCHIVE**, because a link keeps the zeroed RAM of
/// every object it pulls, whole, and the object that held the static would be one of them in every image.
///
/// A part whose RAM has no room for it between the statics and the heap's end is refused
/// ([`BuildError::NetworkMemory`]).
#[cfg(feature = "linked")]
fn network_run(part: LinkedPart, linked: &lamella_linker::LinkedImage) -> Result<Option<NetworkRun>, BuildError> {
    let text_base = part.text_base();
    let (function, bytes) = match (
        linked_function(linked, text_base, TLS_RUN_SYMBOL),
        linked_function(linked, text_base, NETWORK_RUN_SYMBOL),
    ) {
        (Some(function), _) => (function, NETWORK_MEMORY_BYTES + TLS_MEMORY_BYTES),
        (None, Some(function)) => (function, NETWORK_MEMORY_BYTES),
        (None, None) => return Ok(None),
    };
    let (window, capacity) = part.statics_window();
    let laid_end = linked_statics_end(linked, text_base)
        .into_iter()
        .chain(linked_data_run(linked, text_base).map(|run| run.end))
        .fold(window, u32::max);
    let memory = laid_end.next_multiple_of(16);
    let room = (window + capacity).saturating_sub(memory);
    if room < bytes {
        return Err(BuildError::NetworkMemory { needed: bytes, room });
    }
    Ok(Some(NetworkRun { function, memory, bytes }))
}

/// Enters the program through the function that runs it with the image's network ([`network_run`]): the
/// entry becomes a jump to that function, laid after the text, with three arguments: the program's entry,
/// and the address and the length of the network's memory. The jump leaves the return address as the
/// startup set it, so the function returns to the startup with the program's result.
#[cfg(feature = "linked")]
fn install_network_run(image: &mut lamella_linker::LinkedImage, text_base: u32, run: NetworkRun) {
    use lamella_asm_arm32::{Encoder, Reg};
    let mut enc = Encoder::new();
    let words = [
        (Reg::R0, (text_base + image.entry_offset) | 1),
        (Reg::R1, run.memory),
        (Reg::R2, run.bytes),
        (Reg::R3, run.function),
    ];
    let labels = words.map(|(register, _)| {
        let label = enc.new_label();
        enc.ldr_literal(register, label).unwrap();
        label
    });
    enc.bx(Reg::R3);
    enc.align_to_word();
    for (label, (_, word)) in labels.into_iter().zip(words) {
        enc.bind_label(label);
        enc.emit_word(word);
    }
    let offset = image.text.len().next_multiple_of(4);
    image.text.resize(offset, 0);
    image.text.extend_from_slice(&enc.finish().expect("the network's entry assembles").bytes);
    image.entry_offset = offset as u32;
}

/// Where a link laid its initialized RAM data: the run's bytes in flash, and the RAM it runs at.
#[cfg(feature = "linked")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DataRun {
    /// The flash address of the run's first byte.
    load: u32,
    /// The RAM address the run starts at, word-aligned.
    start: u32,
    /// The RAM address just past the run, word-aligned.
    end: u32,
}

/// The data run THIS link laid out, as absolute addresses, or `None` for a link that laid none --
/// every link whose objects carry no initialized RAM data. `text_base` is the part's, because every
/// symbol in a link is recorded relative to it.
#[cfg(feature = "linked")]
fn linked_data_run(linked: &lamella_linker::LinkedImage, text_base: u32) -> Option<DataRun> {
    let at = |name: &str| {
        linked
            .symbols
            .iter()
            .find(|(symbol, _)| symbol == name)
            .map(|&(_, offset)| offset.wrapping_add(text_base))
    };
    Some(DataRun {
        load: at(lamella_elf::DATA_LOAD_SYMBOL)?,
        start: at(lamella_elf::DATA_START_SYMBOL)?,
        end: at(lamella_elf::DATA_END_SYMBOL)?,
    })
}

/// The routine an RP2350 startup calls to copy a link's data run into RAM: `[run.load, ..)` to
/// `[run.start, run.end)` a word at a time, then a `dsb` and an `isb`, so the run's code is fetched
/// from the copy, then `bx lr`. It clobbers R0 to R3 and keeps its three addresses in a literal pool
/// of its own, so it runs wherever it is laid on a word.
///
/// **A ROUTINE OF ITS OWN, BECAUSE THE STARTUP HAS NO ROOM FOR THE LOOP.** The startup is assembled
/// into the fixed space between the IMAGE_DEF block and the text, which a board build's startup
/// nearly fills: the loop with its three addresses does not fit there, and a call to it does.
#[cfg(feature = "linked")]
fn rp2350_data_copy_routine(run: DataRun) -> Vec<u8> {
    use lamella_asm_arm32::{Cond, Encoder, Reg};
    let mut enc = Encoder::new();
    let load_word = enc.new_label();
    let start_word = enc.new_label();
    let end_word = enc.new_label();
    enc.ldr_literal(Reg::R1, load_word).unwrap();
    enc.ldr_literal(Reg::R2, start_word).unwrap();
    enc.ldr_literal(Reg::R3, end_word).unwrap();
    let copy = enc.new_label();
    enc.bind_label(copy);
    enc.ldr_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.adds_imm8(Reg::R1, 4).unwrap();
    enc.str_imm(Reg::R0, Reg::R2, 0).unwrap();
    enc.adds_imm8(Reg::R2, 4).unwrap();
    enc.cmp_reg(Reg::R2, Reg::R3).unwrap();
    enc.b_cond(Cond::CarryClear, copy);
    
    enc.emit_thumb32(0xF3BF, 0x8F4F);
    enc.emit_thumb32(0xF3BF, 0x8F6F);
    enc.bx(Reg::LR);
    enc.align_to_word();
    for (label, word) in [
        (load_word, run.load),
        (start_word, run.start),
        (end_word, run.end),
    ] {
        enc.bind_label(label);
        enc.emit_word(word);
    }
    enc.finish().expect("the RP2350 data copy assembles").bytes
}

/// The address a startup calls to run the board's startup hook ([`BOARD_INIT_SYMBOL`]), with the
/// Thumb bit set, or `None` for a link that kept none, which is every link but a board build's.
/// `text_base` is the part's, because the link records a function as its offset into the text.
#[cfg(feature = "linked")]
fn linked_board_init(linked: &lamella_linker::LinkedImage, text_base: u32) -> Option<u32> {
    linked_function(linked, text_base, BOARD_INIT_SYMBOL)
}

/// The address of `name`, a function the link kept, with the Thumb bit set, or `None` for a link that
/// kept none. `text_base` is the part's, because the link records a function as its offset into the
/// text.
#[cfg(feature = "linked")]
fn linked_function(linked: &lamella_linker::LinkedImage, text_base: u32, name: &str) -> Option<u32> {
    linked
        .symbols
        .iter()
        .find(|(symbol, _)| symbol == name)
        .map(|&(_, offset)| (text_base + offset) | 1)
}

/// The address of `name`, an object the link laid in RAM, or `None` for a link that laid none. The link
/// records a RAM object as its address less the text base, so the sum wraps back to the address.
#[cfg(feature = "linked")]
fn linked_data(linked: &lamella_linker::LinkedImage, text_base: u32, name: &str) -> Option<u32> {
    linked
        .symbols
        .iter()
        .find(|(symbol, _)| symbol == name)
        .map(|&(_, offset)| text_base.wrapping_add(offset))
}

/// What a linked startup needs to arm and end the console ring, found in the link: present only when
/// the link kept the ring and both of its hooks, which is a link whose runtime archive was built with
/// `console-memory`. Without it the startup is byte for byte the one it always was.
#[cfg(feature = "linked")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConsoleHooks {
    /// The arm hook ([`CONSOLE_ARM_SYMBOL`]), with the Thumb bit set.
    arm: u32,
    /// The finish hook ([`CONSOLE_FINISH_SYMBOL`]), with the Thumb bit set.
    finish: u32,
    /// The ring itself, which a fault ends with stores of its own ([`emit_fault_handler`]).
    ring: u32,
    /// The in-flight exception word ([`lamella_elf::EH_TAG_SYMBOL`]), whose value the finish hook is
    /// given; `None` for a link that laid none, where no exception can be in flight.
    exception_word: Option<u32>,
}

/// The console ring's hooks in `linked` ([`ConsoleHooks`]), or `None` when the link kept no ring.
#[cfg(feature = "linked")]
fn linked_console(
    linked: &lamella_linker::LinkedImage,
    text_base: u32,
) -> Option<ConsoleHooks> {
    Some(ConsoleHooks {
        arm: linked_function(linked, text_base, CONSOLE_ARM_SYMBOL)?,
        finish: linked_function(linked, text_base, CONSOLE_FINISH_SYMBOL)?,
        ring: linked_data(linked, text_base, lamella_console_ring::SYMBOL)?,
        exception_word: linked_data(linked, text_base, lamella_elf::EH_TAG_SYMBOL),
    })
}

/// Emits the call to the console ring's arm hook, and returns the literal the call loads for the
/// caller to place in its pool.
///
/// **THE CALLER PLACES IT AFTER THE CLEAR AND BEFORE THE BOARD's HOOK.** The ring is a zero-initialized
/// static, so a clear after the call would unarm it; and arming before the board's hook means a hook
/// that faults or never returns is still read as this run's.
#[cfg(feature = "linked")]
fn emit_console_arm_call(
    enc: &mut lamella_asm_arm32::Encoder,
    console: &ConsoleHooks,
) -> (lamella_asm_arm32::Label, u32) {
    use lamella_asm_arm32::Reg;
    let arm_word = enc.new_label();
    enc.ldr_literal(Reg::R0, arm_word).unwrap();
    enc.blx(Reg::R0);
    (arm_word, console.arm)
}

/// Emits the call to the console ring's finish hook once the entry point has returned with its result
/// in R0, and returns the literals the call loads for the caller to place in its pool.
///
/// R0 carries the startup's process status. R1 carries the in-flight exception word, or zero
/// when the link has no exception word. The hook returns the status it recorded in the ring.
#[cfg(feature = "linked")]
fn emit_console_finish_call(
    enc: &mut lamella_asm_arm32::Encoder,
    console: &ConsoleHooks,
) -> Vec<(lamella_asm_arm32::Label, u32)> {
    use lamella_asm_arm32::Reg;
    let mut pool = Vec::new();
    match console.exception_word {
        Some(address) => {
            let word = enc.new_label();
            enc.ldr_literal(Reg::R1, word).unwrap();
            enc.ldr_imm(Reg::R1, Reg::R1, 0).unwrap();
            pool.push((word, address));
        }
        None => enc.movs_imm(Reg::R1, 0).unwrap(),
    }
    let finish_word = enc.new_label();
    enc.ldr_literal(Reg::R2, finish_word).unwrap();
    enc.blx(Reg::R2);
    pool.push((finish_word, console.finish));
    pool
}

/// Emits the call to the board's startup hook at `hook`, the address [`linked_board_init`] found,
/// and returns the literal the call loads for the caller to place in its pool. With no hook it emits
/// nothing, so the startup is byte for byte the one an image without a board gets.
///
/// **ONE COPY FOR EVERY LINKED STARTUP**, for the reason [`emit_zero_band`] is one: a part that gains
/// a board build gets the call from here, not from whichever startup first needed it.
///
/// **THE CALLER PLACES IT AFTER THE CLEAR AND BEFORE THE ENTRY.** A hook may keep its state in
/// zero-initialized statics, which live in the band the clear zeroes, so a clear after the call
/// would undo what the hook had just set up. And the program's first line runs on the clocks the
/// hook applied.
#[cfg(feature = "linked")]
fn emit_board_init_call(
    enc: &mut lamella_asm_arm32::Encoder,
    hook: Option<u32>,
) -> Option<(lamella_asm_arm32::Label, u32)> {
    use lamella_asm_arm32::Reg;
    let hook = hook?;
    let hook_word = enc.new_label();
    enc.ldr_literal(Reg::R0, hook_word).unwrap();
    enc.blx(Reg::R0);
    Some((hook_word, hook))
}

/// The program's object with corlib's and each user library's beside it, dead-stripped to what the
/// entry reaches -- or the refusal naming a library method the program can reach whose body this
/// build could not produce ([`BuildError::UnlowerableMethodReached`]). `deferred` is the program
/// object's own deferred list.
///
/// **THE LIBRARIES ARE BUILT DEFERRING, BECAUSE THIS IS WHERE THE QUESTION HAS AN ANSWER.** A library
/// method this build cannot lower is emitted as a trap ([`build_library_object_deferring`]), and the
/// dead-strip then says whether the program reaches it. Refusing the library outright instead would
/// refuse every program that references it for a method most of them never call.
///
/// The answer is final at this dead-strip. The product link is handed these trimmed objects, so a trap
/// dropped here cannot come back, and it trims again from the same entry, so a trap kept here is kept
/// there too.
#[cfg(feature = "linked")]
fn reachable_objects(
    program_object: &[u8],
    mut deferred: Vec<DeferredBody>,
    corlib: &[u8],
    libraries: &[&[u8]],
    wide: bool,
) -> Result<Vec<lamella_elf::Object>, BuildError> {
    let read = |bytes: &[u8]| {
        lamella_elf::read_object(bytes).map_err(|e| BuildError::ObjectRead(alloc::format!("{e:?}")))
    };
    let (corlib_object, corlib_deferred, mut seam_edges) =
        build_library_object_deferring(corlib, &[], wide)?;
    deferred.extend(corlib_deferred);
    let mut objects = alloc::vec![read(program_object)?, read(&corlib_object)?];
    for (index, library) in libraries.iter().enumerate() {
        let mut references = alloc::vec![corlib];
        references.extend_from_slice(&libraries[..index]);
        references.extend_from_slice(&libraries[index + 1..]);
        let (object, library_deferred, library_edges) =
            build_library_object_deferring(library, &references, wide)?;
        objects.push(read(&object)?);
        deferred.extend(library_deferred);
        seam_edges.extend(library_edges);
    }
    let trimmed = lamella_linker::garbage_collect(&objects, LINKED_ENTRY_SYMBOL);
    refuse_reached_deferred_bodies(&trimmed, &deferred)?;
    let reached = lamella_linker::reachable_without_table_slots(&objects, LINKED_ENTRY_SYMBOL);
    refuse_reached_silent_seam_edges(&reached, &seam_edges)?;
    Ok(trimmed)
}

/// Refuses a link whose program reaches the caller of a library's own call into one of its silent
/// seams, naming the first such caller and seam and counting them: the program reaches a
/// placeholder that answers a constant through the library's own code, which no single assembly's
/// build can see, because a library is built before the program that decides what it reaches.
/// `reached` is `lamella_linker::reachable_without_table_slots` of the same objects and entry
/// as the dead-strip.
///
/// Neither a seam nor a caller reached only through a vtable or itable slot is refused here: the
/// walk follows no table entry. The dead-strip drops one no kept function dispatches through, so a
/// slot a program never calls neither keeps nor refuses anything; a slot it does call can still
/// reach a seam this does not count.
///
/// Public, so that a build which links the objects itself asks the same question of the edges
/// [`build_library_object_with_seam_edges`] or [`build_library_object_riscv_with_seam_edges`]
/// returns, with `reached` walked over its own objects from its own entry.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
pub fn refuse_reached_silent_seam_edges(
    reached: &alloc::collections::BTreeSet<alloc::string::String>,
    edges: &[LibrarySeamEdge],
) -> Result<(), BuildError> {
    let callers: Vec<&LibrarySeamEdge> = edges
        .iter()
        .filter(|edge| reached.contains(edge.symbol.as_str()))
        .collect();
    match callers.first() {
        Some(first) => Err(BuildError::SilentSeamCallEdge {
            caller: first.caller.clone(),
            seam: first.seam.clone(),
            total: callers.len(),
        }),
        None => Ok(()),
    }
}

/// Refuses a dead-stripped link that still defines a deferred method's symbol, naming the first such
/// method and counting them.
///
/// **A METHOD THAT USES AN ASSEMBLY THE BUILD WAS NOT GIVEN IS NAMED FIRST**
/// ([`BuildError::UnsuppliedLibraryReference`]), whatever else the program reaches: the reader can
/// supply the assembly, and every method it was missing from may then lower.
#[cfg(feature = "linked")]
fn refuse_reached_deferred_bodies(
    trimmed: &[lamella_elf::Object],
    deferred: &[DeferredBody],
) -> Result<(), BuildError> {
    let kept: alloc::collections::BTreeSet<&str> = trimmed
        .iter()
        .flat_map(|object| &object.symbols)
        .filter(|symbol| symbol.defined)
        .map(|symbol| symbol.name.as_str())
        .collect();
    let reached: Vec<&DeferredBody> = deferred
        .iter()
        .filter(|body| kept.contains(body.symbol.as_str()))
        .collect();
    let unsupplied: Vec<&DeferredBody> = reached
        .iter()
        .copied()
        .filter(|body| !body.unsupplied.is_empty())
        .collect();
    if let Some(first) = unsupplied.first() {
        return Err(BuildError::UnsuppliedLibraryReference {
            method: first.method.clone(),
            missing: first.unsupplied.clone(),
            total: unsupplied.len(),
        });
    }
    match reached.first() {
        Some(first) => Err(BuildError::UnlowerableMethodReached {
            method: first.method.clone(),
            reason: first.reason.clone(),
            total: reached.len(),
        }),
        None => Ok(()),
    }
}

/// Where the statics end as THIS link laid them out -- an absolute address rounded up to a word, or
/// `None` for a link that placed no statics -- which each part's startup clears up to. `text_base` is
/// the part's, because every RAM symbol in a link is recorded relative to it.
///
/// **THE LINKER REPORTS THE EXTENT, SO THE STARTUP DOES NOT RESTATE IT.** Everything the image keeps
/// in RAM between the heap and the stack is placed by the linker -- the managed statics and every
/// zero-initialized static of the runtime archive -- and the linker brackets all of it with
/// [`lamella_elf::STATICS_END_SYMBOL`]. A band written here by hand would have to be kept in step
/// with the archive by reading its source. A link that placed no statics at all defines no end, and
/// then the heap band is the whole of what needs clearing.
#[cfg(feature = "linked")]
fn linked_statics_end(linked: &lamella_linker::LinkedImage, text_base: u32) -> Option<u32> {
    linked
        .symbols
        .iter()
        .find(|(name, _)| name == lamella_elf::STATICS_END_SYMBOL)
        .map(|(_, value)| value.wrapping_add(text_base))
        .map(|end| end.next_multiple_of(4))
}

/// Where a Nordic boot image is loaded: its vector table is the bottom of flash, which is address
/// zero on every part in [`NORDIC_LINKED_PARTS`].
#[cfg(feature = "linked")]
const NORDIC_IMAGE_BASE: u32 = 0;

/// [`build_linked_cortex_m_with_libraries`], carrying the program's debug information: an ELF whose
/// loaded bytes are the image that gets flashed, and whose `.debug_*` sections describe them.
///
/// **THE PRODUCT'S OWN PIPELINE, SO THE DEBUG INFORMATION DESCRIBES THE IMAGE IT ARRIVES WITH.** The
/// program object is the one the product builds with its debug sections added, and it is linked by
/// the same [`link_linked_image`] -- so the debug information is relocated by the link that placed
/// the code, and every address it names is an address in the image. A table built while lowering
/// could not promise that: the link moves code and drops what nothing reaches.
///
/// `pdb` is the Portable PDB the program was compiled with, which names each method's source. Only
/// the PROGRAM is described. Corlib and the libraries beside it are linked as the product links them
/// and carry no debug information of their own.
///
/// The ELF's entry is the program's entry function, not the boot image's reset handler: the file is
/// read by a debugger, which wants the method the program starts in, and the part boots from the
/// vector table the image carries either way.
#[cfg(feature = "linked")]
pub fn build_linked_cortex_m_debug(
    cil: &[u8],
    pdb: &lamella_metadata::PortablePdb,
    corlib: &[u8],
    libraries: &[&[u8]],
    archive: &[u8],
    target: &str,
    kind: BuildKind,
) -> Result<Vec<u8>, BuildError> {
    build_linked_cortex_m_debug_with_board(
        cil,
        pdb,
        corlib,
        libraries,
        archive,
        target,
        BoardFacts::default(),
        kind,
    )
}

/// [`build_linked_cortex_m_debug`] for a build that names a board, with what the caller knows of it, as
/// [`build_linked_cortex_m_with_board`] takes it -- so the ELF a debugger reads is cut from the
/// same link as the image the board is written with, when both are given the same `kind`.
///
/// A [`BuildKind::Debug`] ELF describes every parameter and named local of the program's methods at
/// every place a debugger can stop in them, and gives every sequence point an address; a
/// [`BuildKind::Release`] ELF describes the optimized image, where a value kept in a register has
/// no location.
#[cfg(feature = "linked")]
#[allow(clippy::too_many_arguments)]
pub fn build_linked_cortex_m_debug_with_board(
    cil: &[u8],
    pdb: &lamella_metadata::PortablePdb,
    corlib: &[u8],
    libraries: &[&[u8]],
    archive: &[u8],
    target: &str,
    board: BoardFacts<'_>,
    kind: BuildKind,
) -> Result<Vec<u8>, BuildError> {
    let part = linked_part(target)?;
    let libraries = referenced_libraries(cil, libraries)?;
    let (program_object, deferred) =
        build_linked_program_object(cil, corlib, &libraries, Some(pdb), part.wide(), kind)?;
    let inputs = generic_share::LinkInputs { program: cil, corlib, libraries: &libraries };
    let (image, linked) = link_linked_image(part, &program_object, deferred, &inputs, archive, board)?;
    let program = lamella_elf::read_object(&program_object)
        .map_err(|e| BuildError::ObjectRead(alloc::format!("{e:?}")))?;
    let sections: Vec<(&str, &[u8])> = linked
        .debug_sections
        .iter()
        .filter_map(|(name, bytes)| {
            let own = program.sections.iter().find(|section| section.name == *name)?;
            Some((name.as_str(), bytes.get(..own.data.len())?))
        })
        .collect();
    let objects = console_ring(&linked.symbols, archive, part.text_base())?;
    Ok(debug_executable(part, &image, linked.entry_offset, &sections, &objects))
}

/// The debug ELF of a linked image of `part`: `image` loaded at the part's image base, its entry
/// `entry_offset` bytes into the linked text, `sections` the program's debug information, and
/// `objects` the data objects it names.
#[cfg(feature = "linked")]
fn debug_executable(
    part: LinkedPart,
    image: &[u8],
    entry_offset: u32,
    sections: &[(&str, &[u8])],
    objects: &[lamella_elf::NamedObject<'_>],
) -> Vec<u8> {
    let entry_from_image = part.text_base() - part.image_base() + entry_offset;
    lamella_elf::write_debuggable_executable_with_objects(
        lamella_elf::Machine::Arm,
        image,
        entry_from_image,
        part.image_base(),
        true,
        sections,
        objects,
    )
}

/// The symbol a Lamella image's console ring is linked under: the RAM a reader of the running image
/// follows the program's console and its end in, without halting the board.
#[cfg(feature = "linked")]
const CONSOLE_RING_SYMBOL: &str = "__lamella_console_log";

/// The section the debug ELF describes the console ring's memory with.
#[cfg(feature = "linked")]
const CONSOLE_RING_SECTION: &str = ".lamella_console_log";

/// The console ring, named for the debug ELF, when the link defined one; none otherwise.
///
/// Its address is the link's: `symbols` holds every global the link defined as its address less
/// `text_base`. Its size is the `st_size` the runtime support archive gives it, since the link keeps
/// no sizes; a reader bounds the ring's own header by it.
///
/// # Errors
/// An archive that does not read, which the link has already read once.
#[cfg(feature = "linked")]
fn console_ring(
    symbols: &[(alloc::string::String, u32)],
    archive: &[u8],
    text_base: u32,
) -> Result<Vec<lamella_elf::NamedObject<'static>>, BuildError> {
    let Some(address) = linked_address(symbols, CONSOLE_RING_SYMBOL, text_base) else {
        return Ok(Vec::new());
    };
    let support = lamella_elf::read_archive(archive).map_err(|e| BuildError::ObjectRead(alloc::format!("{e:?}")))?;
    let size = support
        .members
        .iter()
        .flat_map(|member| member.object.symbols.iter())
        .find(|symbol| symbol.defined && symbol.name == CONSOLE_RING_SYMBOL)
        .map_or(0, |symbol| symbol.size);
    Ok(vec![lamella_elf::NamedObject { name: CONSOLE_RING_SYMBOL, section: CONSOLE_RING_SECTION, address, size }])
}

/// The address the link gave the global `name`, from its `symbols` and the `text_base` it linked at.
#[cfg(feature = "linked")]
fn linked_address(symbols: &[(alloc::string::String, u32)], name: &str, text_base: u32) -> Option<u32> {
    symbols.iter().find(|(defined, _)| defined == name).map(|(_, recorded)| recorded.wrapping_add(text_base))
}

/// THE PRODUCT LINK, AND IT IS STATED HERE ONCE SO THAT NOTHING CAN STATE IT A SECOND TIME.
///
/// Every tier that produces a flashable Cortex-M image reaches the linker through this function,
/// and so does the tool that records the size ledger's shipping row. A caller that reached
/// [`lamella_linker`] directly would be stating a second opinion about what the product does, and
/// the two can then disagree with nothing saying so. A caller of this function cannot drift from
/// the product, because it IS the product.
///
/// **A ROW THAT TRACKS THE DEVICE BY AGREEING WITH IT IS NOT TRACKING THE DEVICE.** The ledger's
/// `text_gc` row carries the same bytes as this path whenever the statics window below is also the
/// linker's ARM default. That agreement is a property of the current RAM plan, not a guarantee,
/// and nothing would report its loss.
///
/// `target` names the part, as [`build_linked_cortex_m_with_libraries`] takes it, and the part
/// decides both where the text is linked and the STATICS WINDOW. Neither is the caller's: they are
/// the product's RAM plan for that part, and a ledger that passed its own copy of them would be the
/// same second opinion one argument further in. A target the linked tier has no row for is
/// [`BuildError::UnsupportedTarget`].
///
/// **THE BOARD'S STARTUP HOOK IS A ROOT OF THIS LINK** ([`BOARD_INIT_SYMBOL`]), and so are the
/// console ring's two hooks ([`CONSOLE_ARM_SYMBOL`], [`CONSOLE_FINISH_SYMBOL`]). Only the startup
/// calls them, and the startup is assembled around the link rather than linked, so nothing the link
/// sees references them: without the roots, the archive would never be searched for them, and the
/// dead-strip would drop them. An archive that defines none of them links exactly as it did.
#[cfg(feature = "linked")]
pub fn link_product_image(
    trimmed: &[lamella_elf::Object],
    archives: &[lamella_elf::Archive],
    entry: &str,
    target: &str,
) -> Result<lamella_linker::LinkedImage, BuildError> {
    link_part_image(linked_part(target)?.for_program(trimmed), trimmed, archives, entry).map_err(BuildError::Link)
}

/// [`link_product_image`] for a part already resolved.
///
/// **INITIALIZED RAM DATA LINKS ONLY FOR THE RP2350**, whose startup copies it down
/// ([`rp2350_linked_image`]). A Nordic or an STM32 part's startup copies none, so its link refuses an
/// object that carries any (`LinkError::InitializedDataNotCopied`) rather than run it as whatever RAM
/// held.
#[cfg(feature = "linked")]
fn link_part_image(
    part: LinkedPart,
    trimmed: &[lamella_elf::Object],
    archives: &[lamella_elf::Archive],
    entry: &str,
) -> Result<lamella_linker::LinkedImage, lamella_linker::LinkError> {
    let link = match part {
        LinkedPart::Rp2350 => lamella_linker::link_gc_with_archives_ram_and_data,
        LinkedPart::Nordic(_) | LinkedPart::Stm32(_) => lamella_linker::link_gc_with_archives_ram,
    };
    let mut image = link(
        trimmed,
        archives,
        entry,
        &[BOARD_INIT_SYMBOL, CONSOLE_ARM_SYMBOL, CONSOLE_FINISH_SYMBOL],
        Some(part.text_base()),
        part.statics_window(),
    )?;
    // The same archive serves several RAM sizes. Replace the emulator
    // defaults in the read-only words kept by the link, including the
    // scheduler with a private place for finalizers.
    let workers = part.workers();
    let main = match part {
        LinkedPart::Nordic(ram) => ram.stack_floor,
        LinkedPart::Stm32(stm32) => stm32.stack_floor(),
        LinkedPart::Rp2350 => RP2350_STACK_FLOOR,
    };
    for (name, site) in &image.symbols {
        let words: &[u32] = match name.strip_prefix("__finalizing_").unwrap_or(name) {
            "__lamella_main_stack_floor" => &[main],
            "__lamella_worker_stacks" => &[workers.base, workers.bytes],
            _ => continue,
        };
        let offset = *site as usize;
        let dest = image.text.get_mut(offset..offset + words.len() * 4)
            .ok_or(lamella_linker::LinkError::RelocationOutOfRange(*site))?;
        for (word, bytes) in words.iter().zip(dest.chunks_exact_mut(4)) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
    }
    Ok(image)
}

/// Wraps LINKED text in a Nordic boot image: `[initial SP][reset -> the startup]`, the startup, then
/// the text at [`NORDIC_TEXT_BASE`].
///
/// **The RAM plan is the part's ([`NordicRam`]), and the heap takes what the link leaves of it.**
/// `statics_end` is where the linker says the statics end, the runtime archive's own included, in
/// the window that starts at the plan's statics base; `None` for a link that placed no statics. The
/// heap runs from there, rounded up to 8, to the plan's heap end.
///
/// **The startup is the whole of this part's crt0, and it does three things in this order**, four
/// in a board build. It
/// CLEARS `[NORDIC_HEAP_PTR, zero_end)`, where `zero_end` is where the statics end -- the allocator's
/// cursor words and the statics the LINKER placed ([`linked_statics_end`]). Those hold the
/// managed statics, whose word 0 is the VES-global exception tag every call site tests on return,
/// and every zero-initialized static of the runtime archive -- its scheduler, whose `current` every
/// allocation reads, among them. Then it seeds the cursor and its limit, which the archive stops on
/// rather than bumping past. In a board build it then calls the board's startup hook
/// ([`emit_board_init_call`]). Then it enters the entry. The heap itself is not cleared here: the
/// collector clears it when it adopts it, at the first allocation, before anything reads it.
///
/// **The order is load-bearing: the clear covers the cursor words, so seeding first would zero the
/// seed.** And the clear is not optional on a part -- SRAM powers up undefined, there is no crt0 on
/// this route, and an uncleared window means the first call returns as though an exception were in
/// flight and a static field reads garbage instead of the CIL default.
///
/// **The heap's base and end are the last two words before the text** ([`NORDIC_HEAP_SEEDS`]), at the
/// same offset in every linked image, so the heap a build chose can be read from the image alone
/// ([`linked_heap`]).
///
/// A `Main` that returns lands in the park below the call rather than in whatever reset left in `LR`.
/// The flat path enters its entry with a bare `BX` instead, because there the entry IS the reset
/// handler and its contract is that it never returns; here the entry is an ordinary linked function.
///
/// It shares the flat path's vector table and fault handler, so a fault on this tier is recorded
/// rather than escalated -- which matters because the linked tier is no more immune to undefined RAM
/// than the flat one, only better supplied.
///
/// **With a console ring** (`console`, [`ConsoleHooks`]) the startup arms the ring after the seed and
/// before the board's hook ([`emit_console_arm_call`]), ends it once the entry returns
/// ([`emit_console_finish_call`]) and then parks, and the fault handler ends it too. Without one the
/// startup is byte for byte the one it always was.
#[cfg(feature = "linked")]
fn nordic_linked_image(
    ram: NordicRam,
    entry_offset: u32,
    text: &[u8],
    statics_end: Option<u32>,
    board_init: Option<u32>,
    console: Option<ConsoleHooks>,
) -> Vec<u8> {
    use lamella_asm_arm32::{Encoder, Reg};
    let zero_end = statics_end.map_or(ram.statics_base, |end| end.max(ram.statics_base));
    let heap = nordic_heap(ram, zero_end);
    let mut enc = Encoder::new();
    let zero_start_word = enc.new_label();
    let zero_end_word = enc.new_label();
    let heap_ptr_word = enc.new_label();
    let heap_base_word = enc.new_label();
    let heap_limit_word = enc.new_label();
    let record_word = enc.new_label();
    let magic_word = enc.new_label();
    let entry_word = enc.new_label();
    let mut console_pool: Vec<(lamella_asm_arm32::Label, u32)> = Vec::new();

    emit_fault_record_clear(&mut enc, record_word);
    emit_zero_band(&mut enc, zero_start_word, zero_end_word);
    enc.ldr_literal(Reg::R0, heap_base_word).unwrap();
    enc.ldr_literal(Reg::R1, heap_ptr_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, heap_limit_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 4).unwrap();
    if let Some(console) = &console {
        console_pool.push(emit_console_arm_call(&mut enc, console));
    }
    let board_init_word = emit_board_init_call(&mut enc, board_init);
    enc.ldr_literal(Reg::R0, entry_word).unwrap();
    enc.blx(Reg::R0);
    if let Some(console) = &console {
        console_pool.extend(emit_console_finish_call(&mut enc, console));
    }
    let park = enc.new_label();
    enc.bind_label(park);
    enc.b(park);
    let fault_offset = enc.position();
    let ring_end = console.as_ref().map(|console| {
        let end = FaultRingEnd {
            ring_word: enc.new_label(),
            aborted_word: enc.new_label(),
        };
        console_pool.push((end.ring_word, console.ring));
        console_pool.push((end.aborted_word, lamella_console_ring::ABORTED));
        end
    });
    emit_fault_handler(&mut enc, record_word, magic_word, ring_end.as_ref());
    enc.align_to_word();
    for (label, word) in console_pool {
        enc.bind_label(label);
        enc.emit_word(word);
    }
    enc.bind_label(zero_start_word);
    enc.emit_word(NORDIC_HEAP_PTR);
    enc.bind_label(zero_end_word);
    enc.emit_word(zero_end);
    enc.bind_label(heap_ptr_word);
    enc.emit_word(NORDIC_HEAP_PTR);
    enc.bind_label(record_word);
    enc.emit_word(NORDIC_FAULT_RECORD);
    enc.bind_label(magic_word);
    enc.emit_word(NORDIC_FAULT_MAGIC);
    enc.bind_label(entry_word);
    enc.emit_word((NORDIC_TEXT_BASE + entry_offset) | 1);
    if let Some((label, hook)) = board_init_word {
        enc.bind_label(label);
        enc.emit_word(hook);
    }
    let seeds_at = NORDIC_HEAP_SEEDS - NORDIC_STUB_BASE;
    assert!(enc.position() <= seeds_at, "the nordic linked startup must end below its heap seeds");
    enc.emit_bytes(&alloc::vec![0u8; (seeds_at - enc.position()) as usize]);
    enc.bind_label(heap_base_word);
    enc.emit_word(heap.base);
    enc.bind_label(heap_limit_word);
    enc.emit_word(heap.end);
    let stub = enc
        .finish()
        .expect("the nordic linked startup assembles")
        .bytes;

    nordic_image(ram.initial_sp, fault_offset, &stub, text)
}

/// Where a linked Nordic image's startup keeps the heap's base and end, as an image offset: the last
/// two words before the text, the same in every linked image.
#[cfg(feature = "linked")]
const NORDIC_HEAP_SEEDS: u32 = NORDIC_TEXT_BASE - 8;

/// The managed heap a linked image hands its collector, `[base, end)`.
///
/// The collector keeps its mark bitmap at the heap's top, one bit per word -- about 3% -- so a
/// program's objects have the rest.
#[cfg(feature = "linked")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkedHeap {
    /// The heap's first byte.
    pub base: u32,
    /// One past its last byte.
    pub end: u32,
}

#[cfg(feature = "linked")]
impl LinkedHeap {
    /// How many bytes the heap spans.
    #[must_use]
    pub fn bytes(&self) -> u32 {
        self.end - self.base
    }
}

/// The heap `ram`'s plan gives an image whose statics end at `statics_end`: from there, rounded up
/// to 8, to the plan's end.
#[cfg(feature = "linked")]
fn nordic_heap(ram: NordicRam, statics_end: u32) -> LinkedHeap {
    let base = statics_end.next_multiple_of(8);
    assert!(base <= ram.heap_end, "the nordic statics must end below the heap's end");
    LinkedHeap { base, end: ram.heap_end }
}

/// The heap the linked image `image`, built for `target`, hands its collector, read back from the
/// image itself: what the startup will seed, rather than what a builder meant to produce. `None` for
/// a target the linked tier has no Nordic plan for, and for an image whose startup seeds no heap --
/// a flat image's, for one.
#[cfg(feature = "linked")]
#[must_use]
pub fn linked_heap(image: &[u8], target: &str) -> Option<LinkedHeap> {
    let Ok(LinkedPart::Nordic(ram)) = linked_part(target) else {
        return None;
    };
    let word = |at: u32| {
        let at = at as usize;
        image.get(at..at + 4).map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    let heap = LinkedHeap { base: word(NORDIC_HEAP_SEEDS)?, end: word(NORDIC_HEAP_SEEDS + 4)? };
    let seeded = word(0)? == ram.initial_sp
        && heap.end == ram.heap_end
        && (ram.statics_base..=ram.heap_end).contains(&heap.base);
    seeded.then_some(heap)
}

/// Wraps LINKED text in an STM32 boot image: `[initial SP][reset -> the startup]` and the fault vectors
/// at the part's flash base, the startup [`STM32_STUB_OFFSET`] bytes in, then the text
/// [`STM32_TEXT_OFFSET`] bytes in.
///
/// **The startup is the Nordic one's, step for step** ([`nordic_linked_image`]), at this part's flash
/// base: it clears the fault record, then `[NORDIC_HEAP_PTR, zero_end)` -- the allocator's seed words,
/// the archive's fixed bands and the statics up to the end the LINKER reported -- then seeds the heap,
/// arms the console ring when the link kept one, calls the board's startup hook when the link kept one,
/// and enters the entry. The heap is not cleared here: the collector clears it when it adopts it, at
/// the first allocation, before anything reads it. A `Main` that returns lands in the park below the
/// call, or in the ring's finish hook and then the park.
///
/// **The heap is everything between the statics' end and the stack's floor** ([`Stm32Part::heap`]):
/// the startup seeds the cursor with the statics' end, rounded up to 8, and its limit with the floor.
#[cfg(feature = "linked")]
fn stm32_linked_image(
    part: Stm32Part,
    entry_offset: u32,
    text: &[u8],
    zero_end: u32,
    board_init: Option<u32>,
    console: Option<ConsoleHooks>,
) -> Vec<u8> {
    use lamella_asm_arm32::{Encoder, Reg};
    let (heap_base, heap_end) = part.heap(zero_end);
    let mut enc = Encoder::new();
    let zero_start_word = enc.new_label();
    let zero_end_word = enc.new_label();
    let heap_ptr_word = enc.new_label();
    let heap_base_word = enc.new_label();
    let heap_limit_word = enc.new_label();
    let record_word = enc.new_label();
    let magic_word = enc.new_label();
    let entry_word = enc.new_label();
    let mut console_pool: Vec<(lamella_asm_arm32::Label, u32)> = Vec::new();

    emit_fault_record_clear(&mut enc, record_word);
    emit_zero_band(&mut enc, zero_start_word, zero_end_word);
    enc.ldr_literal(Reg::R0, heap_base_word).unwrap();
    enc.ldr_literal(Reg::R1, heap_ptr_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, heap_limit_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 4).unwrap();
    if let Some(console) = &console {
        console_pool.push(emit_console_arm_call(&mut enc, console));
    }
    let board_init_word = emit_board_init_call(&mut enc, board_init);
    enc.ldr_literal(Reg::R0, entry_word).unwrap();
    enc.blx(Reg::R0);
    if let Some(console) = &console {
        console_pool.extend(emit_console_finish_call(&mut enc, console));
    }
    let park = enc.new_label();
    enc.bind_label(park);
    enc.b(park);
    let fault_offset = enc.position();
    let ring_end = console.as_ref().map(|console| {
        let end = FaultRingEnd {
            ring_word: enc.new_label(),
            aborted_word: enc.new_label(),
        };
        console_pool.push((end.ring_word, console.ring));
        console_pool.push((end.aborted_word, lamella_console_ring::ABORTED));
        end
    });
    emit_fault_handler(&mut enc, record_word, magic_word, ring_end.as_ref());
    enc.align_to_word();
    for (label, word) in console_pool {
        enc.bind_label(label);
        enc.emit_word(word);
    }
    enc.bind_label(zero_start_word);
    enc.emit_word(NORDIC_HEAP_PTR);
    enc.bind_label(zero_end_word);
    enc.emit_word(zero_end);
    enc.bind_label(heap_ptr_word);
    enc.emit_word(NORDIC_HEAP_PTR);
    enc.bind_label(heap_base_word);
    enc.emit_word(heap_base);
    enc.bind_label(heap_limit_word);
    enc.emit_word(heap_end);
    enc.bind_label(record_word);
    enc.emit_word(NORDIC_FAULT_RECORD);
    enc.bind_label(magic_word);
    enc.emit_word(NORDIC_FAULT_MAGIC);
    enc.bind_label(entry_word);
    enc.emit_word((part.text_base() + entry_offset) | 1);
    if let Some((label, hook)) = board_init_word {
        enc.bind_label(label);
        enc.emit_word(hook);
    }
    let stub = enc
        .finish()
        .expect("the STM32 linked startup assembles")
        .bytes;

    stm32_image(part, fault_offset, &stub, text)
}

/// Assembles an STM32 image: the sixteen-entry vector table at the part's flash base, the startup and
/// fault handler [`STM32_STUB_OFFSET`] bytes in, and the text [`STM32_TEXT_OFFSET`] bytes in.
///
/// Sixteen entries, as on a Nordic part ([`nordic_image`]): the startup enables no interrupt, and a
/// reset clears the NVIC's enables, so no external IRQ can fire.
#[cfg(feature = "linked")]
fn stm32_image(part: Stm32Part, fault_offset: u32, stub: &[u8], text: &[u8]) -> Vec<u8> {
    use lamella_asm_arm32::Encoder;
    assert!(
        STM32_STUB_OFFSET as usize + stub.len() <= STM32_TEXT_OFFSET as usize,
        "the STM32 startup and fault handler must fit between the vector table and the text"
    );
    let stub_base = part.flash_base + STM32_STUB_OFFSET;
    let mut enc = Encoder::new();
    enc.emit_word(part.ram_top);
    enc.emit_word(stub_base | 1);
    for _ in 2..16 {
        enc.emit_word((stub_base + fault_offset) | 1);
    }
    let table = enc.finish().expect("the STM32 vector table assembles").bytes;
    debug_assert_eq!(table.len(), STM32_STUB_OFFSET as usize);

    let mut image = alloc::vec![0u8; STM32_TEXT_OFFSET as usize];
    image[..table.len()].copy_from_slice(&table);
    image[STM32_STUB_OFFSET as usize..STM32_STUB_OFFSET as usize + stub.len()].copy_from_slice(stub);
    image.extend_from_slice(text);
    image
}

/// Compiles an already-lowered PYTHON module to a flashable bare-metal image for a Cortex-M chip,
/// the twin of [`build_cortex_m`] for the other front end: `funcs` is what
/// `lamella_py_frontend::lower::lower_module` produces, **`funcs[0]` is the entry** (the same
/// function-0-is-the-entry contract [`riscv_virt_boot_image`] and [`ch32v003_boot_image`] state), and
/// the entry should loop forever because a reset handler never returns.
///
/// It takes MIR rather than bytes because that is where the two front ends meet: `build()` and
/// [`build_cortex_m`] start from a CIL assembly, and Python has no CIL to hand them. This crate
/// cannot depend on the Python front end (that crate depends on THIS one), so the seam is
/// [`lamella_ir::Function`], which both already speak.
///
/// **THIS IS THE FLAT, LINKER-FREE PATH and its limits are the flat path's, not Python's.** It
/// resolves no external calls, so a module that ALLOCATES (no `lamella_gc_alloc` address is threaded
/// here), needs soft-float helpers, or reaches the runtime-support archive for a console will not
/// build -- and a `PyIntrinsic` (`getattr`/`len`/`call`) errors as `CallUnsupported`, because
/// [`arm32::PySupport`] carries ADDRESSES and a flat image has no linker to resolve them against.
/// What it does cover is the shape that has been on silicon: a self-contained typed function doing
/// MMIO in a loop. The object path (`arm32::lower_object` + `lamella_linker::link_with_archives`,
/// which `lamella-py-frontend`'s `microbit-run` example drives end to end) is the one that lifts
/// those limits, and it is not reachable from here either.
#[cfg(feature = "arm32")]
pub fn build_py(funcs: &[Function], target: &str) -> Result<Vec<u8>, BuildError> {
    if !CORTEX_M_TARGETS.contains(&target) {
        return Err(BuildError::UnsupportedTarget);
    }
    let (code, _maps) = arm32::lower_module_py(funcs, None, arm32::PySupport::default())
        .map_err(BuildError::LowerArm)?;
    cortex_m_boot_image(target, &code, 1)
}

/// The per-method debug info [`build_debug`] returns: `(MethodDef rid, the function's image offset, its
/// LineTable)`. A native PC maps to a method by the offset bracket, then via the LineTable to a CIL byte
/// offset, then via the method's source/PDB to source.
#[cfg(feature = "arm32")]
pub type MethodDebug = alloc::vec::Vec<(u32, u32, arm32::LineTable)>;

/// As [`build_cortex_m`], but also returns per-method debug line tables -- so a device debugger steps the
/// flashed image. It is build()'s EXACT chip path (the trampoline at code offset 0, rid-indexed methods,
/// stub gaps), so the SAME bytes are produced and the line tables match the layout BY CONSTRUCTION.
/// Offsets are IMAGE-relative -- **the module sits at image offset `0x100`** ([`NORDIC_TEXT_BASE`]),
/// after the sixteen-entry vector table and the stub region holding the startup and fault handler --
/// and cross-method calls resolve (the rid-indexed layout). `lamella-debug` uses this instead of
/// single-method debug.
///
#[cfg(feature = "arm32")]
pub fn build_debug(
    cil: &[u8],
    target: &str,
    kind: BuildKind,
) -> Result<(Vec<u8>, MethodDebug), BuildError> {
    let initial_sp: u32 = match target {
        "microbit" => 0x2000_4000,
        _ => return Err(BuildError::UnsupportedTarget),
    };
    let assembly = read_assembly(cil)?;
    let entry = find_main(&assembly);
    let (funcs, maps, fails, duplicates, plan, _thunks) = lower_assembly_debug(&assembly, entry, &[], kind)?;
    refuse_duplicate_bodies(&duplicates)?;
    if let Some((rid, error)) = fails.into_iter().next() {
        return Err(lower_cil_error(&assembly, rid, error));
    }
    let (code, method_lines) =
        arm32::lower_module_debug(&funcs, None, &maps).map_err(BuildError::LowerArm)?;
    let statics_words = crate::resolver::static_region_words(&assembly, &plan, &[]);
    let image = nordic_flat_image(initial_sp, &code, statics_words);
    const PREFIX: u32 = NORDIC_TEXT_BASE;
    let debug = method_lines
        .into_iter()
        .enumerate()
        .map(|(rid, (func_offset, line_table))| {
            let shifted = arm32::LineTable(
                line_table
                    .0
                    .into_iter()
                    .map(|(pos, cil_off)| (pos + PREFIX, cil_off))
                    .collect(),
            );
            (rid as u32, func_offset + PREFIX, shifted)
        })
        .collect();
    Ok((image, debug))
}

/// The ARMv6-M/v7-M vector-table offset register, shared by the RP2040 and RP2350 boot paths: each
/// points it at its own vector table so a fault vectors through the image's table rather than
/// whatever the mask ROM left behind.
#[cfg(feature = "arm32")]
const SCB_VTOR: u32 = 0xE000_ED08;
/// The configurable fault status register, whose bit 20 (`UFSR.STKOF`) an ARMv8-M core sets when a stack runs over
/// its limit (Armv8-M Architecture Reference Manual, "CFSR" and "UFSR").
#[cfg(feature = "linked")]
const SCB_CFSR: u32 = 0xE000_ED28;

/// The RP2040 mask ROM reads exactly this many bytes from flash offset 0 (datasheet 2.8.1): 252
/// bytes of stage 2 followed by its 4-byte checksum.
#[cfg(feature = "arm32")]
pub const RP2040_BOOT2_BYTES: usize = 256;
/// The checksummed part of those 256 bytes -- the stage 2 itself.
#[cfg(feature = "arm32")]
pub const RP2040_BOOT2_PAYLOAD: usize = 252;
/// Where the RP2040 image's own vector table sits: directly after the stage 2, at XIP flash base +
/// 0x100. The serve firmware for this part splits its memory the same way.
#[cfg(feature = "arm32")]
pub const RP2040_VECTOR_BASE: u32 = 0x1000_0100;

/// The bottom of the RP2350's XIP flash: the bootrom boots the vector table here once it has validated
/// the IMAGE_DEF block, and every RP2350 image, flat or linked, is loaded here.
#[cfg(feature = "arm32")]
const RP2350_CODE_REGION: u32 = 0x1000_0000;
/// Where an RP2350 image's program text begins, flat or linked: past the vector table, the IMAGE_DEF
/// block and the startup.
#[cfg(feature = "arm32")]
const RP2350_CODE_BASE: u32 = RP2350_CODE_REGION + 0x100;
/// Top of the RP2350's 512 KB main SRAM; the stack descends from here.
#[cfg(feature = "arm32")]
const RP2350_SP_TOP: u32 = 0x2008_0000;
/// The heap cursor word -- the fixed address runtime-support reads -- with the heap's end beside it.
#[cfg(feature = "arm32")]
const RP2350_HEAP_PTR: u32 = 0x2000_0100;
/// The FLAT RP2350 image's heap floor: above its statics window and the runtime archive's own
/// statics. The linked image lays its RAM out from [`RP2350_STATICS_BASE`] instead.
#[cfg(feature = "arm32")]
const RP2350_HEAP_BASE: u32 = 0x2001_0000;
/// How many bytes of heap the FLAT RP2350 image prepares.
#[cfg(feature = "arm32")]
const RP2350_HEAP_BYTES: u32 = 0x1_0000;
/// Where a LINKED RP2350 image's statics window begins: above every band of RAM the runtime-support
/// archive keeps at a fixed address -- its heap cursor words from `0x2000_0100`, and the stacks of
/// its green threads, three of 16 KB from `0x2000_3800` to `0x2000_F800`.
///
/// **THE WINDOW HAS NO FIXED SIZE.** The link lays the managed statics and every zero-initialized
/// static of the archive here, as much as the image needs, and refuses only past
/// [`RP2350_STACK_FLOOR`]. A TLS build of the archive keeps nearly 60 KB of its own state, so a
/// window of fixed size would refuse exactly the images that need the most.
#[cfg(feature = "linked")]
const RP2350_STATICS_BASE: u32 = 0x2001_0000;
/// How much RAM a linked RP2350 image keeps for its main stack, below the verdict mailbox.
///
/// **64 KiB, THE SHARE THE INTERPRETER FIRMWARE KEEPS ON THIS PART FOR A BAKED PROGRAM**, so the two
/// tiers' RAM plans for one board agree. The collector marks with a bounded work list rather than by
/// recursion, so the stack holds the program's own frames and the native code they call -- a TLS
/// handshake among them.
///
/// **THE CORE STOPS A STACK THAT OUTGROWS IT.** The startup makes this stack's floor the limit of the stack
/// pointer (`MSPLIM`), so a push past it faults before it writes into the heap's top, where the collector
/// keeps its mark bitmap. The archive's green threads run on stacks below this one, and its switch gives the
/// core the limit of the stack that it switches to.
#[cfg(feature = "linked")]
const RP2350_STACK_BYTES: u32 = 0x1_0000;
/// Where a linked RP2350 image's main stack begins: the verdict mailbox's base, so the stack
/// descends from below the mailbox and never writes it.
#[cfg(feature = "linked")]
const RP2350_LINKED_SP_TOP: u32 = RP2350_RESULT_ADDR;
/// The floor of a linked RP2350 image's main stack, which is where its heap ends.
#[cfg(feature = "linked")]
const RP2350_STACK_FLOOR: u32 = RP2350_LINKED_SP_TOP - RP2350_STACK_BYTES;
/// The PICOBIN IMAGE_DEF block the bootrom validates: a self-looping Arm RP2350 EXE, no signing.
#[cfg(feature = "arm32")]
const RP2350_IMAGE_DEF: [u32; 5] = [0xffff_ded3, 0x1021_0142, 0x0000_01ff, 0x0000_0000, 0xab12_3579];

/// RP2350 (Pico 2 / Pico 2 W) result mailbox: the `rp2350` boot stub stamps `[magic][return value]`
/// near the top of SRAM, read over SWD WITHOUT halting the core (the flasher's `rp2350-peek`, or the
/// browser's MEM-AP reads) to confirm the image ran and recover the entry's return value.
#[cfg(feature = "arm32")]
pub const RP2350_RESULT_ADDR: u32 = 0x2007_F000;
/// Stamped at [`RP2350_RESULT_ADDR`] before the entry runs ("booted, in managed code").
#[cfg(feature = "arm32")]
pub const RP2350_BOOT_MAGIC: u32 = 0xB007_1A6D;
/// Stamped over [`RP2350_BOOT_MAGIC`] once the entry returns; `RESULT_ADDR + 4` then holds the
/// result. **This magic is the guard, and the result word means nothing without it:**
/// `RESULT_ADDR + 4` sits above the band the reset stub zeroes, so a warm reset does not clear it,
/// and after one image is flashed over another it still carries the FIRST program's answer until
/// this magic replaces [`RP2350_BOOT_MAGIC`]. A mailbox reading `[BOOT_MAGIC, 42]` therefore says
/// *"this program has not returned"*, and the 42 beside it belongs to whatever ran before. Read the
/// pair, never the second word alone.
#[cfg(feature = "arm32")]
pub const RP2350_DONE_MAGIC: u32 = 0x4C41_4D44;

/// Wraps AOT-lowered Cortex-M code -- the flat [`build_cortex_m`] blob OR a linked object-path image
/// -- in a flashable RP2350 boot image: the 16-entry vector table, the PICOBIN IMAGE_DEF block the
/// bootrom validates, and a reset stub that points VTOR at the flash base, seeds the heap pointer,
/// ZEROES the statics/heap band (power-on RAM is garbage on real silicon), stamps
/// [`RP2350_BOOT_MAGIC`], calls the entry (`entry_offset` past the code base at 0x1000_0100), stores
/// `[RP2350_DONE_MAGIC, return value]` in the mailbox, and parks. The entry RETURNS its result
/// (unlike the microbit flat model, where it loops forever), so a host reads the verdict at
/// [`RP2350_RESULT_ADDR`]. Single-sourced here so the browser AOT export ([`build`]'s `rp2350` arm)
/// and the object-path flasher agree on the boot layout + verdict mailbox.
#[cfg(feature = "arm32")]
pub fn rp2350_boot_image(entry_offset: u32, code: &[u8]) -> Vec<u8> {
    use lamella_asm_arm32::{Encoder, Reg};
    const CODE_REGION: u32 = RP2350_CODE_REGION;
    const CODE_BASE: u32 = RP2350_CODE_BASE;
    const SP_TOP: u32 = RP2350_SP_TOP;
    const HEAP_PTR: u32 = RP2350_HEAP_PTR;
    const HEAP_BASE: u32 = RP2350_HEAP_BASE;
    /// The stub ZEROES [ZERO_START, ZERO_END) before managed code runs: power-on RAM is garbage on
    /// real silicon (the statics window's word 0 is the EH tag; garbage there HardFaults startup).
    const ZERO_START: u32 = RP2350_HEAP_PTR;
    const ZERO_END: u32 = HEAP_BASE + RP2350_HEAP_BYTES;
    /// One past the last byte the bump allocator may hand out -- the archive stops the program with
    /// `HEAPFULL` rather than bumping past it, and a zero here means "no heap", so seeding it is not
    /// optional.
    ///
    /// The ceiling is [`ZERO_END`], i.e. the heap is exactly the band this stub PREPARED. That is the
    /// honest bound rather than the larger one the 512 KB SRAM would allow: an object's reference
    /// fields have to read as null before a constructor writes them, and only the zeroed band
    /// guarantees that. Handing out memory this stub never cleared would seed live objects from
    /// power-on garbage -- which on a mark-compact heap is a wrong ROOT, not merely a wrong value.
    const HEAP_LIMIT: u32 = ZERO_END;
    const IMAGE_DEF: [u32; 5] = RP2350_IMAGE_DEF;

    let entry_addr = (CODE_BASE + entry_offset) | 1;
    const FAULT_OFF: u32 = 16 * 4 + 5 * 4;
    const STUB_OFF: u32 = FAULT_OFF + 2;
    let mut enc = Encoder::new();
    enc.emit_word(SP_TOP);
    enc.emit_word((CODE_REGION + STUB_OFF) | 1);
    for _ in 2..16 {
        enc.emit_word((CODE_REGION + FAULT_OFF) | 1);
    }
    debug_assert_eq!(enc.position(), 64);
    for word in IMAGE_DEF {
        enc.emit_word(word);
    }
    debug_assert_eq!(enc.position(), FAULT_OFF);
    let fault = enc.new_label();
    enc.bind_label(fault);
    enc.b(fault);
    debug_assert_eq!(enc.position(), STUB_OFF);

    let vtor_word = enc.new_label();
    let region_word = enc.new_label();
    let zero_start_word = enc.new_label();
    let zero_end_word = enc.new_label();
    let heap_ptr_word = enc.new_label();
    let heap_base_word = enc.new_label();
    let heap_limit_word = enc.new_label();
    let boot_magic_word = enc.new_label();
    let done_magic_word = enc.new_label();
    let result_word = enc.new_label();
    let result_hi_word = enc.new_label();
    let entry_word = enc.new_label();
    enc.ldr_literal(Reg::R0, region_word).unwrap();
    enc.ldr_literal(Reg::R1, vtor_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    emit_zero_band(&mut enc, zero_start_word, zero_end_word);
    enc.ldr_literal(Reg::R0, heap_base_word).unwrap();
    enc.ldr_literal(Reg::R1, heap_ptr_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, heap_limit_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 4).unwrap();
    enc.ldr_literal(Reg::R0, boot_magic_word).unwrap();
    enc.ldr_literal(Reg::R1, result_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, entry_word).unwrap();
    enc.blx(Reg::R0);
    enc.ldr_literal(Reg::R1, result_hi_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, done_magic_word).unwrap();
    enc.ldr_literal(Reg::R1, result_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    let park = enc.new_label();
    enc.bind_label(park);
    enc.b(park);
    enc.align_to_word();
    enc.bind_label(vtor_word);
    enc.emit_word(SCB_VTOR);
    enc.bind_label(region_word);
    enc.emit_word(CODE_REGION);
    enc.bind_label(zero_start_word);
    enc.emit_word(ZERO_START);
    enc.bind_label(zero_end_word);
    enc.emit_word(ZERO_END);
    enc.bind_label(heap_ptr_word);
    enc.emit_word(HEAP_PTR);
    enc.bind_label(heap_base_word);
    enc.emit_word(HEAP_BASE);
    enc.bind_label(heap_limit_word);
    enc.emit_word(HEAP_LIMIT);
    enc.bind_label(boot_magic_word);
    enc.emit_word(RP2350_BOOT_MAGIC);
    enc.bind_label(done_magic_word);
    enc.emit_word(RP2350_DONE_MAGIC);
    enc.bind_label(result_word);
    enc.emit_word(RP2350_RESULT_ADDR);
    enc.bind_label(result_hi_word);
    enc.emit_word(RP2350_RESULT_ADDR + 4);
    enc.bind_label(entry_word);
    enc.emit_word(entry_addr);
    let pad = ((CODE_BASE - CODE_REGION) - enc.position()) as usize;
    enc.emit_bytes(&vec![0u8; pad]);
    enc.emit_bytes(code);
    enc.finish().unwrap().bytes
}

/// The RP2350 image for the LINKED tier: [`rp2350_boot_image`]'s layout -- the vector table and the
/// IMAGE_DEF block at the bottom of XIP flash, the startup, the text at `0x1000_0100` and the verdict
/// mailbox at [`RP2350_RESULT_ADDR`] -- with four things a linked image needs.
///
/// * **The RAM plan is driven by the link, and the heap takes what it leaves.** `statics_end` is
///   where the linker says the statics end, the runtime archive's own included, in the window that
///   starts at [`RP2350_STATICS_BASE`]. The heap runs from there to [`RP2350_STACK_FLOOR`], and the
///   main stack descends from the verdict mailbox to that floor -- so the heap is every byte of main
///   SRAM the archive's fixed bands, the statics and the stack do not hold, and neither the heap nor
///   the stack reaches the mailbox. The startup zeroes everything from the heap cursor to the heap's
///   end, so no static and no heap byte is read before it has been cleared.
/// * **A fault leaves a record**, as a Nordic image's does: the stacked PC and LR at `0x2000_0000`,
///   then a magic, and after it the core's fault status, all readable over SWD without halting the core.
/// * **A stack that runs over its limit is such a fault.** The startup gives the main stack its limit and
///   enables the usage fault, so that the core takes an overflow as one and does not escalate it
///   ([`emit_rp2350_fault_handler`]). The handler is laid after the text.
/// * **The mailbox's result word is cleared at boot**, so a reading can never show the previous
///   image's answer beside this image's boot magic.
/// * **A board build's startup hook runs before the entry** ([`emit_board_init_call`]), after the
///   clear and after the boot magic is stamped, so a hook that never returns reads as "booted, not
///   returned" and never as the verdict the previous image left.
/// * **Initialized RAM data is copied down after the clear and before the hook**, when the link laid
///   a data run (`data`): the startup calls [`rp2350_data_copy_routine`], laid on a word after the
///   text, and the heap starts above the run. A hook can run code the run holds, which is why the
///   PSRAM bring-up can: its nucleus runs from RAM. A link with no data run gets the startup it
///   always got, byte for byte.
/// * **A console ring is armed and ended** when the link kept one (`console`, [`ConsoleHooks`]): the
///   startup arms it after the boot magic and before the board's hook ([`emit_console_arm_call`]).
///   Once the entry returns, the startup jumps to [`rp2350_console_tail`], laid on a word after the
///   text and the copy routine, which ends the ring, stamps the mailbox as the startup does without a
///   ring, and parks; and the fault vectors reach that routine's fault handler, which ends the ring as
///   aborted. The two calls do not fit beside the rest in the startup's fixed space, which a board
///   build nearly fills, and a jump to each does. A link with no ring gets the startup it always got,
///   byte for byte.
#[cfg(feature = "linked")]
fn rp2350_linked_image(
    entry_offset: u32,
    text: &[u8],
    statics_end: u32,
    board_init: Option<u32>,
    data: Option<DataRun>,
    console: Option<ConsoleHooks>,
) -> Vec<u8> {
    use lamella_asm_arm32::{Encoder, Reg};
    const STUB_OFF: u32 = 16 * 4 + 5 * 4;
    let ram_end = data.map_or(statics_end, |run| run.end.max(statics_end));
    let heap_base = ram_end.next_multiple_of(8).max(RP2350_STATICS_BASE);
    let after_text = RP2350_CODE_BASE + (text.len() as u32).next_multiple_of(4);
    let copy_routine = data.map(|run| (after_text, rp2350_data_copy_routine(run)));
    let tail_at = copy_routine
        .as_ref()
        .map_or(after_text, |(at, routine)| (at + routine.len() as u32).next_multiple_of(4));
    let (tail, fault_entry) = console.as_ref().map_or_else(rp2350_fault_tail, rp2350_console_tail);
    let heap_limit = RP2350_STACK_FLOOR;
    assert!(heap_base <= heap_limit, "the RP2350 statics must end below the stack's floor");
    assert!(heap_limit <= RP2350_RESULT_ADDR, "the RP2350 heap must end below the verdict mailbox");

    let mut enc = Encoder::new();
    let vtor_word = enc.new_label();
    let region_word = enc.new_label();
    let record_word = enc.new_label();
    let zero_start_word = enc.new_label();
    let zero_end_word = enc.new_label();
    let heap_ptr_word = enc.new_label();
    let heap_base_word = enc.new_label();
    let heap_limit_word = enc.new_label();
    let boot_magic_word = enc.new_label();
    let result_word = enc.new_label();
    let entry_word = enc.new_label();
    enc.ldr_literal(Reg::R0, region_word).unwrap();
    enc.ldr_literal(Reg::R1, vtor_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.movs_imm(Reg::R0, 1).unwrap();
    enc.lsls_imm(Reg::R0, Reg::R0, 18).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0x1C).unwrap();
    emit_fault_record_clear(&mut enc, record_word);
    emit_zero_band(&mut enc, zero_start_word, zero_end_word);
    let copy_word = copy_routine.as_ref().map(|_| {
        let word = enc.new_label();
        enc.ldr_literal(Reg::R0, word).unwrap();
        enc.blx(Reg::R0);
        word
    });
    enc.ldr_literal(Reg::R0, heap_base_word).unwrap();
    enc.ldr_literal(Reg::R1, heap_ptr_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, heap_limit_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 4).unwrap();
    enc.emit_thumb32(0xF380, 0x880A);
    enc.ldr_literal(Reg::R0, boot_magic_word).unwrap();
    enc.ldr_literal(Reg::R1, result_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.movs_imm(Reg::R0, 0).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 4).unwrap();
    let arm_word = console.as_ref().map(|console| emit_console_arm_call(&mut enc, console));
    let board_init_word = emit_board_init_call(&mut enc, board_init);
    enc.ldr_literal(Reg::R0, entry_word).unwrap();
    enc.blx(Reg::R0);
    let mut mailbox = None;
    let mut jumps = Vec::new();
    if console.is_some() {
        let tail_word = enc.new_label();
        enc.ldr_literal(Reg::R1, tail_word).unwrap();
        enc.bx(Reg::R1);
        jumps.push((tail_word, tail_at | 1));
    } else {
        let done_magic_word = enc.new_label();
        let result_hi_word = enc.new_label();
        enc.ldr_literal(Reg::R1, result_hi_word).unwrap();
        enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
        enc.ldr_literal(Reg::R0, done_magic_word).unwrap();
        enc.ldr_literal(Reg::R1, result_word).unwrap();
        enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
        let park = enc.new_label();
        enc.bind_label(park);
        enc.b(park);
        mailbox = Some((done_magic_word, result_hi_word));
    }
    let fault_offset = enc.position();
    let fault_word = enc.new_label();
    enc.ldr_literal(Reg::R0, fault_word).unwrap();
    enc.bx(Reg::R0);
    jumps.push((fault_word, (tail_at + fault_entry) | 1));
    enc.align_to_word();
    let mut pool = alloc::vec![
        (vtor_word, SCB_VTOR),
        (region_word, RP2350_CODE_REGION),
        (record_word, NORDIC_FAULT_RECORD),
    ];
    pool.extend([
        (zero_start_word, RP2350_HEAP_PTR),
        (zero_end_word, heap_limit),
        (heap_ptr_word, RP2350_HEAP_PTR),
        (heap_base_word, heap_base),
        (heap_limit_word, heap_limit),
        (boot_magic_word, RP2350_BOOT_MAGIC),
    ]);
    if let Some((done_magic_word, _)) = mailbox {
        pool.push((done_magic_word, RP2350_DONE_MAGIC));
    }
    pool.push((result_word, RP2350_RESULT_ADDR));
    if let Some((_, result_hi_word)) = mailbox {
        pool.push((result_hi_word, RP2350_RESULT_ADDR + 4));
    }
    pool.push((entry_word, (RP2350_CODE_BASE + entry_offset) | 1));
    pool.extend(jumps);
    pool.extend(board_init_word);
    if let (Some(label), Some((at, _))) = (copy_word, &copy_routine) {
        pool.push((label, at | 1));
    }
    pool.extend(arm_word);
    for (label, word) in pool {
        enc.bind_label(label);
        enc.emit_word(word);
    }
    let stub = enc.finish().expect("the RP2350 startup assembles").bytes;
    assert!(
        STUB_OFF as usize + stub.len() <= (RP2350_CODE_BASE - RP2350_CODE_REGION) as usize,
        "the RP2350 startup must fit between the IMAGE_DEF block and the text"
    );

    let mut head = Encoder::new();
    head.emit_word(RP2350_LINKED_SP_TOP);
    head.emit_word((RP2350_CODE_REGION + STUB_OFF) | 1);
    for _ in 2..16 {
        head.emit_word((RP2350_CODE_REGION + STUB_OFF + fault_offset) | 1);
    }
    for word in RP2350_IMAGE_DEF {
        head.emit_word(word);
    }
    let head = head.finish().expect("the RP2350 vector table assembles").bytes;
    debug_assert_eq!(head.len(), STUB_OFF as usize);
    let mut image = alloc::vec![0u8; (RP2350_CODE_BASE - RP2350_CODE_REGION) as usize];
    image[..head.len()].copy_from_slice(&head);
    image[STUB_OFF as usize..STUB_OFF as usize + stub.len()].copy_from_slice(&stub);
    image.extend_from_slice(text);
    if let Some((at, routine)) = copy_routine {
        image.resize((at - RP2350_CODE_REGION) as usize, 0);
        image.extend_from_slice(&routine);
    }
    image.resize((tail_at - RP2350_CODE_REGION) as usize, 0);
    image.extend_from_slice(&tail);
    image
}

/// The fault handler of an RP2350 image with no console ring, laid on a word after the text: the routine, and the
/// handler's offset in it, as [`rp2350_console_tail`] returns them.
#[cfg(feature = "linked")]
fn rp2350_fault_tail() -> (Vec<u8>, u32) {
    let mut enc = lamella_asm_arm32::Encoder::new();
    let (record_word, magic_word, status_word) = (enc.new_label(), enc.new_label(), enc.new_label());
    emit_rp2350_fault_handler(&mut enc, record_word, magic_word, status_word, None);
    enc.align_to_word();
    for (label, word) in [
        (record_word, NORDIC_FAULT_RECORD),
        (magic_word, NORDIC_FAULT_MAGIC),
        (status_word, SCB_CFSR),
    ] {
        enc.bind_label(label);
        enc.emit_word(word);
    }
    (enc.finish().expect("the RP2350 fault handler assembles").bytes, 0)
}

/// The routine an RP2350 startup with a console ring jumps to once the entry point has returned, and
/// the fault handler its fault vectors reach, laid on a word after the text: returns the routine and
/// the fault handler's offset in it.
///
/// The first part enters with the entry's result in R0. It ends the ring
/// ([`emit_console_finish_call`]), then stamps the mailbox as a startup with no ring does -- the code
/// the ring recorded at [`RP2350_RESULT_ADDR`]` + 4`, then [`RP2350_DONE_MAGIC`] -- and parks. So with
/// a ring the mailbox reads 134 for an exception nothing caught and 0 for a `void` entry, where
/// without one it reads the entry's return register. The fault handler
/// records the fault, with the core's fault status, and ends the ring as aborted
/// ([`emit_rp2350_fault_handler`]). The routine keeps its addresses in a literal pool of its own, so it runs
/// wherever it is laid on a word.
#[cfg(feature = "linked")]
fn rp2350_console_tail(console: &ConsoleHooks) -> (Vec<u8>, u32) {
    use lamella_asm_arm32::{Encoder, Reg};
    let mut enc = Encoder::new();
    let result_word = enc.new_label();
    let result_hi_word = enc.new_label();
    let done_magic_word = enc.new_label();
    let record_word = enc.new_label();
    let fault_magic_word = enc.new_label();
    let ring_end = FaultRingEnd {
        ring_word: enc.new_label(),
        aborted_word: enc.new_label(),
    };
    let mut pool = emit_console_finish_call(&mut enc, console);
    enc.ldr_literal(Reg::R1, result_hi_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, done_magic_word).unwrap();
    enc.ldr_literal(Reg::R1, result_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    let park = enc.new_label();
    enc.bind_label(park);
    enc.b(park);
    let fault_entry = enc.position();
    let fault_status_word = enc.new_label();
    emit_rp2350_fault_handler(&mut enc, record_word, fault_magic_word, fault_status_word, Some(&ring_end));
    enc.align_to_word();
    pool.extend([
        (fault_status_word, SCB_CFSR),
        (result_word, RP2350_RESULT_ADDR),
        (result_hi_word, RP2350_RESULT_ADDR + 4),
        (done_magic_word, RP2350_DONE_MAGIC),
        (record_word, NORDIC_FAULT_RECORD),
        (fault_magic_word, NORDIC_FAULT_MAGIC),
        (ring_end.ring_word, console.ring),
        (ring_end.aborted_word, lamella_console_ring::ABORTED),
    ]);
    for (label, word) in pool {
        enc.bind_label(label);
        enc.emit_word(word);
    }
    let routine = enc.finish().expect("the RP2350 console tail assembles").bytes;
    (routine, fault_entry)
}

/// RP2040 (Pico / Pico H) result mailbox -- the RP2350 mailbox's twin, one bank lower because this
/// part has 264 KB of SRAM rather than 520. Read over SWD without halting the core to confirm the
/// image ran and recover the entry's return value.
#[cfg(feature = "arm32")]
pub const RP2040_RESULT_ADDR: u32 = 0x2003_F000;
/// Stamped at [`RP2040_RESULT_ADDR`] before the entry runs ("booted, in managed code").
#[cfg(feature = "arm32")]
pub const RP2040_BOOT_MAGIC: u32 = 0xB007_1A6D;
/// Stamped over [`RP2040_BOOT_MAGIC`] once the entry returns; `RESULT_ADDR + 4` then holds the result.
#[cfg(feature = "arm32")]
pub const RP2040_DONE_MAGIC: u32 = 0x4C41_4D44;

/// The 256 bytes the RP2040 mask ROM reads from flash offset 0: a stage 2 generated here rather
/// than vendored.
///
/// RP2040 datasheet 2.8.1 gives the boot sequence, and the fact that makes this correct is that the
/// mask ROM has ALREADY set up the QSPI pad/IO muxing and the SSI, and already issued the XIP exit
/// sequence, before it copies these 256 bytes into SRAM and jumps to them. **So a stage 2 does not
/// have to know the fitted flash part to be CORRECT -- only to be FAST.** The vendored stage 2 this
/// replaces (`boot2_w25q080.padded.bin`) is named for a Winbond W25Q080 and configures a quad-read
/// XIP mode specific to it; a board with a different QSPI part needs a different blob.
///
/// So this one asks the ROM for the universal path instead. Datasheet 2.8.3 publishes the ROM's own
/// functions through a lookup helper -- the table pointer at `0x14`, the helper at `0x18`, a code
/// being two ASCII bytes packed `(c2 << 8) | c1` -- and among them (2.8.3.1.3):
///
/// > `'C','X'  void _flash_enter_cmd_xip(void)` -- Configure the SSI to generate a standard 03h
/// > serial read command, with 24 address bits, upon each XIP access. This is a very slow XIP
/// > configuration, but is very widely supported.
///
/// **NAMED TRADEOFF, because it should not be discovered with a benchmark: this boots and executes
/// SLOWER than a part-specific stage 2**, since 03h single-lane reads are slower than a quad-read
/// XIP mode, and on an XIP part that is every instruction fetch, not just the boot. The future
/// optimization is a per-flash fast path selected from board facts -- the shape this tree already
/// uses everywhere else. Correct and part-agnostic first.
///
/// `_flash_flush_cache` ('F','C') is called first because that is the order the datasheet's own
/// documented sequence uses (2.8.3.1.3): it enables the XIP cache and clears any IO forcing left on
/// QSPI CSn. It is a no-op on a cache that is already clean, so it costs 4 instructions to not
/// depend on what the mask ROM happened to leave behind.
///
/// The result is position-independent (PC-relative literals only, no self-referencing words), which
/// it must be: the ROM copies it to SRAM and runs it there, not at the address it was linked for.
#[cfg(feature = "arm32")]
pub fn rp2040_boot2() -> [u8; RP2040_BOOT2_BYTES] {
    use lamella_asm_arm32::{Encoder, Reg};
    /// Datasheet 2.8.3, table 178: the ROM's well-known low-memory layout. Both are 16-bit
    /// pointers -- the whole bootrom lives in the low 16 KB.
    const ROM_FUNC_TABLE_PTR: u8 = 0x14;
    const ROM_TABLE_LOOKUP_PTR: u8 = 0x18;
    /// `rom_table_code(c1, c2) = (c2 << 8) | c1` (datasheet 2.8.3.1).
    const fn rom_code(c1: u8, c2: u8) -> u32 {
        ((c2 as u32) << 8) | c1 as u32
    }

    let mut enc = Encoder::new();
    let flush_code_word = enc.new_label();
    let xip_code_word = enc.new_label();
    let vectors_word = enc.new_label();
    let vtor_word = enc.new_label();

    enc.movs_imm(Reg::R0, ROM_FUNC_TABLE_PTR).unwrap();
    enc.ldrh_imm(Reg::R4, Reg::R0, 0).unwrap();
    enc.movs_imm(Reg::R0, ROM_TABLE_LOOKUP_PTR).unwrap();
    enc.ldrh_imm(Reg::R5, Reg::R0, 0).unwrap();

    for code_word in [flush_code_word, xip_code_word] {
        enc.mov_reg(Reg::R0, Reg::R4);
        enc.ldr_literal(Reg::R1, code_word).unwrap();
        enc.blx(Reg::R5);
        enc.movs_imm(Reg::R1, 1).unwrap();
        enc.orrs(Reg::R0, Reg::R1).unwrap();
        enc.blx(Reg::R0);
    }

    enc.ldr_literal(Reg::R0, vectors_word).unwrap();
    enc.ldr_literal(Reg::R1, vtor_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_imm(Reg::R1, Reg::R0, 4).unwrap();
    enc.ldr_imm(Reg::R0, Reg::R0, 0).unwrap();
    enc.mov_reg(Reg::SP, Reg::R0);
    enc.bx(Reg::R1);

    enc.align_to_word();
    enc.bind_label(flush_code_word);
    enc.emit_word(rom_code(b'F', b'C'));
    enc.bind_label(xip_code_word);
    enc.emit_word(rom_code(b'C', b'X'));
    enc.bind_label(vectors_word);
    enc.emit_word(RP2040_VECTOR_BASE);
    enc.bind_label(vtor_word);
    enc.emit_word(SCB_VTOR);
    let stub = enc.finish().expect("the rp2040 boot2 stub assembles").bytes;

    assert!(
        stub.len() <= RP2040_BOOT2_PAYLOAD,
        "the rp2040 stage 2 must fit the mask ROM's 252-byte payload"
    );
    let mut boot2 = [0u8; RP2040_BOOT2_BYTES];
    boot2[..stub.len()].copy_from_slice(&stub);
    let checksum = boot2_checksum(&boot2[..RP2040_BOOT2_PAYLOAD]);
    boot2[RP2040_BOOT2_PAYLOAD..].copy_from_slice(&checksum.to_le_bytes());
    boot2
}

/// The checksum the RP2040 mask ROM validates before it will run a stage 2, over the first 252
/// bytes, stored little-endian in the last 4. Datasheet 2.8.1.3.1 states it as five parameters and
/// this is written from those, not from the name they add up to (which is CRC-32/MPEG-2 -- a
/// mnemonic, where the parameters are the specification):
///
/// > Polynomial: `0x04c11db7` / Input reflection: no / Output reflection: no /
/// > Initial value: `0xffffffff` / Final XOR: `0x00000000`
#[cfg(feature = "arm32")]
fn boot2_checksum(payload: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in payload {
        crc ^= (byte as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// The RP2040 image's heap floor: above its statics window and the runtime archive's own statics.
#[cfg(feature = "arm32")]
const RP2040_HEAP_BASE: u32 = 0x2001_0000;

/// Wraps AOT-lowered Cortex-M code in a flashable RP2040 image: [`rp2040_boot2`] at flash offset 0,
/// then the vector table at [`RP2040_VECTOR_BASE`] and a reset stub that seeds and zeroes RAM,
/// stamps [`RP2040_BOOT_MAGIC`], calls the entry, stores `[RP2040_DONE_MAGIC, return value]` in the
/// mailbox at [`RP2040_RESULT_ADDR`], and parks.
///
/// The shape past the boot2 is [`rp2350_boot_image`]'s, deliberately, and the differences are the
/// two parts' own: the RP2040 has no PICOBIN `IMAGE_DEF` (its mask ROM checksums a stage 2 instead
/// of scanning the image), and its RAM is 264 KB rather than 520.
#[cfg(feature = "arm32")]
pub fn rp2040_boot_image(entry_offset: u32, code: &[u8]) -> Vec<u8> {
    use lamella_asm_arm32::{Encoder, Reg};
    /// Link base for the program text, past the vector table + reset stub region.
    const CODE_BASE: u32 = RP2040_VECTOR_BASE + 0x100;
    /// Top of the 264 KB SRAM window (SRAM0-3 256 KB + SRAM4/5 2x4 KB, contiguous); the stack
    /// descends from here. The serve firmware for this part uses the
    /// serve firmware -- one part, one stack top.
    const SP_TOP: u32 = 0x2004_2000;
    /// The bump allocator's high-water pointer word -- the fixed address runtime-support uses.
    const HEAP_PTR: u32 = 0x2000_0100;
    /// The bump heap grows up from here.
    const HEAP_BASE: u32 = RP2040_HEAP_BASE;
    /// The stub ZEROES [ZERO_START, ZERO_END) before managed code runs: power-on RAM is garbage on
    /// real silicon (the statics window's word 0 is the EH tag; garbage there HardFaults startup).
    const ZERO_START: u32 = 0x2000_0100;
    const ZERO_END: u32 = HEAP_BASE + 0x1_0000;
    /// One past the last byte the bump allocator may hand out; a zero here means "no heap", so
    /// seeding it is not optional. The ceiling is the band this stub actually PREPARED -- handing
    /// out memory it never cleared would seed live objects from power-on garbage, which on a
    /// mark-compact heap is a wrong ROOT and not merely a wrong value.
    const HEAP_LIMIT: u32 = ZERO_END;

    let entry_addr = (CODE_BASE + entry_offset) | 1;
    const FAULT_OFF: u32 = 16 * 4;
    const STUB_OFF: u32 = FAULT_OFF + 2;
    let mut enc = Encoder::new();
    enc.emit_word(SP_TOP);
    enc.emit_word((RP2040_VECTOR_BASE + STUB_OFF) | 1);
    for _ in 2..16 {
        enc.emit_word((RP2040_VECTOR_BASE + FAULT_OFF) | 1);
    }
    debug_assert_eq!(enc.position(), FAULT_OFF);
    let fault = enc.new_label();
    enc.bind_label(fault);
    enc.b(fault);
    debug_assert_eq!(enc.position(), STUB_OFF);

    let vtor_word = enc.new_label();
    let vectors_word = enc.new_label();
    let zero_start_word = enc.new_label();
    let zero_end_word = enc.new_label();
    let heap_ptr_word = enc.new_label();
    let heap_base_word = enc.new_label();
    let heap_limit_word = enc.new_label();
    let boot_magic_word = enc.new_label();
    let done_magic_word = enc.new_label();
    let result_word = enc.new_label();
    let result_hi_word = enc.new_label();
    let entry_word = enc.new_label();
    enc.ldr_literal(Reg::R0, vectors_word).unwrap();
    enc.ldr_literal(Reg::R1, vtor_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    emit_zero_band(&mut enc, zero_start_word, zero_end_word);
    enc.ldr_literal(Reg::R0, heap_base_word).unwrap();
    enc.ldr_literal(Reg::R1, heap_ptr_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, heap_limit_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 4).unwrap();
    enc.ldr_literal(Reg::R0, boot_magic_word).unwrap();
    enc.ldr_literal(Reg::R1, result_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, entry_word).unwrap();
    enc.blx(Reg::R0);
    enc.ldr_literal(Reg::R1, result_hi_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    enc.ldr_literal(Reg::R0, done_magic_word).unwrap();
    enc.ldr_literal(Reg::R1, result_word).unwrap();
    enc.str_imm(Reg::R0, Reg::R1, 0).unwrap();
    let park = enc.new_label();
    enc.bind_label(park);
    enc.b(park);
    enc.align_to_word();
    enc.bind_label(vtor_word);
    enc.emit_word(SCB_VTOR);
    enc.bind_label(vectors_word);
    enc.emit_word(RP2040_VECTOR_BASE);
    enc.bind_label(zero_start_word);
    enc.emit_word(ZERO_START);
    enc.bind_label(zero_end_word);
    enc.emit_word(ZERO_END);
    enc.bind_label(heap_ptr_word);
    enc.emit_word(HEAP_PTR);
    enc.bind_label(heap_base_word);
    enc.emit_word(HEAP_BASE);
    enc.bind_label(heap_limit_word);
    enc.emit_word(HEAP_LIMIT);
    enc.bind_label(boot_magic_word);
    enc.emit_word(RP2040_BOOT_MAGIC);
    enc.bind_label(done_magic_word);
    enc.emit_word(RP2040_DONE_MAGIC);
    enc.bind_label(result_word);
    enc.emit_word(RP2040_RESULT_ADDR);
    enc.bind_label(result_hi_word);
    enc.emit_word(RP2040_RESULT_ADDR + 4);
    enc.bind_label(entry_word);
    enc.emit_word(entry_addr);
    let pad = ((CODE_BASE - RP2040_VECTOR_BASE) - enc.position()) as usize;
    enc.emit_bytes(&vec![0u8; pad]);
    enc.emit_bytes(code);
    let body = enc.finish().unwrap().bytes;

    let mut image = Vec::with_capacity(RP2040_BOOT2_BYTES + body.len());
    image.extend_from_slice(&rp2040_boot2());
    image.extend_from_slice(&body);
    image
}

/// Compiles a CIL assembly to ONE ARM/Thumb relocatable ELF object through the RELOCATING path
/// ([`arm32::lower_object`]): every method becomes a `STT_FUNC` symbol named `f<rid>` (so `f0` is the
/// startup -> `.cctor`s -> `Main`), cross-method calls become `R_ARM_THM_CALL` relocations, and any
/// soft-float helper a float op needs is an undefined `__aeabi_*` extern. A linker turns this into a
/// runnable image -- the bare-metal [`build_cortex_m`] resolves everything itself into a flat blob,
/// whereas this object path carries the call graph + the relocation-dependent features (float,
/// function pointers, native calls) the linker resolves. Emitting the object stays linker-free (the
/// driver/examples own the link step); the `hosted-csharp-arm` example links + runs the result.
///
/// The object is a Release build's ([`BuildKind`]): the optimized code, and an unread
/// `Main(string[] args)` is given null. [`build_object_with_corlib_debug`] builds either kind.
#[cfg(feature = "arm32")]
pub fn build_object(cil: &[u8]) -> Result<Vec<u8>, BuildError> {
    build_object_inner(cil, None, &[])
}

/// As [`build_object`], but with the REFERENCED assembly (corlib) attached for cross-assembly
/// vtable-slot agreement: a program type extending a referenced base numbers its slots INCLUDING the
/// base's inherited virtuals (as the referenced assembly numbers them itself), an inherited slot is an
/// extern vtable entry the linker resolves against [`build_library_object`]'s export of it, and a
/// `callvirt` naming a referenced method (a `MemberRef`, e.g. `object.GetHashCode()` on a base-typed
/// receiver) dispatches through that shared slot instead of static-devirtualizing.
///
/// The object is a Release build's ([`BuildKind`]): the optimized code, and an unread
/// `Main(string[] args)` is given null. [`build_object_with_corlib_debug`] builds either kind.
#[cfg(feature = "arm32")]
pub fn build_object_with_corlib(cil: &[u8], corlib: &[u8]) -> Result<Vec<u8>, BuildError> {
    build_object_inner(cil, Some(corlib), &[])
}

/// As [`build_object_with_corlib`], but the object also CARRIES DWARF for its own code: a
/// `.debug_line` program plus a `.debug_info`/`.debug_abbrev` compilation unit, relocated against
/// the object's function symbols so the linker supplies their virtual addresses.
///
/// This is the path a DEBUGGABLE DEVICE IMAGE comes from -- link the result and the debugger can map
/// a device PC to a C# file, line and function. `pdb` is the program's Portable PDB (what `lcsc`
/// writes beside the assembly); its sequence points are resolved here, up front, so the code
/// generator never needs the metadata layer.
///
/// **IT IS THE SAME BUILD, WITH DWARF ADDED.** This runs the same object build
/// [`build_object_with_corlib`] runs and asks it for debug info; it is not a second lowering of the
/// same program. Debug info describing a DIFFERENT build than the one flashed would be worse than
/// none, because every address in it would resolve and be wrong.
#[cfg(feature = "arm32")]
pub fn build_object_with_corlib_debug(
    cil: &[u8],
    corlib: &[u8],
    pdb: &lamella_metadata::PortablePdb,
    kind: BuildKind,
) -> Result<Vec<u8>, BuildError> {
    build_object_with_libraries_debug(cil, corlib, &[], pdb, kind)
}

/// Builds the program with its Portable PDB and the libraries that supply its external members.
#[cfg(feature = "arm32")]
pub fn build_object_with_libraries_debug(
    cil: &[u8],
    corlib: &[u8],
    libraries: &[&[u8]],
    pdb: &lamella_metadata::PortablePdb,
    kind: BuildKind,
) -> Result<Vec<u8>, BuildError> {
    build_object_core(cil, Some(corlib), libraries, false, false, Some(pdb), kind)
        .map(|(bytes, _)| bytes)
}

/// The PDB-derived text a compilation unit names, OWNED -- [`crate::debugmap::MethodSource`] borrows
/// its file, display name and sequence points, so they need a home that outlives the borrow.
#[cfg(feature = "arm32")]
struct MethodSources {
    files: Vec<alloc::string::String>,
    display: Vec<alloc::string::String>,
    points: Vec<Vec<(u32, u32, u32)>>,
    locals: Vec<Vec<crate::debugmap::LocalSlot>>,
    params: Vec<Vec<crate::debugmap::LocalSlot>>,
}

#[cfg(feature = "arm32")]
impl MethodSources {
    /// Resolves every method's sequence points ONCE, up front, where the PDB is. `funcs` is
    /// rid-indexed (index 0 is the entry trampoline), so each method's points land at its own index;
    /// a method the PDB says nothing about keeps an empty entry and is simply not described.
    fn resolve(pdb: &lamella_metadata::PortablePdb, assembly: &Assembly, count: usize) -> Self {
        let mut display: Vec<alloc::string::String> =
            alloc::vec![alloc::string::String::new(); count];
        let mut locals: Vec<Vec<crate::debugmap::LocalSlot>> = alloc::vec![Vec::new(); count];
        let mut params: Vec<Vec<crate::debugmap::LocalSlot>> = alloc::vec![Vec::new(); count];
        for type_def in assembly.type_defs() {
            let type_name = assembly.type_full_name(type_def.token()).unwrap_or_default();
            for method in type_def.methods() {
                if let Some(slot) = display.get_mut(method.rid() as usize) {
                    *slot = alloc::format!("{type_name}.{}", method.name().unwrap_or("?"));
                }
                if let Some(slot) = locals.get_mut(method.rid() as usize) {
                    *slot = crate::debugmap::local_slots(
                        &pdb.local_variables(method.rid()),
                        &method.local_variables(),
                    );
                }
                if let (Some(slot), Some(signature)) =
                    (params.get_mut(method.rid() as usize), method.signature())
                {
                    let named: alloc::vec::Vec<(u32, &str)> = method
                        .params()
                        .filter_map(|param| Some((param.sequence(), param.name()?)))
                        .collect();
                    *slot = crate::debugmap::param_slots(&named, &signature);
                }
            }
        }
        Self {
            locals,
            params,
            files: (0..count)
                .map(|rid| pdb.method_document(rid as u32).unwrap_or_default())
                .collect(),
            display,
            points: (0..count)
                .map(|rid| {
                    pdb.sequence_points(rid as u32)
                        .into_iter()
                        .filter(|p| !p.is_hidden)
                        .map(|p| (p.il_offset, p.start_line, p.start_column))
                        .collect()
                })
                .collect(),
        }
    }

    fn rows(&self) -> Vec<crate::debugmap::MethodSource<'_>> {
        (0..self.files.len())
            .map(|i| crate::debugmap::MethodSource {
                name: self.display[i].as_str(),
                file: self.files[i].as_str(),
                points: self.points[i].as_slice(),
                locals: self.locals[i].as_slice(),
                params: self.params[i].as_slice(),
            })
            .collect()
    }

    /// The compilation unit's name: the primary source file, i.e. the first method that has one.
    fn unit_name(&self) -> &str {
        self.files
            .iter()
            .find(|f| !f.is_empty())
            .map_or("", alloc::string::String::as_str)
    }
}

/// The `DW_AT_producer` string stamped into every compilation unit this backend emits.
#[cfg(feature = "arm32")]
const PRODUCER: &str = "Lamella AOT";

/// One past the highest method row `assembly` defines: the end of the rid-indexed functions a
/// program's lowering lays out, which start at 1 (index 0 is the startup).
#[cfg(feature = "arm32")]
fn program_method_end(assembly: &Assembly) -> usize {
    let mut end = 1;
    for type_def in assembly.type_defs() {
        for method in type_def.methods() {
            end = end.max(method.rid() as usize + 1);
        }
    }
    end
}

/// As [`build_object_with_corlib`], but with FURTHER referenced library assemblies -- the
/// multi-assembly deploy shape (program + corlib + e.g. a BSP or `System.Net.NetworkInformation`).
/// The whole ordered list `[corlib, libraries...]` flows: the startup chains every reference's
/// `.cctor`s (corlib's first, then the libraries in the given order), cross-assembly NAMES resolve
/// against the list first-declarer-wins, descriptor identity is assembly-qualified per reference,
/// and a cross-assembly `ldsfld`/`stsfld` lands on its OWNER's region symbol at the owner's slot.
/// Remaining N-reference gap: a program type EXTENDING a reference's type sees the base's
/// visible-portion-only field layout (the cross-assembly base-chain slice), so keep such
/// hierarchies single-assembly for now.
///
/// The object is a Release build's ([`BuildKind`]): the optimized code, and an unread
/// `Main(string[] args)` is given null. [`build_object_with_corlib_debug`] builds either kind.
#[cfg(feature = "arm32")]
pub fn build_object_with_libraries(
    cil: &[u8],
    corlib: &[u8],
    libraries: &[&[u8]],
) -> Result<Vec<u8>, BuildError> {
    build_object_inner(cil, Some(corlib), libraries)
}

/// Builds the ARM program object and the companion object containing its host arguments.
/// Link both objects into the same image. An empty argument list needs only the program object.
#[cfg(feature = "arm32")]
pub fn build_object_with_entry_arguments(
    cil: &[u8],
    corlib: &[u8],
    libraries: &[&[u8]],
    pdb: Option<&lamella_metadata::PortablePdb>,
    kind: BuildKind,
    arguments: &[Vec<u16>],
) -> Result<(Vec<u8>, Option<Vec<u8>>), BuildError> {
    let (count, data) = entry_arguments::object(arguments, entry_arguments::arm_header)?;
    let (program, _, _) =
        build_program_object(cil, Some(corlib), libraries, false, false, pdb, false, kind, count)?;
    Ok((program, data))
}

/// As [`build_object_with_libraries`], but DEFERRING instead of failing: a method whose body
/// fails CIL->MIR becomes an `Unreachable` trap body, one that fails object-scale encoding
/// becomes a `udf` trap stub, and the report lists both sets `(rid, name, why)` for the build
/// to PRINT -- deferral is never silent. The single-assembly device-demo bake (app + BSP +
/// System.Device sources compiled as ONE program assembly) is the customer: library-grade
/// surface rides along that the program never calls, gc-sections drops it unreached, and a
/// reached deferred method faults loud at its exact call site. `wide` targets a Mainline (M33)
/// part -- a far branch/`adr` relaxes to `B.W`/`ADR.W`; on a v6-M target (`false`) it splices a
/// literal-pool veneer instead. Either way a far reference ENCODES rather than deferring; the two
/// paths are byte-identical for a method with no out-of-reach reference.
///
/// The object is a Release build's ([`BuildKind`]): the optimized code, and an unread
/// `Main(string[] args)` is given null. [`build_object_with_corlib_debug`] builds either kind.
#[cfg(feature = "arm32")]
pub fn build_object_with_libraries_report(
    cil: &[u8],
    corlib: &[u8],
    libraries: &[&[u8]],
    wide: bool,
) -> Result<(Vec<u8>, LibraryBuildReport), BuildError> {
    build_object_core(cil, Some(corlib), libraries, true, wide, None, BuildKind::Release)
}

#[cfg(feature = "arm32")]
fn build_object_inner(
    cil: &[u8],
    corlib: Option<&[u8]>,
    libraries: &[&[u8]],
) -> Result<Vec<u8>, BuildError> {
    build_object_core(cil, corlib, libraries, false, false, None, BuildKind::Release).map(|(bytes, _)| bytes)
}

/// The matchers that the `catch` clauses call (`cil::DispatchMatch`'s `Matcher`), appended to a program's functions;
/// the answer is their symbols' names, in the same order. A library's own clause calls one for a class that a later
/// assembly can derive from, and a clause of the program's own code calls one for a class whose list is long. The
/// program's build sees every assembly of the image, so its matcher for a class answers 1 for the class's own tag and
/// for the tag of each class below it in any of them: the list that its own clause for that class would compare. One
/// matcher a class, however many clauses name it. The linker keeps a matcher only where a clause that it keeps calls it.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn append_catch_matchers(resolver: &MetadataResolver<'_>, funcs: &mut Vec<Function>) -> Vec<alloc::string::String> {
    use crate::cil::CallResolver;
    let mut lists: Vec<(u32, Vec<u32>)> = Vec::new();
    for (ordinal, library) in resolver.references().iter().enumerate() {
        let Some(view) = u8::try_from(ordinal).ok().and_then(|ordinal| resolver.rebased_on_reference(ordinal, Vec::new()))
        else {
            continue;
        };
        for type_def in library.type_defs() {
            for method in type_def.methods() {
                let Some(body) = method.body() else {
                    continue;
                };
                for clause in body.handlers.iter() {
                    let lamella_cil::EhKind::Catch(token) = &clause.kind else {
                        continue;
                    };
                    let operand = lamella_cil::Operand::Token(*token);
                    if view.is_catch_all_type(&operand) {
                        continue;
                    }
                    let Some(tag) = view.clause_matcher_tag(*token) else {
                        continue;
                    };
                    if !lists.iter().any(|(laid, _)| *laid == tag) {
                        lists.push((tag, resolver.matcher_tags(&view, *token)));
                    }
                }
            }
        }
    }
    for type_def in resolver.assembly().type_defs() {
        for method in type_def.methods() {
            let Some(body) = method.body() else {
                continue;
            };
            for clause in body.handlers.iter() {
                let lamella_cil::EhKind::Catch(token) = &clause.kind else {
                    continue;
                };
                let Some(tag) = resolver.program_clause_matcher_tag(*token) else {
                    continue;
                };
                let tags = resolver.subtype_tags(&lamella_cil::Operand::Token(*token));
                match lists.iter_mut().find(|(laid, _)| *laid == tag) {
                    Some((_, laid)) => {
                        for one in tags {
                            if !laid.contains(&one) {
                                laid.push(one);
                            }
                        }
                    }
                    None => lists.push((tag, tags)),
                }
            }
        }
    }
    lists.sort_unstable_by_key(|(tag, _)| *tag);
    lists
        .into_iter()
        .map(|(tag, tags)| {
            funcs.push(catch_matcher(&tags));
            cil::catch_matcher_symbol(tag)
        })
        .collect()
}

/// One matcher: 1 when its argument is one of `tags`, and 0 otherwise.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn catch_matcher(tags: &[u32]) -> Function {
    let i32t = MirType::I32;
    let (mut mb, args) = MirBuilder::new(&[i32t]);
    let mut answer = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 0 });
    for &tag in tags {
        let wanted = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: i64::from(tag) });
        let same = mb.emit(i32t, Inst::Compare { op: CmpOp::Eq, lhs: args[0], rhs: wanted });
        answer = mb.emit(i32t, Inst::Binary { op: BinOp::Or, lhs: answer, rhs: same });
    }
    mb.ret(answer);
    mb.finish(Some(i32t))
}

/// The `TypeRef` a `MemberRef`'s parent names, following a `TypeSpec` through to the generic
/// DEFINITION it instantiates.
///
/// A call into a generic type declared next door -- `Holder<int>::Get` -- is parented by a
/// `TypeSpec` rather than by the `TypeRef`, so a walk that read only the `TypeRef` case could not
/// see that the library supplying `Holder` was absent. `None` for a parent that names no referenced
/// type at all: a `TypeDef` is this assembly's own, and a `ModuleRef` or a `MethodDef` parent names
/// no assembly to blame.
#[cfg(feature = "arm32")]
fn member_parent_type_ref(assembly: &Assembly, parent: Token) -> Option<Token> {
    match parent.table() {
        table::TYPE_REF => Some(parent),
        table::TYPE_SPEC => {
            let SigType::GenericInst { definition, .. } = assembly.type_spec_signature(parent)?
            else {
                return None;
            };
            match *definition {
                SigType::Class(token) | SigType::ValueType(token)
                    if token.table() == table::TYPE_REF =>
                {
                    Some(token)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// The referenced assemblies whose members this program USES and that the build was not given.
///
/// Consulted only when a body has already failed to lower, so it can name the absent `-r` instead of
/// leaving the blame on whichever method happened to reach the missing definition first.
///
/// **Conservative on purpose, and the direction is the whole design.** A `TypeRef` counts when an
/// INSTRUCTION of some body names a member of it -- a method called, a field read, or a type constructed, all of
/// which are code that cannot lower without the definition. **A miss leaves the caller the
/// diagnostic they already had; a misfire hands them a confident wrong one**, and only one of those
/// is worth risking.
///
/// What a compiler writes beside the code does not count. Every csc-emitted assembly carries unresolvable
/// `System.Runtime.CompilerServices.*Attribute` references, whose constructors its CustomAttribute rows
/// name, and one built with `/unsafe` has a permission request, whose attribute's constructor no row names.
/// Counting them would blame `System.Runtime` on any unrelated lowering failure in any program. A library
/// that a program merely CONSTRUCTS is named like any other, and so is an attribute that it constructs.
/// A GENERIC library is named like any other: [`member_parent_type_ref`] follows a `TypeSpec` parent
/// through to the definition it instantiates, so `Holder<int>::Get` blames the assembly declaring
/// `Holder`.
#[cfg(feature = "arm32")]
fn used_unresolved_assemblies(
    assembly: &Assembly,
    references: &[&Assembly],
) -> Vec<alloc::string::String> {
    let mut members: alloc::collections::BTreeSet<u32> = alloc::collections::BTreeSet::new();
    let bodies = assembly
        .type_defs()
        .flat_map(|type_def| type_def.methods().collect::<Vec<_>>())
        .filter_map(|method| method.body());
    for body in bodies {
        for instruction in body.code.iter() {
            let lamella_cil::Operand::Token(token) = instruction.operand else {
                continue;
            };
            let named = match token.table() {
                table::METHOD_SPEC => assembly.method_spec_method(token),
                _ => Some(token),
            };
            if let Some(member) = named.filter(|named| named.table() == table::MEMBER_REF) {
                members.insert(member.row());
            }
        }
    }
    let mut missing: Vec<alloc::string::String> = Vec::new();
    for row in members {
        let owner = assembly
            .member_ref(row)
            .and_then(|member| member_parent_type_ref(assembly, member.parent()))
            .and_then(|parent| unsupplied_owner(assembly, parent, references));
        if let Some(owner) = owner
            && !missing.iter().any(|already| already == owner)
        {
            missing.push(owner.into());
        }
    }
    missing
}

/// The name of the assembly `type_ref` is scoped by, when that scope is an `AssemblyRef` and no
/// assembly of `references` declares the type: a reference the build was not given. `None` for a
/// type some reference declares, and for one scoped by anything else.
///
/// **ONE RULE FOR EVERY QUESTION OF THIS SHAPE**: [`used_unresolved_assemblies`] asks it of a whole
/// program and [`unsupplied_assemblies_used_by`] of one library method's body.
#[cfg(feature = "arm32")]
fn unsupplied_owner<'a>(
    assembly: &Assembly<'a>,
    type_ref: Token,
    references: &[&Assembly],
) -> Option<&'a str> {
    let row = assembly.type_ref(type_ref.row())?;
    let scope = row.resolution_scope();
    if scope.table() != table::ASSEMBLY_REF {
        return None;
    }
    if assembly.referenced_type(type_ref, references).is_some() {
        return None;
    }
    assembly.assembly_ref(scope.row()).and_then(|owner| owner.name())
}

/// The assemblies the body of method `rid` uses that `references` does not supply: for each type an
/// instruction names, directly or as the owner of a member or method it names, the name of the
/// assembly that scopes it when no reference declares it ([`unsupplied_owner`]).
///
/// Asked of a LIBRARY method that did not lower, so a program that reaches it is told which
/// assembly is missing rather than which operand failed. Unlike [`used_unresolved_assemblies`] it
/// reads one body, because a library is a menu: an assembly that one of its methods needs and
/// another does not is the answer for the first method only.
#[cfg(feature = "arm32")]
fn unsupplied_assemblies_used_by(
    assembly: &Assembly,
    rid: u32,
    references: &[&Assembly],
) -> Vec<alloc::string::String> {
    let mut missing: Vec<alloc::string::String> = Vec::new();
    let Some(body) = assembly.method(rid).and_then(|method| method.body()) else {
        return missing;
    };
    let member_owner = |member: Token| {
        assembly
            .member_ref(member.row())
            .and_then(|member| member_parent_type_ref(assembly, member.parent()))
    };
    for instruction in body.code.iter() {
        let lamella_cil::Operand::Token(token) = instruction.operand else {
            continue;
        };
        let owner = match token.table() {
            table::TYPE_REF | table::TYPE_SPEC => member_parent_type_ref(assembly, token),
            table::MEMBER_REF => member_owner(token),
            table::METHOD_SPEC => assembly
                .method_spec_method(token)
                .filter(|method| method.table() == table::MEMBER_REF)
                .and_then(member_owner),
            _ => None,
        };
        if let Some(name) = owner.and_then(|owner| unsupplied_owner(assembly, owner, references)) {
            if !missing.iter().any(|already| already == name) {
                missing.push(name.into());
            }
        }
    }
    missing
}

#[cfg(feature = "arm32")]
fn build_object_core(
    cil: &[u8],
    corlib: Option<&[u8]>,
    libraries: &[&[u8]],
    defer: bool,
    wide: bool,
    pdb: Option<&lamella_metadata::PortablePdb>,
    kind: BuildKind,
) -> Result<(Vec<u8>, LibraryBuildReport), BuildError> {
    build_program_object(cil, corlib, libraries, defer, wide, pdb, false, kind, 0)
        .map(|(bytes, report, _)| (bytes, report))
}

/// The PROGRAM object the linked tier links: [`build_object_with_libraries`]'s, with the program's
/// debug information when `pdb` is given, except that a MONOMORPHIZED body it cannot lower is emitted
/// as a trap and returned as a [`DeferredBody`] rather than refusing the program.
///
/// **A PROGRAM LOWERS INSTANTIATIONS IT NEVER USES, AND THAT IS WHY.** Its plan holds every closed
/// instantiation any assembly in the build names, the libraries' included, because a body the program
/// does lower can name one the program never spells. So a library that names `Span<byte>` puts every
/// method of `Span<byte>` into every program that references it, and one of them failing to lower
/// refused programs that never reach it. Its own methods stay strict: a method of the program that does
/// not lower is refused whether or not anything calls it.
#[cfg(feature = "linked")]
fn build_linked_program_object(
    cil: &[u8],
    corlib: &[u8],
    libraries: &[&[u8]],
    pdb: Option<&lamella_metadata::PortablePdb>,
    wide: bool,
    kind: BuildKind,
) -> Result<(Vec<u8>, Vec<DeferredBody>), BuildError> {
    build_program_object(cil, Some(corlib), libraries, false, wide, pdb, true, kind, 0)
        .map(|(bytes, _, deferred)| (bytes, deferred))
}

/// [`build_object_core`], and with `defer_monomorphized` the build
/// [`build_linked_program_object`] describes, which also returns what it deferred.
#[cfg(feature = "arm32")]
#[allow(clippy::too_many_arguments)]
fn build_program_object(
    cil: &[u8],
    corlib: Option<&[u8]>,
    libraries: &[&[u8]],
    defer: bool,
    wide: bool,
    pdb: Option<&lamella_metadata::PortablePdb>,
    defer_monomorphized: bool,
    kind: BuildKind,
    argument_count: u32,
) -> Result<(Vec<u8>, LibraryBuildReport, Vec<DeferredBody>), BuildError> {
    let assembly = read_assembly(cil)?;
    let reference = match corlib {
        Some(bytes) => Some(read_library(bytes)?),
        None => None,
    };
    let entry = find_main(&assembly);
    let library_assemblies: Vec<Assembly> = libraries
        .iter()
        .map(|lib| read_library(lib))
        .collect::<Result<_, _>>()?;
    let names = TypeNames::for_program(&assembly, reference.as_ref(), &library_assemblies);
    let (assembly, library_assemblies) = names.apply(assembly, &library_assemblies);
    let references: Vec<&Assembly> = reference.iter().chain(library_assemblies.iter()).collect();
    names.check_tables(&assembly, &references)?;
    let known_names = rows_of_known_names(&assembly, &references);
    let assembly = assembly.telling_apart(ToldApart::Rows(&known_names));
    let qualifiers = arm32::DescQualifiers {
        string: MetadataResolver::new(&assembly)
            .with_references(&references)
            .string_type_meta()
            .map(|m| m.handle.0),
        type_object_class: MetadataResolver::new(&assembly)
            .with_references(&references)
            .type_object_class_meta()
            .map(|m| m.handle.0),
        own: None,
        references: corlib
            .iter()
            .copied()
            .chain(libraries.iter().copied())
            .map(|bytes| alloc::format!("{:08x}", lamella_metadata::fnv1a32(0x811c_9dc5, bytes)))
            .collect(),
    };
    let mut monomorphized = Vec::new();
    let monomorphized_failure = if defer_monomorphized {
        MonomorphizedFailure::Defer(&mut monomorphized)
    } else {
        MonomorphizedFailure::Refuse
    };
    let (mut funcs, mut maps, cil_fails, seams, duplicates, thunks, plan) =
        lower_assembly_seams(&assembly, entry, &references, monomorphized_failure, kind, kind.is_debug(), false, true)?;
    refuse_duplicate_bodies(&duplicates)?;
    let cil_fail_rows: Vec<(u32, cil::CilError)> = if defer {
        for (rid, _) in &cil_fails {
            funcs[*rid as usize] = deferred_trap_body();
        }
        cil_fails
    } else {
        if let Some((rid, error)) = cil_fails.into_iter().next() {
            // A filter is explicit in the method body. A missing reference
            // elsewhere in the assembly cannot explain this refusal.
            if matches!(error, cil::CilError::UnsupportedControlFlow(cil::ControlFlowGap::ExceptionFilter)) {
                return Err(lower_cil_error(&assembly, rid, error));
            }
            let missing = used_unresolved_assemblies(&assembly, &references);
            if !missing.is_empty() {
                let supplied = references
                    .iter()
                    .filter_map(|a| a.assembly_name())
                    .map(alloc::string::String::from)
                    .collect();
                return Err(BuildError::UnresolvedAssemblyReference { missing, supplied });
            }
            return Err(lower_cil_error(&assembly, rid, error));
        }
        Vec::new()
    };
    if let (Some(entry_rid), Some(reference), Some(bytes)) = (entry, reference.as_ref(), corlib) {
        let mut reference_cctors: Vec<alloc::string::String> = Vec::new();
        let mut chain = |bytes: &[u8], assembly: &Assembly| {
            let prefix = library_prefix(bytes);
            reference_cctors.extend(
                reference_startup_cctors(assembly)
                    .into_iter()
                    .map(|rid| alloc::format!("{prefix}f{rid}")),
            );
        };
        chain(bytes, reference);
        for (lib_bytes, lib_assembly) in libraries.iter().zip(&library_assemblies) {
            chain(lib_bytes, lib_assembly);
        }
        let argument = entry_argument(&assembly, &references, entry_rid, kind, argument_count)?;
        if entry_args_withheld(&argument) {
            if let Some(arg) = maps
                .get_mut(entry_rid as usize)
                .and_then(|map| map.arg_values.get_mut(0))
            {
                *arg = None;
            }
        }
        funcs[0] = startup_with_references(
            find_native_export(&assembly, "lamella_time_init"),
            &reference_cctors,
            &startup_cctors(&assembly, &references),
            MetadataResolver::new(&assembly).with_type_init_thunks(thunks.clone()).addressed_static_init(entry_rid),
            entry_rid,
            argument,
            void_exit_status(&assembly, &references, entry_rid),
        );
    }
    let resolver = MetadataResolver::new(&assembly)
        .with_references(&references)
        .with_monomorphized(plan)
        .with_type_init_thunks(thunks);
    let mut descriptors = resolver.image_descriptors();
    let mut names = object_symbol_names(&assembly, funcs.len());
    names.extend(append_enum_to_string(
        &assembly,
        &resolver,
        &mut funcs,
        &mut descriptors,
        "",
    ));
    names.extend(value_equals::append(&resolver, &mut funcs, &mut descriptors, ""));
    names.extend(append_catch_matchers(&resolver, &mut funcs));
    let mut statics = assembly_statics(cil, &assembly, true, resolver.monomorphized(), resolver.references());
    caught_exception::append(&resolver, &mut statics, &mut funcs, &mut names)?;
    let mut readers = reflection::append(&resolver, &mut funcs, &descriptors)?;
    readers.reserve_statics(&mut statics)?;
    names.append(&mut readers.names);
    replace_exception_message(&assembly, &mut funcs);
    entry_arguments::share_empty_literal(&assembly, &references, &mut funcs, &mut names);
    let funcs = funcs;
    let name_refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    let display_names = method_display_names(&assembly, funcs.len());
    let mut silent_edges = silent_seam_call_edges(&assembly, &funcs, &seams, &display_names);
    silent_edges.extend(imported_silent_seam_edges(&funcs, &references, &display_names));
    if !defer {
        refuse_silent_seam_edges(&silent_edges)?;
    }
    readers.descriptors(&resolver, &mut descriptors)?;
    append_reference_descriptors(&funcs, &resolver, &mut descriptors)?;
    {
        let owner_images: Vec<&[u8]> = corlib
            .into_iter()
            .chain(libraries.iter().copied())
            .collect();
        point_referenced_enums_at_their_owner(&resolver, &owner_images, &mut descriptors);
        value_equals::point_references(&resolver, &owner_images, &mut descriptors);
    }
    refuse_unrecorded_statics(&statics)?;
    if !defer {
        let sources = pdb.map(|pdb| MethodSources::resolve(pdb, &assembly, funcs.len()));
        let rows = sources.as_ref().map(MethodSources::rows);
        let debug = match (&sources, &rows) {
            (Some(sources), Some(rows)) => Some(crate::debugmap::ObjectDebug {
                source_maps: &maps,
                methods: rows,
                unit_name: sources.unit_name(),
                producer: PRODUCER,
            }),
            _ => None,
        };
        let debug_bodies = match kind {
            BuildKind::Debug => 1..program_method_end(&assembly),
            BuildKind::Release => 0..0,
        };
        let mode = arm32::ObjectBuildMode {
            emit_entry: true, defer_encode: false, qualifiers: &qualifiers, wide: false, debug_bodies,
        };
        let bytes = arm32::lower_object_with_records(
            &funcs, &name_refs, &[], &descriptors, Some(&statics), &mode, debug.as_ref(), &readers.records, Some(&resolver),
        )
        .map(|(bytes, ..)| bytes)
        .map_err(BuildError::LowerArm)?;
        let report = LibraryBuildReport::default();
        let deferred = deferred_bodies(&report, monomorphized, &names, &[])?;
        return Ok((bytes, report, deferred));
    }
    let mode = arm32::ObjectBuildMode {
        emit_entry: true, defer_encode: true, qualifiers: &qualifiers, wide, debug_bodies: 0..0,
    };
    let (bytes, emit_stubs, _) = arm32::lower_object_with_records(
        &funcs, &name_refs, &[], &descriptors, Some(&statics), &mode, None, &readers.records, Some(&resolver),
    )
    .map_err(BuildError::LowerArm)?;
    let name_of = |rid: usize| {
        display_names
            .get(rid)
            .cloned()
            .flatten()
            .unwrap_or_else(|| alloc::format!("f{rid}"))
    };
    let report = LibraryBuildReport {
        cil_fails: cil_fail_rows
            .into_iter()
            .map(|(rid, error)| (rid, name_of(rid as usize), alloc::format!("{error:?}")))
            .collect(),
        emit_stubs: emit_stubs
            .into_iter()
            .map(|(index, error)| (index as u32, name_of(index), alloc::format!("{error:?}")))
            .collect(),
        unsynthesized_seams: unsynthesized_seam_rows(
            &assembly,
            &seams,
            &display_names,
            &names,
            &vtable_slot_rids(&resolver),
        ),
        silent_seam_edges: silent_edges,
    };
    let deferred = deferred_bodies(&LibraryBuildReport::default(), monomorphized, &names, &[])?;
    Ok((bytes, report, deferred))
}

/// Appends the REFERENCE-OWNED descriptors a lowered module mentions but this assembly does not
/// declare, each with the OWNER's rich meta (payload + cross-assembly vtable + base chain, via
/// [`MetadataResolver::reference_type_meta`]). An `Alloc` of a referenced class needs it so the
/// object's `obj-4` dispatches the owner's overrides -- and a cast/box/unbox identity
/// (`TypeDescAddr`, feeding the address compares and `CastClassScan`) needs it just as much: with
/// cast and box handles now OWNER-QUALIFIED, an object that only casts against a referenced type
/// would otherwise lay a MINIMAL descriptor under the type's canonical qualified name and -- in a
/// program, where descriptors are STRONG -- clobber the owner's rich WEAK copy at the link's
/// dedupe, breaking every virtual dispatch through it. Array and unresolved handles pass through
/// untouched (`reference_type_meta` only answers for reference-owned handles).
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
/// The symbol prefix a LIBRARY object's names carry: `L{fnv1a32 of the assembly's CIL}.`, which
/// discriminates one library's `f{rid}` from another's. A program object passes `""`.
///
/// ONE FUNCTION FOR THE SAME REASON [`enum_tostring_symbol`] IS: the formula was spelled out at every
/// site that needed it, and a consumer reconstructing a producer's symbol has to derive the identical
/// string from the identical bytes or the link fails somewhere neither site can see.
fn library_prefix(image: &[u8]) -> alloc::string::String {
    alloc::format!("L{:08x}.", lamella_metadata::fnv1a32(0x811c_9dc5, image))
}

/// The symbol an assembly's synthesized enum `ToString` is exported under: `prefix` is the library
/// discriminator (`L{fnv1a32(CIL)}.`, empty for a program object) and `token` the enum's TypeDef.
///
/// ONE FUNCTION BECAUSE TWO SITES MUST AGREE ON IT AND THEY ARE IN DIFFERENT PASSES:
/// [`append_enum_to_string`] emits the definition, and [`point_referenced_enums_at_their_owner`]
/// reconstructs the same name in a CONSUMER build to point a reference descriptor at it. Spelled
/// twice they could drift by a character and the failure would land at a third party's link, in a
/// program that did nothing wrong.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn enum_tostring_symbol(prefix: &str, token: u32) -> alloc::string::String {
    alloc::format!("{prefix}__lamella_enum_tostring_{token:08x}")
}

/// Point every REFERENCED enum's `ToString` slot at the body its OWNER already exports.
///
/// THE NAMED GAP [`append_enum_to_string`] CARRIES. A consumer builds its own copy of a referenced
/// type's descriptor and fills the vtable from the OWNER'S METADATA, which knows nothing of the body
/// the owner's build appended and patched into its own `TypeMeta`. So a corlib enum dispatched to the
/// inherited `Object.ToString` and rendered as its TYPE NAME: `System.DayOfWeek` where .NET prints
/// `Wednesday`, on the box-and-`WriteLine(object)` path and on a direct `.ToString()` alike, for every
/// enum corlib declares. A program's OWN enums were always right, which is what made it look like
/// enum rendering worked.
///
/// REPOINTED RATHER THAN RE-SYNTHESIZED, so one body per enum serves every assembly that links it.
/// The owner exports it under a name this build can reconstruct without asking the owner anything:
/// `L{fnv1a32(owner CIL)}.__lamella_enum_tostring_{token}`, the discriminated form
/// [`append_enum_to_string`] emits for a library. `owner_images` is the reference assemblies' raw
/// bytes IN REFERENCE ORDER, because the ordinal in a reference-owned handle indexes that list and
/// the hash is taken over those bytes.
///
/// The predicate is the OWNER's, deliberately: an enum with an underlying type, at least one member,
/// and a nullary `ToString` slot -- the same three conditions that decide whether the symbol was
/// emitted at all. A fourth condition would repoint a slot at a name nothing defines, and while that
/// fails LOUDLY at the link rather than silently at run time, it fails in a program that did nothing
/// wrong.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn point_referenced_enums_at_their_owner(
    resolver: &MetadataResolver,
    owner_images: &[&[u8]],
    descriptors: &mut [crate::resolver::TypeMeta],
) {
    let target = TargetLayout::ilp32();
    for meta in descriptors.iter_mut() {
        let Some((ordinal, _)) = crate::resolver::reference_handle_parts(meta.handle) else {
            continue;
        };
        let Some(image) = owner_images.get(ordinal) else {
            continue;
        };
        let Some(owner) = resolver.references().get(ordinal).copied() else {
            continue;
        };
        let Some((_, token)) = crate::resolver::reference_handle_parts(meta.handle) else {
            continue;
        };
        let Some(type_def) = owner.type_def(token & 0x00ff_ffff) else {
            continue;
        };
        let own_token = type_def.token();
        if crate::resolver::enum_underlying(owner, own_token, &[], &target).is_none() {
            continue;
        }
        if enum_members(&type_def).is_empty() && !enum_numeric_fallback(&type_def) {
            continue;
        }
        let Some(slot) = resolver.reference_nullary_vtable_slot(meta.handle, "ToString") else {
            continue;
        };
        let Some(entry) = meta.vtable.get_mut(slot) else {
            continue;
        };
        let prefix = library_prefix(image);
        *entry = crate::resolver::VtableEntry::Extern(enum_tostring_symbol(&prefix, own_token.0));
    }
}

fn array_dispatch(handle: TypeHandle, base: &crate::resolver::TypeMeta) -> crate::resolver::TypeMeta {
    crate::resolver::TypeMeta {
        handle,
        type_tag: 0,
        vtable: base.vtable.clone(),
        itable: base.itable.clone(),
        base: Some(base.handle),
        words: None,
        pointee: None,
        reflection_kind: crate::resolver::ARRAY_TYPE_KIND,
        exported: false,
        finalizer_slot: None,
        laid_by_owner: false,
        full_name: None,
    }
}

fn append_reference_descriptors(
    funcs: &[Function],
    resolver: &MetadataResolver,
    descriptors: &mut Vec<crate::resolver::TypeMeta>,
) -> Result<(), BuildError> {
    let mut added: Vec<u32> = Vec::new();
    let mut literals = alloc::collections::BTreeMap::new();
    // Generic collection interfaces belong to vectors alone. The caller
    // checks the element type and selects the method in `vector_interfaces`.
    let array_base = resolver.system_array_meta();
    if !descriptors.is_empty()
        || funcs.iter().any(|f| {
        f.blocks.iter().flat_map(|b| &b.insts).any(|(_, i)| {
            matches!(
                i,
                Inst::StringLiteral { .. } | Inst::StringConcat { .. } | Inst::IntToString { .. }
            )
        })
    }) {
        if let Some(meta) = resolver.string_type_meta() {
            if !descriptors.iter().any(|d| d.handle == meta.handle) {
                added.push(meta.handle.0);
                descriptors.push(meta);
            }
        }
    }
    if let Some(meta) = resolver.type_object_class_meta() {
        if !descriptors.iter().any(|d| d.handle == meta.handle) {
            added.push(meta.handle.0);
            descriptors.push(meta);
        }
    }
    for func in funcs {
        for block in &func.blocks {
            for (_, inst) in &block.insts {
                let array = match inst {
                    Inst::AllocArray { handle, .. }
                    | Inst::AllocArray2D { handle, .. }
                    | Inst::AllocArrayMD { handle, .. } => Some(*handle),
                    Inst::TypeDescLiteral { handle, words, element, .. } => {
                        let handle = TypeHandle(*handle);
                        let header = crate::resolver::array_header(words);
                        if let Some((rank, _, _)) = header
                            && crate::resolver::is_reflected_array(handle)
                        {
                            let shape = (rank, TypeHandle(element.ok_or(BuildError::Parse)?));
                            if let Some(previous) = literals.insert(handle, shape)
                                && previous != shape
                            {
                                return Err(BuildError::UnmetDemand("conflicting array type identities".into()));
                            }
                        }
                        header.map(|_| handle)
                    }
                    _ => None,
                };
                if let (Some(handle), Some(base)) = (array, array_base.as_ref()) {
                    let known = descriptors.iter().any(|d| d.handle == handle)
                        || added.contains(&handle.0);
                    if !known {
                        added.push(handle.0);
                        descriptors.push(array_dispatch(handle, base));
                    }
                }
                let handle = match inst {
                    Inst::Alloc { handle, .. } | Inst::TypeDescAddr { handle } => *handle,
                    Inst::TypeDescLiteral { element: Some(element), .. } => TypeHandle(*element),
                    Inst::AllocArray {
                        element: Some(handle),
                        ..
                    }
                    | Inst::AllocArray2D {
                        element: Some(handle),
                        ..
                    }
                    | Inst::AllocArrayMD {
                        element: Some(handle),
                        ..
                    } => *handle,
                    _ => continue,
                };
                let known =
                    descriptors.iter().any(|d| d.handle == handle) || added.contains(&handle.0);
                if !known {
                    if let Some(meta) = resolver.reference_type_meta(handle) {
                        added.push(handle.0);
                        descriptors.push(meta);
                    }
                }
            }
        }
    }
    // Follow the element links after all reference descriptors are present.
    // The name of an array of matrices is the leaf name followed by [,][].
    for &handle in literals.keys() {
        let mut suffix = alloc::string::String::new();
        let mut leaf = handle;
        while let Some(&(rank, element)) = literals.get(&leaf) {
            suffix = alloc::format!("[{}]{suffix}", ",".repeat((rank - 1) as usize));
            leaf = element;
        }
        if let Some(name) = descriptors.iter().find(|d| d.handle == leaf)
            .and_then(|d| d.full_name.as_deref())
            .map(|name| alloc::format!("{name}{suffix}").into_boxed_str())
            && let Some(meta) = descriptors.iter_mut().find(|d| d.handle == handle)
        {
            meta.full_name = Some(name);
        }
    }
    let mut i = 0;
    while i < descriptors.len() {
        if let Some(base) = descriptors[i].descriptor_link() {
            let known = descriptors.iter().any(|d| d.handle == base);
            if !known {
                if let Some(meta) = resolver.reference_type_meta(base) {
                    descriptors.push(meta);
                }
            }
        }
        i += 1;
    }
    Ok(())
}

/// Synthesizes a `ToString()` for every enum this assembly declares and points that enum's ToString
/// vtable slot at it, returning one symbol name per appended function (the caller extends its symbol
/// table by them, in the same order).
///
/// WHY THERE IS ANYTHING TO SYNTHESIZE. `Console.WriteLine(e)` on an enum is `box` then
/// `WriteLine(object)` then a virtual `ToString()`, so by the time the call happens the enum's static
/// type is gone and only the receiver's descriptor can answer. Corlib's `System.Enum` deliberately
/// declares no parameterless `ToString` -- its comment says the call "arrives as a `constrained.
/// callvirt object::ToString()`, which the VES renders in place" -- which is true of the interpreter
/// and has no counterpart here, because until this pass runs NO ENUM MEMBER NAME EXISTS ANYWHERE IN
/// AN AOT IMAGE. The slot therefore held the synthesized `Object::ToString`, which answers the
/// descriptor's NAME word, and every enum printed as its own TYPE name (`Color` for `Color.Green`).
/// That is correct .NET behaviour for a type that overrides nothing -- the defect is the missing
/// override, and this is it. A call-site rewrite cannot serve: the token is present only at the
/// statically-typed `c.ToString()`, and every print goes through the object-typed path instead.
///
/// The member names and values are compile-time constants (`Field` rows with a `Constant`), so the
/// body is a compare chain over the boxed payload returning a literal per member -- no runtime table,
/// no metadata on device, and nothing for the collector to trace.
///
/// THE SLOT IS FOUND BY NAME, never by index ([`MetadataResolver::nullary_vtable_slot`]). An enum's
/// vtable is `System.Object`'s three slots whenever `ValueType` and `Enum` declare no virtuals of
/// their own -- but a body placed at a guessed index would be a wrong method under a right name, and a
/// test that only reads the printed string would pass on it.
///
/// - A referenced enum uses its owner's implementation through
///   [`point_referenced_enums_at_their_owner`].
/// - THE NUMERIC FALLBACK is emitted only where an unmatched value renders EXACTLY as a signed 32-bit
///   decimal, which is every underlying type but `uint`, `long` and `ulong` ([`enum_numeric_fallback`]).
///   Those three keep the type name for an unmatched value -- what a non-overriding type answers with
///   -- rather than a plausible wrong number; the backend has no unsigned-32 or 64-bit integer
///   formatter to call, and adding one is a separate change with its own proof.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn append_enum_to_string(
    assembly: &Assembly,
    resolver: &MetadataResolver,
    funcs: &mut Vec<Function>,
    descriptors: &mut [crate::resolver::TypeMeta],
    prefix: &str,
) -> Vec<alloc::string::String> {
    let target = TargetLayout::ilp32();
    let mut names = Vec::new();
    for type_def in assembly.type_defs() {
        let token = type_def.token();
        let Some(underlying) = crate::resolver::enum_underlying(assembly, token, &[], &target) else {
            continue;
        };
        let members = enum_members(&type_def);
        let Some(meta) = descriptors
            .iter_mut()
            .find(|d| d.handle == TypeHandle(token.0))
        else {
            continue;
        };
        let Some(slot) = resolver.nullary_vtable_slot(type_def, "ToString") else {
            continue;
        };
        let Some(entry) = meta.vtable.get_mut(slot) else {
            continue;
        };
        let storage = enum_storage(&type_def);
        let fallback = enum_numeric_fallback(&type_def);
        let flags = underlying == MirType::I32
            && assembly.has_attribute(token, "System", "FlagsAttribute");
        let index = funcs.len() as u32;
        funcs.push(if members.is_empty() {
            // With no constants every value takes the numeric fallback, even for [Flags].
            if !fallback {
                continue;
            }
            enum_number_body(storage)
        } else if flags {
            enum_flags_to_string_body(&members, storage, fallback)
        } else {
            enum_to_string_body(&members, underlying, storage, fallback)
        });
        *entry = crate::resolver::VtableEntry::Func(index);
        names.push(enum_tostring_symbol(prefix, token.0));
    }
    names
}

/// Implements the native `System.Exception.Message` getter. A thrown object
/// retains the message its constructor stored. An exception without a message
/// uses the type name from its descriptor.
///
/// A referencing assembly builds its own descriptor and names the getter by
/// its external symbol. Replacing the body at that symbol serves these callers
/// as well as calls inside the core library. An override keeps its own body.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn replace_exception_message(assembly: &Assembly, funcs: &mut [Function]) {
    let Some(type_def) = assembly.find_type("System", "Exception") else {
        return;
    };
    let Some(message_offset) = type_def
        .fields()
        .find(|field| !field.is_static() && field.name() == Some("_message"))
        .and_then(|field| assembly.field_offset(field.token(), &TargetLayout::ilp32()))
    else {
        return;
    };
    for method in type_def.methods() {
        if method.name() != Some("get_Message") {
            continue;
        }
        let rid = method.token().row() as usize;
        if let Some(slot) = funcs.get_mut(rid) {
            *slot = exception_message_body(message_offset);
        }
    }
}

/// Reads the stored message first, including an empty string. The fallback
/// takes the name from the receiver so a catch through a base class still
/// reports the runtime type.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn exception_message_body(message_offset: u32) -> Function {
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let object = params[0];
    let from_field = mb.block();
    let from_type_name = mb.block();
    mb.at(0);
    let stored = mb.emit(
        objt,
        Inst::FieldLoad {
            base: object,
            offset: message_offset,
        },
    );
    mb.branch(stored, from_field, from_type_name);
    mb.at(from_field);
    mb.ret(stored);
    mb.at(from_type_name);
    let descriptor = mb.emit(MirType::I32, Inst::LoadTypeDesc { object });
    let text = mb.emit(objt, Inst::TypeName { descriptor });
    mb.ret(text);
    mb.finish(Some(objt))
}

/// An enum's members in DECLARATION order -- its static fields carrying a `Constant`, which is every
/// field but the instance `value__` that holds the underlying storage.
///
/// Declaration order is what makes a DUPLICATE value answer the way .NET does: `Enum.GetName` reads a
/// by-value sort of the same rows, and a stable sort leaves equal values in metadata order, so the
/// FIRST-DECLARED name wins there and in the compare chain below.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn enum_members(type_def: &lamella_metadata::TypeDef) -> Vec<(alloc::string::String, i64)> {
    let mut members = Vec::new();
    for field in type_def.fields() {
        if !field.is_static() {
            continue;
        }
        let (Some(name), Some(constant)) = (field.name(), field.constant()) else {
            continue;
        };
        let value = match constant {
            lamella_metadata::ConstantValue::Bool(v) => i64::from(v),
            lamella_metadata::ConstantValue::Char(v) => i64::from(v),
            lamella_metadata::ConstantValue::I1(v) => i64::from(v),
            lamella_metadata::ConstantValue::U1(v) => i64::from(v),
            lamella_metadata::ConstantValue::I2(v) => i64::from(v),
            lamella_metadata::ConstantValue::U2(v) => i64::from(v),
            lamella_metadata::ConstantValue::I4(v) => i64::from(v),
            lamella_metadata::ConstantValue::U4(v) => i64::from(v),
            lamella_metadata::ConstantValue::I8(v) => v,
            lamella_metadata::ConstantValue::U8(v) => v as i64,
            _ => continue,
        };
        members.push((alloc::string::String::from(name), value));
    }
    members
}

/// The width of an enum in memory and whether it has a sign, for every type under an enum that fits a register. The instance
/// field gives that type, even when the enum has no named constants (ECMA-335 II.14.3).
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn enum_storage(type_def: &lamella_metadata::TypeDef) -> Option<(u32, bool)> {
    Some(match type_def.fields().find(|field| !field.is_static())?.signature()? {
        SigType::I1 => (1, true),
        SigType::U1 | SigType::Boolean => (1, false),
        SigType::I2 => (2, true),
        SigType::U2 | SigType::Char => (2, false),
        SigType::I4 => (4, true),
        SigType::U4 => (4, false),
        _ => return None,
    })
}

/// Whether an UNMATCHED value of this enum renders exactly as a signed 32-bit decimal -- the only
/// integer formatting the backend can emit inline ([`Inst::IntToString`]).
///
/// True for every underlying type whose whole range fits in `i32`: `bool`, `char`, `sbyte`, `byte`,
/// `short`, `ushort`, `int`. False for `uint` (values at or above 2^31 would print negative) and for
/// `long`/`ulong` (which do not fit at all). A false answer does not stop the member names being
/// synthesized -- only the no-match arm changes, and it keeps the type name a non-overriding type
/// already answers with, rather than a number that is right for most values and silently wrong for
/// the rest.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn enum_numeric_fallback(type_def: &lamella_metadata::TypeDef) -> bool {
    !matches!(enum_storage(type_def), None | Some((4, false)))
}

/// Reads the value of the enum in the box `object`. `Array.GetValue` fills no more of a box than the element has, so the
/// bytes past a short value say nothing: it is read at its own width, and extended as its type says (ECMA-335 I.12.1.2).
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn boxed_enum_value(mb: &mut MirBuilder, object: ValueId, underlying: MirType, storage: Option<(u32, bool)>) -> ValueId {
    match storage {
        Some((width, signed)) if width < 4 => {
            let address = mb.emit(MirType::I32, Inst::Convert { value: object, kind: ConvKind::RefToInt });
            mb.emit(MirType::I32, Inst::Load { address, width, signed })
        }
        _ => mb.emit(underlying, Inst::FieldLoad { base: object, offset: 0 }),
    }
}

/// `ToString()` of an enum with no named constants: the number.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn enum_number_body(storage: Option<(u32, bool)>) -> Function {
    let (mut mb, params) = MirBuilder::new(&[MirType::ObjectRef]);
    mb.at(0);
    let value = boxed_enum_value(&mut mb, params[0], MirType::I32, storage);
    let text = mb.emit(MirType::ObjectRef, Inst::IntToString { value });
    mb.ret(text);
    mb.finish(Some(MirType::ObjectRef))
}

/// The MIR for one enum's `ToString()`: read the boxed payload, compare it against each member's
/// constant in declaration order, and return that member's name as a string literal.
///
/// The payload is at offset 0 of the object -- `box` lowers to an `Alloc` plus
/// `FieldStore { offset: 0 }`, so this is the same read `unbox.any` makes, at the same width (the
/// enum's underlying [`MirType`], so a `long`-backed enum compares both words).
///
/// With no member matching, `numeric` decides the arm: [`Inst::IntToString`] of the payload, which IS
/// .NET's rule for a non-`[Flags]` enum; or, where that would not render exactly, the receiver's type
/// name -- the same `LoadTypeDesc` + `TypeName` pair the synthesized `Object::ToString` uses, so the
/// unrenderable case keeps precisely the answer it has today instead of gaining a new wrong one.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn enum_to_string_body(
    members: &[(alloc::string::String, i64)],
    underlying: MirType,
    storage: Option<(u32, bool)>,
    numeric: bool,
) -> Function {
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let object = params[0];
    let hits: Vec<usize> = members.iter().map(|_| mb.block()).collect();
    let tests: Vec<usize> = members.iter().skip(1).map(|_| mb.block()).collect();
    let none = mb.block();

    mb.at(0);
    let value = boxed_enum_value(&mut mb, object, underlying, storage);
    for (index, (_, constant)) in members.iter().enumerate() {
        if index > 0 {
            mb.at(tests[index - 1]);
        }
        let expected = mb.emit(
            underlying,
            Inst::ConstInt {
                ty: underlying,
                value: narrow(*constant, underlying),
            },
        );
        let equal = mb.emit(
            MirType::I32,
            Inst::Compare {
                op: CmpOp::Eq,
                lhs: value,
                rhs: expected,
            },
        );
        let otherwise = tests.get(index).copied().unwrap_or(none);
        mb.branch(equal, hits[index], otherwise);
    }
    for (index, (name, _)) in members.iter().enumerate() {
        mb.at(hits[index]);
        let literal = mb.emit(objt, string_literal(name));
        mb.ret(literal);
    }

    mb.at(none);
    if numeric {
        let text = mb.emit(objt, Inst::IntToString { value });
        mb.ret(text);
    } else {
        let descriptor = mb.emit(MirType::I32, Inst::LoadTypeDesc { object });
        let text = mb.emit(objt, Inst::TypeName { descriptor });
        mb.ret(text);
    }
    mb.finish(Some(objt))
}

/// The MIR for a `[Flags]` enum's `ToString()`: .NET's `InternalFlagsFormat`, unrolled over the
/// members this build already knows.
///
/// The algorithm is theirs, walked step for step because the composite cases only agree if it is:
/// sort the members by value ASCENDING (stably, so equal values keep declaration order), walk from
/// the TOP down, and take a member whose bits are all still present -- subtracting them, so a
/// composite member (`ab = 3` beside `a = 1`, `b = 2`) consumes its parts and they do not appear
/// again. The smallest member is skipped when it is zero, which is .NET's `break` and the reason a
/// `None = 0` never joins a non-zero rendering. Names are PREPENDED, so walking down yields
/// ascending output: `A | C` is `"A, C"`.
///
/// Three exits, and each one is .NET's:
/// - bits left over that no member claims -> the number (or, where that cannot render, the type
///   name -- see [`append_enum_to_string`]);
/// - the value was zero -> the zero member's name if the enum declares one, else the literal `"0"`;
/// - otherwise the joined names.
///
/// The separator rides INSIDE each member's second literal (`"Name, "`), so a join is one
/// concatenation rather than two, and the `acc == null` test is what distinguishes the first name
/// taken from the rest.
///
/// I32 UNDERLYING ONLY; the caller keeps a 64-bit `[Flags]` enum on the plain exact-match chain. The
/// decomposition needs `And`/`Sub` on the payload, and this build has no proof those lower on both
/// backends at 64 bits -- an untested arm here would trade a wrong string for a refused BUILD.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn enum_flags_to_string_body(
    members: &[(alloc::string::String, i64)],
    storage: Option<(u32, bool)>,
    numeric: bool,
) -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let mut ordered: Vec<&(alloc::string::String, i64)> = members.iter().collect();
    ordered.sort_by_key(|(_, value)| *value as u64);
    let zero_name = ordered
        .first()
        .filter(|(_, value)| *value == 0)
        .map(|(name, _)| name.as_str());
    let walk: Vec<&(alloc::string::String, i64)> = ordered
        .iter()
        .skip(usize::from(zero_name.is_some()))
        .rev()
        .copied()
        .collect();

    let (mut mb, params) = MirBuilder::new(&[objt]);
    let object = params[0];
    let zero_case = mb.block();
    let start = mb.block();
    let steps: Vec<usize> = walk.iter().map(|_| mb.block()).collect();
    let takes: Vec<usize> = walk.iter().map(|_| mb.block()).collect();
    let firsts: Vec<usize> = walk.iter().map(|_| mb.block()).collect();
    let mores: Vec<usize> = walk.iter().map(|_| mb.block()).collect();
    let skips: Vec<usize> = walk.iter().map(|_| mb.block()).collect();
    let done = mb.block();
    let joined = mb.block();
    let leftover = mb.block();
    let first_step = steps.first().copied().unwrap_or(done);

    mb.at(0);
    let value = boxed_enum_value(&mut mb, object, i32t, storage);
    let zero = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 0 });
    let empty = mb.emit(
        objt,
        Inst::Convert {
            value: zero,
            kind: ConvKind::IntToRef,
        },
    );
    let is_zero = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: value,
            rhs: zero,
        },
    );
    mb.branch(is_zero, zero_case, start);

    mb.at(zero_case);
    let zero_text = mb.emit(objt, string_literal(zero_name.unwrap_or("0")));
    mb.ret(zero_text);

    mb.at(start);
    mb.jump(first_step, alloc::vec![value, empty]);

    for (index, (name, constant)) in walk.iter().enumerate() {
        let next = steps.get(index + 1).copied().unwrap_or(done);
        let state = mb.enter(steps[index], &[i32t, objt]);
        let (rest, text) = (state[0], state[1]);
        let bits = mb.emit(
            i32t,
            Inst::ConstInt {
                ty: i32t,
                value: narrow(*constant, i32t),
            },
        );
        let masked = mb.emit(
            i32t,
            Inst::Binary {
                op: BinOp::And,
                lhs: rest,
                rhs: bits,
            },
        );
        let present = mb.emit(
            i32t,
            Inst::Compare {
                op: CmpOp::Eq,
                lhs: masked,
                rhs: bits,
            },
        );
        mb.branch(present, takes[index], skips[index]);

        mb.at(takes[index]);
        let remaining = mb.emit(
            i32t,
            Inst::Binary {
                op: BinOp::Sub,
                lhs: rest,
                rhs: bits,
            },
        );
        let as_int = mb.emit(
            i32t,
            Inst::Convert {
                value: text,
                kind: ConvKind::RefToInt,
            },
        );
        let nothing_yet = mb.emit(
            i32t,
            Inst::Compare {
                op: CmpOp::Eq,
                lhs: as_int,
                rhs: zero,
            },
        );
        mb.branch(nothing_yet, firsts[index], mores[index]);

        mb.at(firsts[index]);
        let only = mb.emit(objt, string_literal(name));
        mb.jump(next, alloc::vec![remaining, only]);

        mb.at(mores[index]);
        let prefix = mb.emit(objt, string_literal(&alloc::format!("{name}, ")));
        let grown = mb.emit(
            objt,
            Inst::StringConcat {
                lhs: prefix,
                rhs: text,
            },
        );
        mb.jump(next, alloc::vec![remaining, grown]);

        mb.at(skips[index]);
        mb.jump(next, alloc::vec![rest, text]);
    }

    let state = mb.enter(done, &[i32t, objt]);
    let (rest, text) = (state[0], state[1]);
    let all_claimed = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: rest,
            rhs: zero,
        },
    );
    mb.branch(all_claimed, joined, leftover);

    mb.at(joined);
    mb.ret(text);

    mb.at(leftover);
    if numeric {
        let text = mb.emit(objt, Inst::IntToString { value });
        mb.ret(text);
    } else {
        let descriptor = mb.emit(i32t, Inst::LoadTypeDesc { object });
        let text = mb.emit(objt, Inst::TypeName { descriptor });
        mb.ret(text);
    }
    mb.finish(Some(objt))
}

/// A UTF-16 string literal instruction for `text`.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn string_literal(text: &str) -> Inst {
    Inst::StringLiteral {
        utf16: text.encode_utf16().collect::<Vec<u16>>().into_boxed_slice(),
    }
}

/// A member constant re-narrowed to the enum's underlying width, so the emitted `ConstInt` is the
/// bit pattern the boxed payload holds: a `byte` enum's 255 must compare equal to the 255 the box
/// stored, and a `short` enum's -1 to the sign-extended word.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn narrow(value: i64, underlying: MirType) -> i64 {
    if underlying == MirType::I64 {
        value
    } else {
        i64::from(value as i32)
    }
}

/// One assembly's [`crate::stackmaps::AssemblyStatics`]: its region-symbol identity (the
/// fnv1a32 of the CIL bytes -- the SAME hash that prefixes a library object's internal symbols, so
/// the two views of one assembly agree), its dense region size, and its GLOBAL-roots record rows
/// -- every ref-typed static field's dense slot (the resolver's [`static_field_slots`] layout; the
/// record and the `ldsfld`/`stsfld` lowering share that one source, or the collector would walk
/// the wrong words). Only the entry assembly owns the shared exception pair. Word zero
/// is a numeric tag. Word one can hold a heap reference or an address in the image, so
/// the collector treats it as a managed pointer while the tag is set.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn assembly_statics<'x>(
    cil: &[u8],
    assembly: &'x Assembly<'x>,
    include_eh_row: bool,
    plan: &crate::generics::MonoPlan,
    references: &[&'x Assembly<'x>],
) -> crate::stackmaps::AssemblyStatics {
    let slots = crate::resolver::static_field_slots(assembly, references);
    let mut roots = Vec::new();
    if include_eh_row {
        roots.push(1 | (crate::stackmaps::STACKMAP_KIND_MANAGED_PTR << 14));
    }
    let mut held: alloc::collections::BTreeMap<u32, Vec<u32>> = alloc::collections::BTreeMap::new();
    for type_def in assembly.type_defs() {
        for field in type_def.fields() {
            if field.is_static()
                && !field.is_literal()
                && let Some(sig) = field.signature()
                && let Some((_, words)) = crate::resolver::static_storage(&sig, assembly, None, references)
            {
                held.insert(field.token().row(), words);
            }
        }
    }
    let mut unrecorded: Option<u32> = None;
    let mut root = |word: u32| match u16::try_from(word) {
        Ok(word) if word < 0x4000 => roots.push(word | (crate::stackmaps::STACKMAP_KIND_OBJECT_REF << 14)),
        _ => unrecorded = Some(unrecorded.map_or(word, |first| first.min(word))),
    };
    for (row, slot, _) in &slots {
        for word in held.get(row).into_iter().flatten() {
            root(slot + word);
        }
    }
    let constructed = constructed_regions(cil, assembly, plan, references, &mut unrecorded);
    crate::stackmaps::AssemblyStatics {
        suffix: alloc::format!("{:08x}", lamella_metadata::fnv1a32(0x811c_9dc5, cil)),
        region_bytes: crate::resolver::non_generic_region_words(assembly, references).saturating_mul(4),
        unrecorded: unrecorded.map(|word| word.saturating_mul(4)),
        roots,
        constructed,
    }
}

/// The region of each constructed type that `plan` has, in the order in which the code names them
/// ([`crate::resolver::constructed_statics`]). A block's roots are the words of its fields that hold a
/// reference. A reference that no root can name is the first one of `unrecorded`, by its word, when it stands before
/// the one that is there.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn constructed_regions<'x>(
    cil: &[u8],
    assembly: &'x Assembly<'x>,
    plan: &crate::generics::MonoPlan,
    references: &[&'x Assembly<'x>],
    unrecorded: &mut Option<u32>,
) -> Vec<crate::stackmaps::ConstructedRegion> {
    let blocks = crate::resolver::constructed_statics(assembly, plan, references);
    if blocks.is_empty() {
        return Vec::new();
    }
    let content = |bytes: &[u8]| lamella_metadata::fnv1a32(0x811c_9dc5, bytes);
    let own = content(cil);
    let referenced: Vec<u32> =
        references.iter().map(|reference| reference.file().map_or(0, content)).collect();
    blocks
        .into_iter()
        .map(|block| {
            let mut declared_in: Vec<u8> = Vec::new();
            block.each_declaring_assembly(assembly, references, &mut |ordinal| {
                let hash = ordinal.map_or(own, |ordinal| referenced[ordinal]);
                declared_in.extend_from_slice(&hash.to_le_bytes());
            });
            let mut roots = Vec::new();
            for &word in block.fields.iter().flat_map(|field| &field.references) {
                match u16::try_from(word) {
                    Ok(word) if word < 0x4000 => {
                        roots.push(word | (crate::stackmaps::STACKMAP_KIND_OBJECT_REF << 14));
                    }
                    _ => *unrecorded = Some(unrecorded.map_or(word, |first| first.min(word))),
                }
            }
            crate::stackmaps::ConstructedRegion {
                declared_in: content(&declared_in),
                name: block.name,
                region_bytes: block.words.saturating_mul(4),
                roots,
            }
        })
        .collect()
}

/// Refuses a static region with a reference that its record cannot name ([`AssemblyStatics::unrecorded`]),
/// before the object that would carry the two is made.
///
/// [`AssemblyStatics::unrecorded`]: crate::stackmaps::AssemblyStatics::unrecorded
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn refuse_unrecorded_statics(statics: &crate::stackmaps::AssemblyStatics) -> Result<(), BuildError> {
    statics.unrecorded.map_or(Ok(()), |at| Err(BuildError::StaticReferenceUnrecorded { at }))
}

/// Compiles a self-contained CIL assembly to ONE RV32IM relocatable ELF object through the RELOCATING
/// path ([`riscv32::lower_object`]): every reachable method becomes an `f<rid>` `STT_FUNC` symbol
/// (`f0` is the entry trampoline -> `Main`), and each cross-method call becomes an `R_RISCV_CALL_PLT`
/// relocation `lamella_linker` resolves. This is the RISC-V twin of the ARM [`build_object`] -- it proves the
/// object path handles real compiler output, and it is the substrate the linked-path bricks (native
/// calls, cross-assembly calls, the descriptor object lane) build on.
///
/// It is REACHABILITY-LIMITED: only methods reachable from `Main` (direct `Call` edges, the `.cctor`s
/// the startup chains, an initialization thunk's trigger sites, and every this-assembly vtable/itable
/// dispatch target) are lowered; every other rid -- notably the implicit `.ctor`, which calls
/// `object::.ctor()` in corlib -- stays a stub. That
/// lets a SELF-CONTAINED program (no `/reference`) build with no external call to resolve, exactly as
/// the flat `lower_module_gc` driver does. Once the cross-assembly `Call` + gc-sections path lands this
/// converges to the lower-all shape of [`build_object`] (the implicit `.ctor` becomes an extern the
/// linker drops when unreached). A reachable method that fails to lower is reported, never silently
/// stubbed. Emitting the object stays linker-free (the driver/examples own the link + boot).
///
/// The object is a Release build's ([`BuildKind`]): the optimized code, and an unread
/// `Main(string[] args)` is given null.
#[cfg(feature = "riscv32")]
pub fn build_object_riscv(cil: &[u8]) -> Result<Vec<u8>, BuildError> {
    build_object_riscv_inner(cil, &[], riscv32::RiscvProfile::Rv32im, 0)
}

/// As [`build_object_riscv`], but for a chosen RISC-V [`RiscvProfile`](riscv32::RiscvProfile). `Rv32ec`
/// restricts the object to the CH32V003's x0-x15 (all-spilled path, `s1` scratch, a0-a5 arguments) and
/// lowers a scalar i32 mul/div/rem to a soft-routine call (`__mulsi3`/`__divsi3`/...), so a purely-i32
/// object carries no M-extension opcodes. int64 mul/div/rem and the array-address multiplies keep the
/// hardware M path, so an object using those runs on an M-capable core (QEMU `virt`).
#[cfg(feature = "riscv32")]
pub fn build_object_riscv_profile(
    cil: &[u8],
    profile: riscv32::RiscvProfile,
) -> Result<Vec<u8>, BuildError> {
    build_object_riscv_inner(cil, &[], profile, 0)
}

/// As [`build_object_riscv`], but with a REFERENCED assembly (a corlib or helper library) attached, so
/// the CIL lowering resolves a cross-assembly `new`/call: the resolver reads the referenced type's field
/// layout (an `Alloc`'s payload size) and numbers cross-assembly vtable slots, and a call to a referenced
/// method becomes an extern the linker binds against [`build_library_object_riscv`]'s export. The RISC-V
/// twin of [`build_object_with_corlib`].
#[cfg(feature = "riscv32")]
pub fn build_object_riscv_with_reference(
    cil: &[u8],
    reference: &[u8],
) -> Result<Vec<u8>, BuildError> {
    build_object_riscv_inner(cil, &[reference], riscv32::RiscvProfile::Rv32im, 0)
}

/// As [`build_object_riscv_with_reference`], but against an ORDERED reference list (the
/// multi-assembly deploy shape: corlib + a library + ...). A `ldsfld` into a reference's static
/// resolves to `StaticOwner::Reference(ordinal)` -- that owner's dense slot in that owner's
/// `__lamella_statics_<ownerhash>` region -- so the ordinals here must match the list the
/// program was COMPILED against. The RISC-V twin of [`build_object_with_libraries`].
#[cfg(feature = "riscv32")]
pub fn build_object_riscv_with_references(
    cil: &[u8],
    references: &[&[u8]],
) -> Result<Vec<u8>, BuildError> {
    build_object_riscv_inner(cil, references, riscv32::RiscvProfile::Rv32im, 0)
}

/// Builds the RV32 program object and the companion object containing its host arguments.
#[cfg(feature = "riscv32")]
pub fn build_object_riscv_with_entry_arguments(
    cil: &[u8],
    references: &[&[u8]],
    arguments: &[Vec<u16>],
) -> Result<(Vec<u8>, Option<Vec<u8>>), BuildError> {
    let (count, data) = entry_arguments::object(arguments, entry_arguments::riscv_header)?;
    let program = build_object_riscv_inner(cil, references, riscv32::RiscvProfile::Rv32im, count)?;
    Ok((program, data))
}

#[cfg(feature = "riscv32")]
fn build_object_riscv_inner(
    cil: &[u8],
    reference_cils: &[&[u8]],
    profile: riscv32::RiscvProfile,
    argument_count: u32,
) -> Result<Vec<u8>, BuildError> {
    build_program_object_riscv(cil, reference_cils, profile, argument_count, false)
        .map(|(bytes, _)| bytes)
}

#[cfg(feature = "riscv32")]
fn build_program_object_riscv(
    cil: &[u8],
    reference_cils: &[&[u8]],
    profile: riscv32::RiscvProfile,
    argument_count: u32,
    defer: bool,
) -> Result<(Vec<u8>, Vec<DeferredBody>), BuildError> {
    let assembly = read_assembly(cil)?;
    let reference_assemblies: Vec<Assembly> = reference_cils
        .iter()
        .map(|bytes| read_library(bytes))
        .collect::<Result<_, _>>()?;
    let names = TypeNames::for_program(&assembly, None, &reference_assemblies);
    let (assembly, reference_assemblies) = names.apply(assembly, &reference_assemblies);
    let references: Vec<&Assembly> = reference_assemblies.iter().collect();
    names.check_tables(&assembly, &references)?;
    let known_names = rows_of_known_names(&assembly, &references);
    let assembly = assembly.telling_apart(ToldApart::Rows(&known_names));
    let entry = find_main(&assembly).ok_or(BuildError::NoEntryPoint)?;
    let resolver = MetadataResolver::new(&assembly).with_references(&references);
    let mut reference_cctors: Vec<alloc::string::String> = Vec::new();
    for (bytes, reference) in reference_cils.iter().zip(&reference_assemblies) {
        let prefix = library_prefix(bytes);
        reference_cctors.extend(
            reference_startup_cctors(reference)
                .into_iter()
                .map(|rid| alloc::format!("{prefix}f{rid}")),
        );
    }
    let mut failures = Vec::new();
    let policy = if defer {
        MonomorphizedFailure::Defer(&mut failures)
    } else {
        MonomorphizedFailure::Refuse
    };
    let (mut funcs, plan, mut readers) = lower_reachable(
        &assembly, entry, &references, &reference_cctors, BuildKind::Release, argument_count, policy,
    )?;
    let resolver = resolver.with_monomorphized(plan);
    let mut descriptors = resolver.image_descriptors();
    let mut names: Vec<alloc::string::String> =
        (0..funcs.len() - readers.names.len()).map(|i| alloc::format!("f{i}")).collect();
    names.append(&mut readers.names);
    names.extend(append_enum_to_string(
        &assembly,
        &resolver,
        &mut funcs,
        &mut descriptors,
        "",
    ));
    names.extend(value_equals::append(&resolver, &mut funcs, &mut descriptors, ""));
    names.extend(append_catch_matchers(&resolver, &mut funcs));
    let mut statics = assembly_statics(cil, &assembly, true, resolver.monomorphized(), resolver.references());
    caught_exception::append(&resolver, &mut statics, &mut funcs, &mut names)?;
    readers.reserve_statics(&mut statics)?;
    replace_exception_message(&assembly, &mut funcs);
    entry_arguments::share_empty_literal(&assembly, &references, &mut funcs, &mut names);
    readers.descriptors(&resolver, &mut descriptors)?;
    append_reference_descriptors(&funcs, &resolver, &mut descriptors)?;
    point_referenced_enums_at_their_owner(&resolver, reference_cils, &mut descriptors);
    value_equals::point_references(&resolver, reference_cils, &mut descriptors);
    let name_refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    let display_names = method_display_names(&assembly, funcs.len());
    let imported_edges = imported_silent_seam_edges(&funcs, &references, &display_names);
    refuse_silent_seam_edges(&imported_edges)?;
    refuse_unrecorded_statics(&statics)?;
    let reference_regions: Vec<alloc::string::String> = reference_cils
        .iter()
        .zip(&reference_assemblies)
        .map(|(bytes, reference)| {
            assembly_statics(bytes, reference, false, &crate::generics::MonoPlan::default(), &[])
                .region_symbol()
        })
        .collect();
    let reference_region_refs: Vec<&str> = reference_regions.iter().map(|s| s.as_str()).collect();
    let qualifiers = crate::resolver::DescQualifiers {
        string: resolver.string_type_meta().map(|m| m.handle.0),
        type_object_class: resolver.type_object_class_meta().map(|m| m.handle.0),
        own: None,
        references: reference_cils
            .iter()
            .map(|bytes| alloc::format!("{:08x}", lamella_metadata::fnv1a32(0x811c_9dc5, bytes)))
            .collect(),
    };
    let deferred = deferred_bodies(&LibraryBuildReport::default(), failures, &names, &[])?;
    riscv32::lower_object_with_records(
        &funcs,
        &name_refs,
        &[],
        &descriptors,
        Some(&statics),
        &reference_region_refs,
        &qualifiers,
        profile,
        false,
        None,
        &readers.records,
        Some(&resolver),
    )
    .map(|(bytes, ..)| (bytes, deferred))
    .map_err(BuildError::LowerRiscv)
}

/// Lowers ONE monomorphized body: the generic definition's own CIL, lowered under the type
/// arguments of the instantiation the plan assigned it.
///
/// **THE DEFINITION'S CIL IS THE SAME BYTES FOR EVERY INSTANTIATION, AND THE CONTEXT IS THE ONLY
/// THING THAT DIFFERS.** Inside `` Box`1 ``'s own body a field access names its field by a plain
/// `Field` token whose signature is `!0` -- there is no `TypeSpec` anywhere to decode, because the
/// definition is talking about itself. So the instantiation is supplied as
/// [`with_type_arguments`](MetadataResolver::with_type_arguments) context rather than read out of
/// the token, and the SAME token answers `I32` under `[I4]` and `ObjectRef` under `[String]`.
///
/// **Every slot type is substituted BEFORE it is typed** -- see [`substituted_mir_type`] for why
/// that is a refusal rather than a fallback.
pub fn lower_monomorphized_body<'a>(
    assembly: &'a Assembly<'a>,
    resolver: &MetadataResolver<'a>,
    body: &crate::generics::MonoBody,
) -> Result<Function, BuildError> {
    let gap = |reason: MonoGap| BuildError::MonomorphizedBody {
        index: body.index,
        instantiation: alloc::string::String::from(&*body.instantiation),
        method: alloc::string::String::from(&*body.name),
        reason,
    };
    let spelled = || {
        let declaring = crate::generics::csharp_spelling(&body.instantiation);
        alloc::format!("{declaring}.{}", body.name)
    };
    refuse_endless_call(resolver, body.index, spelled).map_err(gap)?;
    let (definitions, rebased) = match body.owner {
        crate::generics::BodyOwner::Own => (resolver.clone(), None),
        crate::generics::BodyOwner::Reference(ordinal) => {
            let owner = *resolver
                .references()
                .get(usize::from(ordinal))
                .ok_or_else(|| gap(MonoGap::CrossAssemblyOwner))?;
            let symbols = library_function_symbols(owner, &resolver.references()[..usize::from(ordinal)])
                .ok_or_else(|| gap(MonoGap::CrossAssemblyOwner))?;
            let rebased = resolver
                .rebased_on_reference(ordinal, symbols)
                .ok_or_else(|| gap(MonoGap::CrossAssemblyOwner))?;
            (rebased, Some(ordinal))
        }
    };
    let owner_assembly = definitions.assembly();
    let method = owner_assembly
        .method(body.rid)
        .ok_or_else(|| gap(MonoGap::NoDefinitionBody))?;
    let arguments = match &body.arguments {
        Some(carried) => carried.clone(),
        None => {
            crate::generics::instantiation_of(assembly, body.spec)
                .ok_or_else(|| gap(MonoGap::NoArguments))?
                .1
        }
    };
    let layout_arguments = rebased
        .is_some()
        .then(|| crate::resolver::caller_resolved_arguments(&arguments, assembly, resolver.references()))
        .unwrap_or_else(|| Some(arguments.clone()));
    let argument_world = rebased.is_some().then_some(assembly);
    let Some(layout_arguments) = layout_arguments else {
        let argument = arguments
            .iter()
            .find(|argument| {
                names_a_value_type(argument)
                    && crate::resolver::caller_resolved_argument(
                        argument,
                        assembly,
                        resolver.references(),
                    )
                    .is_none()
            })
            .or_else(|| arguments.first());
        return Err(gap(MonoGap::CrossAssemblyValueTypeArgument {
            argument: argument
                .and_then(|argument| crate::generics::spell_sig(assembly, argument))
                .unwrap_or_else(|| alloc::string::String::from("an unnameable type argument")),
        }));
    };
    let named_argument = rebased
        .is_some()
        .then(|| arguments.iter().find(|argument| crate::generics::names_a_type(argument)))
        .flatten()
        .map(|argument| {
            crate::generics::spell_sig(assembly, argument)
                .unwrap_or_else(|| alloc::format!("{argument:?}"))
        });
    let mut arg_types = Vec::new();
    let mut pointees = Vec::new();
    let substituted = |sig: &SigType| {
        substituted_mir_type(
            sig,
            (&layout_arguments, &[]),
            owner_assembly,
            argument_world,
            definitions.argument_world_references(),
        )
    };
    let signature = method.signature();
    if let Some(signature) = &signature {
        if signature.has_this {
            arg_types.push(receiver_type(declared_by_value_type(owner_assembly, body.rid)));
            pointees.push(None);
        }
        for parameter in &signature.parameters {
            arg_types.push(substituted(parameter).ok_or_else(|| gap(MonoGap::UnsubstitutedSlot))?);
            pointees.push(match parameter {
                SigType::ByRef(inner) => substituted(inner),
                _ => None,
            });
        }
    }
    let returns = cil::Returns::declared_in(signature.as_ref(), &layout_arguments, &[], |sig| {
        substituted(sig).ok_or_else(|| gap(MonoGap::UnsubstitutedSlot))
    })?;
    let Some(mut cil_body) = method.body() else {
        if method.is_runtime_impl()
            && method.name() == Some("Invoke")
            && owner_assembly.method_def_owner(method.token()).is_some_and(|ty| ty.is_delegate())
        {
            let ret = match returns {
                cil::Returns::Void => None,
                cil::Returns::Value(ty) => Some(ty),
                cil::Returns::Pointer => Some(MirType::NativeInt),
                cil::Returns::FromBody => return Err(gap(MonoGap::UnsubstitutedSlot)),
            };
            return Ok(delegate_invoke_body(&arg_types, ret));
        }
        return Err(gap(MonoGap::NoDefinitionBody));
    };
    definitions.mark_calls_as_stored(&method, &mut cil_body);
    let mut local_types = Vec::new();
    for local in &method.local_variables() {
        local_types.push(
            substituted_mir_type(
                local,
                (&layout_arguments, &[]),
                owner_assembly,
                argument_world,
                definitions.argument_world_references(),
            )
            .ok_or_else(|| gap(MonoGap::UnsubstitutedSlot))?,
        );
    }
    let instantiated = definitions
        .with_type_arguments(arguments)
        .with_layout_arguments(layout_arguments)
        .with_planned_body(body.index);
    let mut func = cil::lower_method_typed(
        &cil_body,
        &instantiated,
        &arg_types,
        &local_types,
        returns,
        cil::Narrowing {
            pointees: &pointees,
            ..cil::Narrowing::default()
        },
    )
    .map(|body_ir| {
        let init = instantiated.instance_method_init(&method, Some(&body.instantiation));
        with_entry_initializer(body_ir, init).0
    })
    .map_err(|error| gap(endless_type_or(&instantiated, &cil_body, spelled, error)))?;
    if let Some(ordinal) = rebased {
        let mints_an_identity = rebase_identities(&mut func, ordinal).map_err(gap)?;
        if let Some(argument) = named_argument {
            if mints_an_identity {
                return Err(gap(MonoGap::CrossAssemblyNamedArgument { argument }));
            }
        }
    }
    Ok(func)
}

/// Refuses the planned body at `index` when it calls a generic method that instantiates itself without
/// end and the plan stopped before the one that this call names
/// ([`MonoPlan::endless_call`](crate::generics::MonoPlan::endless_call)). `caller` spells the body as C#
/// writes it.
///
/// The call would refuse in the lowering too, as one that resolves to no body. Asked here, the refusal
/// says what is wrong with the program.
fn refuse_endless_call(
    resolver: &MetadataResolver<'_>,
    index: u32,
    caller: impl FnOnce() -> alloc::string::String,
) -> Result<(), MonoGap> {
    match resolver.monomorphized().endless_call(index) {
        Some(callee) => Err(MonoGap::EndlessCall {
            caller: caller(),
            callee: crate::generics::csharp_spelling(callee),
        }),
        None => Ok(()),
    }
}

/// Why `body` did not lower: `error`, or the type without an end that it needs and that the plan stopped before
/// ([`MetadataResolver::endless_type_in`]). `user` spells the method as C# writes it.
fn endless_type_or(
    instantiated: &MetadataResolver<'_>,
    body: &lamella_cil::MethodBodyImage,
    user: impl FnOnce() -> alloc::string::String,
    error: cil::CilError,
) -> MonoGap {
    match instantiated.endless_type_in(body) {
        Some(ty) => MonoGap::EndlessType {
            user: user(),
            ty: crate::generics::csharp_spelling(&ty),
        },
        None => MonoGap::LowerCil(error),
    }
}

/// Respells every TYPE IDENTITY a cross-assembly body minted while reading its OWNER's metadata as
/// the CALLER spells it, and REFUSES the body if any one of them has no such spelling.
///
/// # Why this is a pass over the MIR and not a rule at each mint site
///
/// A handle is minted at a dozen places in the resolver -- an `Alloc`, a cast target, an array's
/// element, a delegate's layout, a boxed value's slot type -- and a flag threaded through all of
/// them is a recurring bug class here: the thirteenth site gains no case, keeps the own-assembly
/// answer, and the result is a descriptor named for whichever of the CALLER's types shares that row.
/// Here the correction is applied once, to the finished body, by a rule that is TOTAL over the handle
/// encoding -- so a shape with no arm REFUSES rather than passing through. The three corrections
/// that CANNOT be made this way (a call out, a static, an initialization thunk) are made in the
/// resolver instead, because each needs to know what the token meant, which the MIR no longer says.
///
/// **A STATIC IS CHECKED HERE AND REBASED IN THE RESOLVER, WHICH IS NOT A DUPLICATE RULE.** The
/// resolver knows which region a field belongs to; this only knows that an own-region access should
/// no longer exist. Word 0 is the reserved EH-tag marker -- one global symbol per image, not a
/// field, and matched by exact equality at emission -- so it stays `Own` and is the single case
/// this admits.
/// Returns whether the body minted ANY type identity, which is what the named-argument backstop
/// keys on -- a body that mints none cannot mint a wrong one.
fn rebase_identities(func: &mut Function, ordinal: u8) -> Result<bool, MonoGap> {
    let mut minted = false;
    let rebase = |handle: lamella_ir::TypeHandle| {
        crate::resolver::rebased_handle(handle, ordinal)
            .ok_or(MonoGap::CrossAssemblyIdentity { handle: handle.0 })
    };
    for slot in func
        .params
        .iter_mut()
        .chain(func.ret.iter_mut())
        .chain(func.value_types.iter_mut())
    {
        if let MirType::ValueType { handle, .. } = slot {
            if crate::stackmaps::is_frame_cell_handle(*handle) {
                continue;
            }
            match crate::resolver::argument_world_handle(*handle) {
                Some(caller) => *handle = caller,
                None => {
                    *handle = rebase(*handle)?;
                    minted = true;
                }
            }
        }
    }
    for block in &mut func.blocks {
        for (_, inst) in &mut block.insts {
            match inst {
                Inst::Alloc { handle, .. } | Inst::TypeDescAddr { handle } => {
                    if let Some(caller) = crate::resolver::argument_world_handle(*handle) {
                        *handle = caller;
                        continue;
                    }
                    let assembly_independent = crate::resolver::assembly_independent_handle(*handle);
                    *handle = rebase(*handle)?;
                    if !assembly_independent {
                        minted = true;
                    }
                }
                Inst::AllocArray {
                    handle, element, ..
                } | Inst::AllocArray2D { handle, element, .. }
                  | Inst::AllocArrayMD { handle, element, .. } => {
                    match crate::resolver::argument_world_handle(*handle) {
                        Some(caller) => *handle = caller,
                        None => {
                            minted |= !crate::resolver::assembly_independent_handle(*handle);
                            *handle = rebase(*handle)?;
                        }
                    }
                    if let Some(element) = element {
                        match crate::resolver::argument_world_handle(*element) {
                            Some(caller) => *element = caller,
                            None => {
                                minted |= !crate::resolver::assembly_independent_handle(*element);
                                *element = rebase(*element)?;
                            }
                        }
                    }
                }
                Inst::TypeDescLiteral { handle, element, words, vtable }
                    if vtable.is_empty() && crate::resolver::array_header(words).is_some() => {
                    for raw in core::iter::once(handle).chain(element.iter_mut()) {
                        let h = TypeHandle(*raw);
                        if let Some(caller) = crate::resolver::argument_world_handle(h) {
                            *raw = caller.0;
                        } else {
                            *raw = rebase(h)?.0;
                            minted |= !crate::resolver::assembly_independent_handle(h);
                        }
                    }
                }
                Inst::TypeDescLiteral { handle, .. } => {
                    return Err(MonoGap::CrossAssemblyIdentity { handle: *handle });
                }
                Inst::StaticLoad { owner, offset, .. } | Inst::StaticStore { owner, offset, .. } => {
                    if matches!(owner, StaticOwner::Own)
                        && *offset != cil::G_EXCEPTION_TAG_OFFSET
                        && *offset != cil::G_EXCEPTION_MESSAGE_OFFSET
                    {
                        return Err(MonoGap::CrossAssemblyStatic { offset: *offset });
                    }
                }
                Inst::CallVirtual { declaring_type, .. }
                | Inst::VirtualFuncAddr { declaring_type, .. } => {
                    *declaring_type = declaring_type.and_then(|handle| {
                        crate::resolver::argument_world_handle(handle)
                            .or_else(|| crate::resolver::rebased_handle(handle, ordinal))
                    });
                }
                _ => {}
            }
        }
    }
    Ok(minted)
}

/// Refuses the build if any instantiation the plan carries got no descriptor, naming it.
///
/// **A FILTER IS NOT A GATE, AND THIS IS THE GATE.** The descriptor path declines an instantiation
/// it cannot describe exactly, and then simply leaves it out -- which keeps a WRONG descriptor from
/// being emitted and does nothing whatever about the image. The bodies still lower, the allocation
/// still proceeds, and the dispatch goes through a descriptor that is not there. MEASURED, one
/// variable changed, without this gate: a program whose generic definition gains one `virtual`
/// BUILDS CLEANLY and then HARD FAULTS on an emulated Cortex-M0, where the same program without it
/// answers 42, and nothing reports anything.
///
/// **IT ASKS THE EMITTER'S OWN QUESTION RATHER THAN A SECOND PREDICATE, AND THAT IS WHY IT
/// NARROWS BY ITSELF.** A gate that re-derived "does the definition declare a virtual or
/// implement an interface" -- the layout path's rule, copied -- would go on refusing exactly what
/// the emitter can describe the moment the descriptor path learns to BUILD those tables, and the
/// two would have to be kept in step by hand. Comparing the descriptors PRODUCED against the
/// instantiations PLANNED cannot drift from the emission, because it is the emission: whatever the
/// descriptor path declines tomorrow is refused here tomorrow, with no edit.
/// [`MetadataResolver::undescribed_instantiations`] is that diff, and it carries the one
/// applicability rule -- a VALUE-type instantiation has no descriptor to be missing.
///
/// **ONE SECOND PREDICATE IS KEPT HERE ON PURPOSE, UNTIL THE EMITTER CAN ANSWER IT.** An instantiation
/// whose interface entries cannot be keyed HAS a descriptor -- its entries are produced, under keys
/// no call site spells -- so the diff above cannot see it, and an image built with it faults at the
/// first call through the interface. [`MetadataResolver::unkeyable_interface_instantiation`] refuses
/// it by rule instead. It is to be deleted, not kept in step, when interface keys are spelled across
/// assemblies.
fn refuse_undispatchable_instantiations(resolver: &MetadataResolver<'_>) -> Result<(), BuildError> {
    let Some(name) = resolver.undescribed_instantiations().into_iter().next() else {
        return match resolver.unkeyable_interface_instantiation() {
            Some((instantiation, interface, argument)) => {
                Err(BuildError::UnkeyableInterfaceInstantiation {
                    instantiation,
                    interface,
                    argument,
                })
            }
            None => Ok(()),
        };
    };
    let instantiation = alloc::string::String::from(&*name);
    Err(match resolver.undescribed_instantiation_field(&name) {
        Some((field, field_type)) => BuildError::UnlaidInstantiationField {
            instantiation,
            field,
            field_type,
        },
        None => BuildError::UndispatchableInstantiation { instantiation },
    })
}

/// Whether a closed type argument is LAID OUT rather than merely referenced -- the criterion for
/// [`MonoGap::CrossAssemblyValueTypeArgument`], and the reason it is a narrower question than
/// [`crate::generics::names_a_type`], which separates the cross-assembly slice this tier lowers from
/// the one it refuses (see [`MonoGap::CrossAssemblyNamedArgument`]).
///
/// **A REFERENCE NEEDS NO ASSEMBLY TO INTERPRET AND A VALUE TYPE DOES.** `Box<MyProgramClass>` is
/// lowered here because every reference is four bytes and one traced word, whatever it names -- the
/// token is carried, never read. `Box<MyProgramEnum>` reads a `TypeDef` row for the underlying
/// width, and `Box<MyProgramStruct>` reads one for a size, field offsets and a reference map. The
/// row number belongs to the caller and the tables belong to the owner, so the answer describes an
/// unrelated type that happens to sit at that row.
///
/// **AN ADDRESS IS NOT A LAYOUT, WHICH IS WHY `SzArray`/`ByRef`/`Pointer` DO NOT RECURSE HERE.** An
/// array of a caller's struct is still an `ObjectRef` in the slot, and the element layout is the
/// array descriptor's question rather than this slot's. `names_a_type` recurses through them
/// because it asks whether a token is PRESENT; this asks whether one is READ.
///
/// **A VALUE-TYPE INSTANTIATION RECURSES INTO ITS ARGUMENTS AND A CLASS ONE DOES NOT**, which is
/// the same line [`mir_type`] draws: a `GenericInst` over a class is a reference whatever its
/// arguments are, and one over a value type is laid inline, so every token inside it is read.
fn names_a_value_type(sig: &SigType) -> bool {
    match sig {
        SigType::ValueType(_) => true,
        SigType::GenericInst {
            definition,
            arguments,
        } => {
            names_a_value_type(definition)
                || (matches!(**definition, SigType::ValueType(_))
                    && arguments.iter().any(names_a_value_type))
        }
        _ => false,
    }
}

/// The per-function symbol names the assembly at `owner` actually DEFINES in its own library
/// object, `MethodDef`-rid indexed -- the names a rebased body's calls out have to use, and `None`
/// at every rid whose body that object does not carry.
///
/// The names are [`library_symbol_names`]' own output, asked with the same inputs the owner's own
/// build asks with: its own reference prefix, and a table sized past its last `MethodDef` row. That
/// sizing is why the count is derived here rather than passed in -- the tail entries are the unique
/// `L<hash>.f<i>` strings the duplicate-name demotion cannot collide with, so a table sized to the
/// rows alone names every row exactly as the owner's own, longer table does.
///
/// **AN OPEN GENERIC DEFINITION'S METHODS ARE WITHHELD, AND THAT IS A REFUSAL THIS TIER NEEDS
/// RATHER THAN A CONSERVATISM.** [`lower_assembly_seams`] skips every method of an open generic type
/// and every generic method, so the owner's object has a `stub()` at those rids -- a symbol that is
/// DEFINED and RETURNS. A rebased body calling its own definition's sibling would therefore link,
/// boot and answer zero, which is the exact silent shape the whole cross-assembly landing is
/// arranged to avoid. Withheld here, the call site finds no target and fails LOUD instead.
///
/// `None` (the whole list) for an owner with no file bytes (an [`Assembly::from_image`] parse):
/// there is no content hash, so there is no `L<hash>.` family to call into and nothing to name.
pub(crate) fn library_function_symbols<'a>(
    owner: &'a Assembly<'a>,
    owner_references: &[&'a Assembly<'a>],
) -> Option<Vec<Option<alloc::string::String>>> {
    let bytes = owner.file()?;
    let prefix = library_prefix(bytes);
    let count = owner
        .tables()
        .row_count(lamella_metadata::tables::table::METHOD_DEF) as usize
        + 1;
    let named = library_symbol_names(owner, owner_references, count, &prefix);
    let generic_types = owner.type_parameter_names();
    let generic_methods = owner.method_type_parameter_names();
    let mut lowered = alloc::vec![true; named.len()];
    for type_def in owner.type_defs() {
        let open = generic_types.contains_key(&type_def.token().row());
        for method in type_def.methods() {
            let rid = method.rid() as usize;
            if let Some(slot) = lowered.get_mut(rid) {
                *slot = !(open || generic_methods.contains_key(&method.rid()));
            }
        }
    }
    Some(
        named
            .into_iter()
            .zip(lowered)
            .map(|(name, lowered)| lowered.then_some(name))
            .collect(),
    )
}

/// In a method from a library, ldtoken can resolve a caller's parameter
/// directly. Other uses of the parameter need their own ownership checks.
/// In particular, unbox.any on a caller's class must not become a no-op.
fn parameter_literals_only(owner: &Assembly<'_>, body: &lamella_cil::MethodBodyImage) -> bool {
    use lamella_cil::{EhKind, Opcode, Operand};

    let mut found = false;
    for inst in &body.code {
        let Operand::Token(token) = inst.operand else { continue };
        match token.table() {
            table::TYPE_SPEC => {
                if inst.opcode != Opcode::Ldtoken
                    || !matches!(owner.type_spec_signature(token), Some(SigType::Var(_) | SigType::MVar(_)))
                {
                    return false;
                }
                found = true;
            }
            table::METHOD_SPEC => return false,
            table::MEMBER_REF => {
                let Some(member) = owner.member_ref(token.row()) else { return false };
                if member.parent().table() == table::TYPE_SPEC {
                    return false;
                }
            }
            _ => {}
        }
    }
    found && !body.handlers.iter().any(|clause| {
        matches!(clause.kind, EhKind::Catch(token) if token.table() == table::TYPE_SPEC)
    })
}

/// Lowers one generic METHOD's body under the type arguments a call site supplied -- the method-axis
/// twin of [`lower_monomorphized_body`].
///
/// The two differ only in which of the two argument lists is filled: a method of a constructed type,
/// `Box<int>.With<string>`, has both, and any other has its own alone.
///
/// **Every slot is substituted before it is typed, and an unsubstituted one REFUSES** -- the reason
/// is [`substituted_mir_type`]'s: `!!0` falling back to `int32` types `Pick<string>`'s parameter as
/// an integer, which is a wrong GC trace map rather than a wrong size, and no test that only checks
/// `Pick<int>` can see it.
///
/// **UNGATED, LIKE ITS TWIN, AND DELIBERATELY SO.** Its ONLY caller (`lower_assembly_seams`) is
/// ungated, so a `#[cfg(any(feature = "arm32", feature = "riscv32"))]` here stops
/// `--no-default-features --features wasm` compiling the crate at all -- not a missing feature, a
/// missing FUNCTION. `default = ["arm32"]` and `cargo test --workspace` never build that
/// configuration, so the only thing that holds it is a build of each code model IN ISOLATION. A
/// `#[cfg]` on a function reached from ungated code is not a smaller build, it is a build that does
/// not exist.
pub fn lower_monomorphized_method_body<'a>(
    assembly: &'a Assembly<'a>,
    resolver: &MetadataResolver<'a>,
    body: &crate::generics::MonoMethodBody,
) -> Result<Function, BuildError> {
    let gap = |reason: MonoGap| BuildError::MonomorphizedBody {
        index: body.index,
        instantiation: alloc::string::String::from(&*body.instantiation),
        method: alloc::string::String::from(&*body.name),
        reason,
    };
    let spelled = || crate::generics::csharp_spelling(&body.spelling);
    refuse_endless_call(resolver, body.index, spelled).map_err(gap)?;
    let (definitions, rebased) = match body.owner {
        crate::generics::BodyOwner::Own => (resolver.clone(), None),
        crate::generics::BodyOwner::Reference(ordinal) => {
            let owner = *resolver
                .references()
                .get(usize::from(ordinal))
                .ok_or_else(|| gap(MonoGap::CrossAssemblyOwner))?;
            let symbols =
                library_function_symbols(owner, &resolver.references()[..usize::from(ordinal)])
                    .ok_or_else(|| gap(MonoGap::CrossAssemblyOwner))?;
            let rebased = resolver
                .rebased_on_reference(ordinal, symbols)
                .ok_or_else(|| gap(MonoGap::CrossAssemblyOwner))?;
            (rebased, Some(ordinal))
        }
    };
    let owner_assembly = definitions.assembly();
    let method = owner_assembly
        .method(body.rid)
        .ok_or_else(|| gap(MonoGap::NoDefinitionBody))?;
    // The public Activator method is a placeholder. Its templates contain
    // only core library tokens. Resolve the one substitution in the caller.
    if body.declaring.as_ref() == "System.Activator"
        && body.name.as_ref() == "CreateInstance"
        && owner_assembly.is_core_library()
        && owner_assembly.is_runtime_provided(method.token())
    {
        let [argument] = body.arguments.as_slice() else {
            return Err(gap(MonoGap::NoArguments));
        };
        let mut template = definitions;
        let (slot, method) = template.activation_template(resolver, argument)
            .ok_or_else(|| gap(MonoGap::NoDefinitionBody))?;
        let Some(method) = method else {
            let (mut builder, _) = MirBuilder::new(&[]);
            let result = builder.emit(slot, cil::zero_inst(slot));
            builder.ret(result);
            return Ok(builder.finish(Some(slot)));
        };
        let locals = method.local_variables().iter().map(|ty| {
            // Construct saves the result across the leave from its try block.
            if *ty == SigType::Object {
                Ok(slot)
            } else {
                substituted_mir_type(ty, (&[], &[]), owner_assembly, None, template.references())
                    .ok_or_else(|| gap(MonoGap::UnsubstitutedSlot))
            }
        }).collect::<Result<Vec<_>, _>>()?;
        let (mut func, _) = cil::lower_method_typed(
            &method.body().ok_or_else(|| gap(MonoGap::NoDefinitionBody))?,
            &template,
            &[],
            &locals,
            cil::Returns::Value(slot),
            cil::Narrowing::default(),
        ).map_err(|e| gap(MonoGap::LowerCil(e)))?;
        if let Some(ordinal) = rebased {
            rebase_identities(&mut func, ordinal).map_err(gap)?;
        }
        return Ok(func);
    }
    let mut cil_body = method.body().ok_or_else(|| gap(MonoGap::NoDefinitionBody))?;
    // A library method can load a caller's type handle. Keep its original
    // arguments for identity and resolve slot layouts in the caller, just
    // as for a method of a constructed class. Check the emitted identities
    // below. Leave the existing restriction on virtual generic methods.
    let named = rebased.and_then(|_| {
        body.type_arguments.iter().chain(&body.arguments).find(|a| crate::generics::names_a_type(a))
    });
    let refuse = |argument: &SigType| gap(MonoGap::CrossAssemblyNamedArgument {
        argument: crate::generics::spell_sig(assembly, argument)
            .unwrap_or_else(|| alloc::format!("{argument:?}")),
    });
    let layouts = if let Some(argument) = named {
        if method.is_virtual() || !parameter_literals_only(owner_assembly, &cil_body) {
            return Err(refuse(argument));
        }
        let resolve = |args: &[SigType]| {
            crate::resolver::caller_resolved_arguments(args, assembly, resolver.references())
                .ok_or_else(|| refuse(argument))
        };
        Some((resolve(&body.type_arguments)?, resolve(&body.arguments)?))
    } else {
        None
    };
    definitions.mark_calls_as_stored(&method, &mut cil_body);
    let (type_args, method_args) = match &layouts {
        Some((types, methods)) => (types.as_slice(), methods.as_slice()),
        None => (body.type_arguments.as_ref(), body.arguments.as_ref()),
    };
    let typed = |sig: &SigType| -> Result<MirType, BuildError> {
        substituted_mir_type(
            sig,
            (type_args, method_args),
            owner_assembly,
            named.map(|_| assembly),
            if named.is_some() { resolver.references() } else { definitions.references() },
        )
        .ok_or_else(|| gap(MonoGap::UnsubstitutedSlot))
    };
    let mut arg_types = Vec::new();
    let mut pointees = Vec::new();
    let signature = method.signature();
    if let Some(signature) = &signature {
        if signature.has_this {
            arg_types.push(receiver_type(declared_by_value_type(owner_assembly, body.rid)));
            pointees.push(None);
        }
        for parameter in &signature.parameters {
            arg_types.push(typed(parameter)?);
            pointees.push(match parameter {
                SigType::ByRef(inner) => typed(inner).ok(),
                _ => None,
            });
        }
    }
    let returns = cil::Returns::declared_in(signature.as_ref(), &[], &body.arguments, typed)?;
    let mut local_types = Vec::new();
    for local in &method.local_variables() {
        local_types.push(typed(local)?);
    }
    let mut instantiated = definitions
        .with_type_arguments(body.type_arguments.clone())
        .with_method_arguments(body.arguments.clone())
        .with_planned_body(body.index);
    if let Some((types, methods)) = layouts {
        instantiated = instantiated.with_layout_arguments(types).with_method_layout_arguments(methods);
    }
    let mut func = cil::lower_method_typed(
        &cil_body,
        &instantiated,
        &arg_types,
        &local_types,
        returns,
        cil::Narrowing {
            pointees: &pointees,
            ..cil::Narrowing::default()
        },
    )
    .map(|body_ir| {
        let init = instantiated.instance_method_init(&method, body.constructed.as_deref());
        with_entry_initializer(body_ir, init).0
    })
    .map_err(|error| gap(endless_type_or(&instantiated, &cil_body, spelled, error)))?;
    if let Some(ordinal) = rebased {
        let minted = rebase_identities(&mut func, ordinal).map_err(gap)?;
        if let Some(argument) = named.filter(|_| minted) {
            return Err(refuse(argument));
        }
    }
    Ok(func)
}

/// A slot's MIR type with the instantiation applied FIRST, or `None` when it does not close.
///
/// **IT REFUSES WHERE [`mir_type`] FALLS BACK TO `I32`, AND THAT IS THE WHOLE REASON IT EXISTS.**
/// `mir_type` answers `MirType::I32` for every `SigType` it does not name, and `SigType::Var(0)` is
/// one of those. So handing it an unsubstituted `!0` types `Box<string>`'s parameter as an INTEGER
/// -- not a wrong size, a wrong GC TRACE MAP, which no size and no test that only checks `Box<int>`
/// can see. A body that cannot be typed is refused; it is never typed approximately.
///
/// **A NESTED instantiation is answered only where the answer is provable.** `` List`1<Box`1<int>> ``
/// as a slot type is a CLASS instantiation and therefore an `ObjectRef` whatever its arguments are.
/// A nested VALUE-type instantiation's MIR type needs the instantiated layout's SIZE, so it is taken
/// from [`crate::resolver::instantiated_value_type_slot_across`] -- the one function every
/// monomorphized site types such a slot by -- and refuses where that does, rather than taking
/// `mir_type`'s `I32`.
///
/// `arguments` are the two lists in force, of the constructed type whose body it is and of the generic
/// method: a method of `Box<int>` called at `string` has both (ECMA-335 6th ed II.9.3).
fn substituted_mir_type<'x>(
    sig: &SigType,
    arguments: (&[SigType], &[SigType]),
    assembly: &'x Assembly<'x>,
    argument_world: Option<&'x Assembly<'x>>,
    references: &[&'x Assembly<'x>],
) -> Option<MirType> {
    let closed = crate::generics::substitute_sig_with(sig, arguments.0, arguments.1)?;
    match &closed {
        SigType::Var(_) | SigType::MVar(_) => None,
        SigType::GenericInst { definition, .. } => match definition.as_ref() {
            SigType::Class(_) => Some(MirType::ObjectRef),
            SigType::ValueType(_) => crate::resolver::instantiated_value_type_slot_across(
                &closed,
                assembly,
                argument_world,
                references,
                &TargetLayout::ilp32(),
            ),
            _ => None,
        },
        other => mir_type(other, assembly, argument_world, references).ok(),
    }
}

/// Lowers the methods of a self-contained assembly REACHABLE from `entry`, rid-indexed, into a dense
/// module for [`riscv32::lower_object`]. Index 0 is the entry [`startup`] (board-init hook, then the
/// `.cctor`s the chain still owns, then `Main`); each reachable method sits at its `MethodDef` rid;
/// each type demanding precise initialization takes an index above the monomorphized bodies for its
/// [`type_init_thunk_body`]; every unreached rid is a [`stub`]. Reachability is a BFS over direct
/// `Call` edges seeded with `Main`, the CHAINED `.cctor`s, the board-init hook, and every
/// this-assembly vtable/itable dispatch target (an indirect call has no `Call` edge). Skipping the
/// unreached rids keeps the implicit `.ctor`'s `object::.ctor()` corlib call out of a self-contained
/// build -- the flat driver relies on the same property.
///
/// **A PRECISE TYPE'S INITIALIZER IS REACHED THROUGH ITS THUNK AND NOWHERE ELSE, WHICH IS THIS
/// PATH'S ONE STRUCTURAL DIFFERENCE FROM [`lower_assembly_seams`].** That tier lowers every planned
/// body unconditionally, so a thunk it emits is emitted whether or not anything calls it; here a
/// thunk is lowered only when a trigger site reaches it, and the `.cctor` only through the thunk. So
/// the seed must NOT contain the precise `.cctor`s: seeding them keeps the bodies alive for a reason
/// unrelated to the triggers, and a trigger site that was never emitted would then look exactly like
/// one that was.
///
/// **IT TAKES NO DESCRIPTOR LIST, AND DERIVING ITS OWN IS THE POINT RATHER THAN A CONVENIENCE.** A
/// caller's copy is computed before the plan exists, and a virtual GENERIC method's vtable slots
/// come FROM the plan -- so a list passed in is a twin that agrees with the emitted tables only
/// while no plan can change an ORDINARY type's numbering. This asks the resolver that holds the
/// plan; the caller re-derives its emitted copy from the same function.
#[cfg(feature = "riscv32")]
fn lower_reachable<'a>(
    assembly: &'a Assembly<'a>,
    entry: u32,
    references: &[&'a Assembly<'a>],
    reference_cctors: &[alloc::string::String],
    kind: BuildKind,
    argument_count: u32,
    mut monomorphized: MonomorphizedFailure<'_>,
) -> Result<(Vec<Function>, crate::generics::MonoPlan, reflection::Readers), BuildError> {
    let mut max_rid = entry;
    for type_def in assembly.type_defs() {
        for method in type_def.methods() {
            max_rid = max_rid.max(method.rid());
        }
    }
    let plan = crate::generics::MonoPlan::for_assembly_with_references(
        assembly,
        references,
        max_rid + 1,
    )
    .map_err(BuildError::Instantiations)?;
    let type_inits = crate::resolver::type_init_types(assembly, references);
    let thunk_base = max_rid as usize + 1 + plan.len();
    let thunk_indices: Vec<(u32, u32)> = type_inits
        .iter()
        .enumerate()
        .map(|(i, (type_row, _, _))| (*type_row, (thunk_base + i) as u32))
        .collect();
    let generic_inits = crate::resolver::generic_type_init_types(assembly, &plan, references);
    let generic_thunk_indices = generic_type_init_indices(&generic_inits, thunk_base + type_inits.len());
    let mut funcs: Vec<Function> = (0..thunk_base + type_inits.len() + generic_inits.len())
        .map(|_| stub())
        .collect();
    let mut lowered = vec![false; funcs.len()];
    let generic_methods = assembly.method_type_parameter_names();
    let cctors = startup_cctors(assembly, references);
    let init = find_native_export(assembly, "lamella_time_init");
    let resolver = MetadataResolver::new(assembly)
        .with_references(references)
        .with_monomorphized(plan.clone())
        .with_catch_matchers(true)
        .with_type_init_thunks(thunk_indices.clone())
        .with_generic_type_init_thunks(generic_thunk_indices.clone());
    let instantiated = resolver.instantiation_descriptors();
    refuse_undispatchable_instantiations(&resolver)?;
    let mut worklist: Vec<u32> = core::iter::once(entry)
        .chain(cctors.iter().copied())
        .chain(init)
        .collect();
    let entry_init = resolver.addressed_static_init(entry);
    if let Some(cil::TypeInitThunk::Local(init)) = &entry_init {
        worklist.push(*init);
    }
    let exported = assembly.unmanaged_callers_only();
    let void_status = void_exit_status(assembly, references, entry);
    if let Some(Inst::Call { callee, .. }) = &void_status {
        worklist.push(*callee);
    }
    let own = resolver.type_descriptors();
    let element_only = resolver.element_only_instantiations();
    for meta in own.iter().chain(instantiated.iter().filter(|meta| !element_only.contains(&meta.handle))) {
        for slot in &meta.vtable {
            if let crate::resolver::VtableEntry::Func(index) = slot {
                worklist.push(*index);
            }
        }
        for (_, impl_) in &meta.itable {
            if let crate::resolver::VtableEntry::Func(index) = impl_ {
                worklist.push(*index);
            }
        }
    }
    // A constructor or setter may be reachable only through a custom attribute.
    // Follow the generated calls into the same work list as calls from ordinary code.
    let start = funcs.len();
    let mut readers = reflection::append(&resolver, &mut funcs, &instantiated)?;
    for func in &funcs[start..] {
        for (_, inst) in func.blocks.iter().flat_map(|block| &block.insts) {
            if let Inst::Call { callee, .. } = inst && (*callee as usize) < start {
                worklist.push(*callee);
            }
        }
    }
    // The exception factory is emitted after this walk. When a program
    // supplies its own wrapper, follow the factory's call to its constructor
    // as soon as a reachable method requests the helpers.
    let resolver = resolver.with_exception_tests(funcs.len());
    let before_tests = funcs.len();
    let mut wrapper = caught_exception::local_wrapper(&resolver);
    let (resolver, vectors) = vector_interfaces::Routes::plan(resolver);
    while let Some(rid) = worklist.pop() {
        let Some(seen) = lowered.get_mut(rid as usize) else {
            continue;
        };
        if *seen {
            continue;
        }
        *seen = true;
        if exported.contains_key(&rid)
            && let Some(cil::TypeInitThunk::Local(init)) = resolver.addressed_static_init(rid)
        {
            worklist.push(init);
        }
        let func = match plan.bodies().iter().find(|body| body.index == rid) {
            Some(body) if body.declaration_only => deferred_trap_body(),
            Some(body) => trap_if_only_for_a_library(
                &plan,
                rid,
                lower_monomorphized_body(assembly, &resolver, body).or_else(|error| {
                    if matches!(monomorphized, MonomorphizedFailure::Defer(_))
                        && resolver.references_constructed_override(body)
                    {
                        return Err(error);
                    }
                    monomorphized.absorb(rid, &body.instantiation, &body.name, error)
                }),
            )?,
            None => match plan.method_bodies().iter().find(|body| body.index == rid) {
                Some(body) => trap_if_only_for_a_library(&plan, rid, lower_monomorphized_method_body(assembly, &resolver, body))?,
                None => match thunk_indices.iter().position(|(_, index)| *index == rid) {
                    Some(i) => {
                        let (_, cctor, flag_slot) = type_inits[i];
                        type_init_thunk(&resolver, StaticOwner::Own, flag_slot * 4, cctor)?
                    }
                    None => match generic_thunk_indices.iter().position(|(_, index)| *index == rid) {
                        Some(i) => {
                            let (_, cctor, place, flag_slot) = generic_inits[i];
                            type_init_thunk(&resolver, StaticOwner::Constructed(place), flag_slot * 4, cctor)?
                        }
                        None if generic_methods.contains_key(&rid) => deferred_trap_body(),
                        None => match lower_one_reachable(assembly, &resolver, rid)? {
                            Some(func) => func,
                            None => continue,
                        },
                    },
                },
            },
        };
        let start = funcs.len();
        resolver.append_exception_tests(&mut funcs);
        for block in func.blocks.iter().chain(funcs[start..].iter().flat_map(|test| &test.blocks)) {
            for (_, inst) in &block.insts {
                if wrapper.is_some() && caught_exception::requests_helpers(inst) {
                    worklist.extend(wrapper.take());
                }
                if let Some((_, target)) = vectors.target(inst) {
                    worklist.push(target);
                }
                if let Inst::Call { callee, .. } = inst {
                    if lowered.get(*callee as usize) == Some(&false) {
                        worklist.push(*callee);
                    }
                }
                if let Inst::FuncAddr { func } = inst {
                    let func = *func & !cil::WITH_NULL_RECEIVER;
                    if lowered.get(func as usize) == Some(&false) {
                        worklist.push(func);
                    }
                    // The target may already have been reached by a direct call.
                    // Its indirect entry still needs the initializer and its callees.
                    if let Some(cil::TypeInitThunk::Local(init)) = resolver.addressed_static_init(func) {
                        worklist.push(init);
                    }
                }
                if let Inst::AllocArray { element: Some(described), .. }
                | Inst::AllocArray2D { element: Some(described), .. }
                | Inst::AllocArrayMD { element: Some(described), .. }
                | Inst::Alloc { handle: described, .. } = inst
                    && element_only.contains(described)
                    && let Some(meta) = instantiated.iter().find(|meta| meta.handle == *described)
                {
                    let tables = meta.vtable.iter().chain(meta.itable.iter().map(|(_, entry)| entry));
                    for entry in tables {
                        if let crate::resolver::VtableEntry::Func(index) = entry
                            && lowered.get(*index as usize) == Some(&false)
                        {
                            worklist.push(*index);
                        }
                    }
                }
            }
        }
        funcs[rid as usize] = func;
    }
    let first = before_tests;
    vectors.bind(&mut funcs);
    lay_null_receivers(&mut funcs);
    readers.names.extend((first..funcs.len()).map(|index| alloc::format!("f{index}")));
    guard_addressed_statics(&resolver, &mut funcs, &mut []);
    funcs[0] = startup_with_references(
        init,
        reference_cctors,
        &cctors,
        entry_init,
        entry,
        entry_argument(assembly, references, entry, kind, argument_count)?,
        void_status,
    );
    Ok((funcs, plan, readers))
}

/// The MIR type of an instance method's `this`: a MANAGED POINTER when the method belongs to a value
/// type, and an object reference when it belongs to a class.
///
/// ECMA-335 II.13.3: a value type's instance methods receive `this` as a managed pointer to the
/// value, which may lie inside another object -- a struct field of a class instance, or an element of
/// an array. The type is what the stack maps report the slot as, so it decides whether the collector
/// resolves the object containing the address or takes the address for an object start.
fn receiver_type(value_type: bool) -> MirType {
    if value_type {
        MirType::ManagedPtr
    } else {
        MirType::ObjectRef
    }
}

/// Whether the method at MethodDef row `rid` of `assembly` is declared by a value type -- for the
/// paths that hold the method but not the type that declares it.
fn declared_by_value_type(assembly: &Assembly<'_>, rid: u32) -> bool {
    assembly
        .type_defs()
        .find(|type_def| type_def.methods().any(|method| method.rid() == rid))
        .is_some_and(|type_def| type_def.is_value_type())
}

/// Lowers the method at `MethodDef` rid `rid` to MIR (its plain managed body -- the same path
/// [`lower_assembly_debug`] takes for an ordinary method), or `Ok(None)` if there is no such method or
/// it has no LOWERABLE body. A body that fails to lower is `Err(BuildError::LowerCil)` -- FAIL LOUD,
/// never a silent stub (a stubbed reachable method would miscompile the program).
///
/// **A method with no CIL is not automatically a method with no body.** A delegate's `Invoke` is
/// Runtime-implemented, and it gets a synthesized dispatch from the same
/// [`delegate_invoke_synthesis`] the whole-assembly path uses. Abstract and extern methods answer
/// `None`.
#[cfg(feature = "riscv32")]
fn lower_one_reachable(
    assembly: &Assembly,
    resolver: &MetadataResolver,
    rid: u32,
) -> Result<Option<Function>, BuildError> {
    for type_def in assembly.type_defs() {
        for method in type_def.methods() {
            if method.rid() != rid {
                continue;
            }
            let signature = method.signature();
            if assembly.is_delegate_copy(type_def.name(), &method, signature.as_ref()) {
                return Ok(Some(delegates::copy_entries()));
            }
            if let Some(owner) = type_def.name()
                && gc::required(assembly, &owner, &method, signature.as_ref())
            {
                return gc::required_body(assembly, resolver.references(), &owner, &method, &signature)
                    .map(Some);
            }
            let Some(mut body) = method.body() else {
                return delegate_invoke_synthesis(
                    assembly,
                    resolver.references(),
                    type_def.is_delegate(),
                    method.name(),
                    &signature,
                );
            };
            if type_def.name().is_some_and(|name| {
                traps_in_place_of_its_body(
                    name.namespace,
                    name.name,
                    method.name(),
                    signature.as_ref().map_or(0, |sig| sig.parameters.len()),
                )
            }) {
                return Ok(Some(deferred_trap_body()));
            }
            resolver.mark_calls_as_stored(&method, &mut body);
            let mut arg_types = Vec::new();
            if let Some(sig) = &signature {
                if sig.has_this {
                    arg_types.push(receiver_type(type_def.is_value_type()));
                }
                for parameter in &sig.parameters {
                    arg_types.push(mir_type(parameter, assembly, None, resolver.references())?);
                }
            }
            let local_types: Vec<MirType> = method
                .local_variables()
                .iter()
                .map(|sig| mir_type(sig, assembly, None, resolver.references()))
                .collect::<Result<_, BuildError>>()?;
            let returns = cil::Returns::declared(signature.as_ref(), |sig| {
                mir_type(sig, assembly, None, resolver.references())
            })?;
            let (arg_narrow, local_narrow) =
                crate::resolver::narrowing_of(assembly, &method, resolver.references());
            return match cil::lower_method_typed(
                &body,
                resolver,
                &arg_types,
                &local_types,
                returns,
                cil::Narrowing {
                    args: &arg_narrow,
                    locals: &local_narrow,
                    pointees: &[],
                },
            ) {
                Ok(body_ir) => {
                    let init = resolver.instance_method_init(&method, None);
                    Ok(Some(with_entry_initializer(body_ir, init).0))
                }
                Err(error) => Err(lower_cil_error(assembly, rid, error)),
            };
        }
    }
    Ok(None)
}

/// AOT-lowers a whole assembly as a LINKABLE LIBRARY object for RISC-V (a corlib, a helper library) --
/// the RISC-V twin of [`build_library_object`]: every method is lowered with NO entry/startup, a public
/// method takes its stable cross-assembly symbol ([`extern_method_symbol`](crate::resolver::extern_method_symbol))
/// so a program's extern call binds against it, and every other method takes an assembly-unique internal
/// name (`L<hash>.f<rid>`, so two libraries' internals never clash). The build refuses a method
/// it cannot lower or emit unless the assembly defines `System.Object`. That core library
/// reports both kinds of failure and traps on entry to any method whose CIL did not lower.
#[cfg(feature = "riscv32")]
pub fn build_library_object_riscv(cil: &[u8]) -> Result<Vec<u8>, BuildError> {
    build_library_object_riscv_inner(cil, LibraryReferences::Own(&[])).map(|(bytes, _, _)| bytes)
}

/// As [`build_library_object_riscv`], but with the library's OWN references (its corlib, a
/// helper library) attached, so its bodies resolve cross-assembly types the way its compile did:
/// a `new object()` inside a library constructor needs the core library's layout to lower.
/// A cross-assembly `ldsfld` in a library body resolves to its
/// owner's region, exactly as a program's does.
#[cfg(feature = "riscv32")]
pub fn build_library_object_riscv_with_references(
    cil: &[u8],
    references: &[&[u8]],
) -> Result<Vec<u8>, BuildError> {
    build_library_object_riscv_inner(cil, LibraryReferences::Own(references)).map(|(bytes, _, _)| bytes)
}

/// As [`build_library_object_riscv_with_references`], and also the library's own calls into its
/// silent seams, each keyed by the symbol the object defines its caller under: what a program's
/// build asks of them once it knows what the program reaches
/// ([`refuse_reached_silent_seam_edges`]). For a link, supply the core library first,
/// then all other libraries in link order. Only dependencies receive ordinals.
#[cfg(feature = "riscv32")]
pub fn build_library_object_riscv_with_seam_edges(
    cil: &[u8],
    references: &[&[u8]],
) -> Result<(Vec<u8>, Vec<LibrarySeamEdge>), BuildError> {
    build_library_object_riscv_inner(cil, LibraryReferences::Link(references)).map(|(bytes, _, edges)| (bytes, edges))
}

#[cfg(feature = "riscv32")]
fn build_library_object_riscv_inner(
    cil: &[u8],
    inputs: LibraryReferences<'_>,
) -> Result<(Vec<u8>, LibraryBuildReport, Vec<LibrarySeamEdge>), BuildError> {
    let assembly = read_library(cil)?;
    let available = inputs.read()?;
    let names = TypeNames::for_library(&assembly, &available);
    let (assembly, available) = names.apply(assembly, &available);
    let (reference_assemblies, images) = inputs.select(assembly, available);
    let reference_cils = images.as_slice();
    let references: Vec<&Assembly> = reference_assemblies.iter().collect();
    names.check_tables(&assembly, &references)?;
    // The library has no entry point. Keep every failure for the report.
    let (mut funcs, _maps, fails, seams, duplicates, thunks, plan) =
        lower_assembly_seams(&assembly, None, &references, MonomorphizedFailure::Refuse, BuildKind::Release, false, true, false)?;
    refuse_duplicate_bodies(&duplicates)?;
    let prefix = library_prefix(cil);
    let resolver = MetadataResolver::new(&assembly)
        .with_references(&references)
        .with_monomorphized(plan);
    let mut descriptors = resolver.image_descriptors();
    let mut names = library_symbol_names(&assembly, &references, funcs.len(), &prefix);
    name_instantiated_bodies(resolver.monomorphized(), &prefix, &mut names);
    name_type_init_thunks(&assembly, &thunks, &mut names);
    names.extend(append_enum_to_string(
        &assembly,
        &resolver,
        &mut funcs,
        &mut descriptors,
        &prefix,
    ));
    names.extend(value_equals::append(&resolver, &mut funcs, &mut descriptors, &prefix));
    replace_exception_message(&assembly, &mut funcs);
    entry_arguments::share_empty_literal(&assembly, &references, &mut funcs, &mut names);
    let display_names = method_display_names(&assembly, funcs.len());
    let imported_edges = imported_silent_seam_edges(&funcs, &references, &display_names);
    refuse_silent_seam_edges(&imported_edges)?;
    let name_refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    append_reference_descriptors(&funcs, &resolver, &mut descriptors)?;
    point_referenced_enums_at_their_owner(&resolver, reference_cils, &mut descriptors);
    value_equals::point_references(&resolver, reference_cils, &mut descriptors);
    let statics = assembly_statics(cil, &assembly, false, resolver.monomorphized(), resolver.references());
    refuse_unrecorded_statics(&statics)?;
    let reference_regions: Vec<alloc::string::String> = reference_cils
        .iter()
        .zip(&reference_assemblies)
        .map(|(bytes, reference)| {
            assembly_statics(bytes, reference, false, &crate::generics::MonoPlan::default(), &[])
                .region_symbol()
        })
        .collect();
    let reference_region_refs: Vec<&str> = reference_regions.iter().map(|s| s.as_str()).collect();
    let qualifiers = crate::resolver::DescQualifiers {
        string: resolver.string_type_meta().map(|m| m.handle.0),
        type_object_class: resolver.type_object_class_meta().map(|m| m.handle.0),
        own: Some(alloc::format!(
            "{:08x}",
            lamella_metadata::fnv1a32(0x811c_9dc5, cil)
        )),
        references: reference_cils
            .iter()
            .map(|bytes| alloc::format!("{:08x}", lamella_metadata::fnv1a32(0x811c_9dc5, bytes)))
            .collect(),
    };
    let (bytes, stubs, _) = riscv32::lower_object_with_records(
        &funcs,
        &name_refs,
        &[],
        &descriptors,
        Some(&statics),
        &reference_region_refs,
        &qualifiers,
        riscv32::RiscvProfile::Rv32im,
        true,
        None,
        &Default::default(),
        Some(&resolver),
    )
    .map_err(BuildError::LowerRiscv)?;
    // Both targets report CIL lowering failures, machine code emission failures and
    // runtime methods without a synthesized body separately.
    let name_of = |rid: usize| {
        display_names
            .get(rid)
            .cloned()
            .flatten()
            .unwrap_or_else(|| alloc::format!("f{rid}"))
    };
    let report = LibraryBuildReport {
        cil_fails: fails
            .into_iter()
            .map(|(rid, error)| (rid, name_of(rid as usize), alloc::format!("{error:?}")))
            .collect(),
        emit_stubs: stubs
            .into_iter()
            .map(|(index, error)| (index as u32, name_of(index), alloc::format!("{error:?}")))
            .collect(),
        unsynthesized_seams: unsynthesized_seam_rows(
            &assembly,
            &seams,
            &display_names,
            &names,
            &vtable_slot_rids(&resolver),
        ),
        silent_seam_edges: silent_seam_call_edges(&assembly, &funcs, &seams, &display_names),
    };
    refuse_demoted_library_methods(&assembly, &report)?;
    let seam_edges = library_seam_edges(&report, &names);
    Ok((bytes, report, seam_edges))
}

/// As [`build_library_object_riscv`], but ALSO returning the [`LibraryBuildReport`] -- the RISC-V
/// twin of [`build_library_object_report`]. The object bytes are identical; the report is
/// observation only.
#[cfg(feature = "riscv32")]
pub fn build_library_object_riscv_report(
    cil: &[u8],
) -> Result<(Vec<u8>, LibraryBuildReport), BuildError> {
    build_library_object_riscv_inner(cil, LibraryReferences::Own(&[])).map(|(bytes, report, _)| (bytes, report))
}

/// As [`build_library_object_riscv_report`], with the library's OWN references attached.
#[cfg(feature = "riscv32")]
pub fn build_library_object_riscv_report_with_references(
    cil: &[u8],
    references: &[&[u8]],
) -> Result<(Vec<u8>, LibraryBuildReport), BuildError> {
    build_library_object_riscv_inner(cil, LibraryReferences::Own(references)).map(|(bytes, report, _)| (bytes, report))
}

/// AOT-lowers a whole assembly as a LINKABLE LIBRARY object (a corlib, a helper library): every public
/// static method becomes a global symbol (named by `extern_method_symbol`) a program's extern call
/// resolves against. A method whose body never became MIR refuses the build
/// ([`BuildError::PlaceholderLibraryMethod`]), and so does one that cannot be emitted
/// ([`BuildError::StubbedLibraryMethod`]). A core library reports both kinds of failure and
/// traps on entry to any method whose CIL did not lower.
/// No entry/startup ([`arm32::lower_object_library`]).
///
/// Built as a Release build ([`BuildKind`]) whatever the program's kind, as a .NET program's
/// references are optimized whichever way the program itself is built.
#[cfg(feature = "arm32")]
pub fn build_library_object(cil: &[u8]) -> Result<Vec<u8>, BuildError> {
    build_library_object_inner(cil, &[], false).map(|(bytes, _)| bytes)
}

/// As [`build_library_object`], but with the library's OWN referenced assembly (corlib) attached
/// -- a NON-corlib library (`System.Net.NetworkInformation`) allocates and
/// extends corlib types, so its bodies need corlib's layouts/slot numbering exactly as a program's
/// do. Without this information the build can fail to lower even a `new object()` in a `.cctor`.
#[cfg(feature = "arm32")]
pub fn build_library_object_with_reference(
    cil: &[u8],
    reference: &[u8],
) -> Result<Vec<u8>, BuildError> {
    build_library_object_inner(cil, &[reference], false).map(|(bytes, _)| bytes)
}

/// [`build_library_object_with_reference`] for an ORDERED reference list -- the N-reference
/// deploy shape's middle layer: a BSP assembly references corlib AND System.Device, so its
/// bodies resolve names across both (first declarer wins), its reference-owned descriptors and
/// cross-assembly statics qualify by each owner's hash, and its derived types span cross-
/// assembly base chains. Pass the references in the SAME order every consumer of this library
/// set uses (corlib first by convention) -- ordinals are identity.
///
/// `wide` targets a Mainline (M33) part: a far reference relaxes to its wide Thumb-2 form
/// (`B.W`/`ADR.W`). On a v6-M target (`false`) it splices a literal-pool veneer instead -- a far
/// branch becomes a `ldr; add pc; ...; pop {pc}` long branch and a far `adr` a `ldr; add pc`
/// address computation -- so a big-branch method (a Pico2 BSP's `SpiDriver::Configure`) encodes on
/// EITHER target rather than deferring. The object is byte-identical to the wide build for a method
/// with no out-of-reach reference (the veneer/widen fires only for one).
#[cfg(feature = "arm32")]
pub fn build_library_object_with_references(
    cil: &[u8],
    references: &[&[u8]],
    wide: bool,
) -> Result<Vec<u8>, BuildError> {
    build_library_object_inner(cil, references, wide).map(|(bytes, _)| bytes)
}

/// As [`build_library_object_with_references`], and also the library's own calls into its silent
/// seams, each keyed by the symbol the object defines its caller under: what a program's build asks
/// of them once it knows what the program reaches ([`refuse_reached_silent_seam_edges`]).
/// For a link, supply the core library first, then all other libraries in link
/// order. Only dependencies receive ordinals.
#[cfg(feature = "arm32")]
pub fn build_library_object_with_seam_edges(
    cil: &[u8],
    references: &[&[u8]],
    wide: bool,
) -> Result<(Vec<u8>, Vec<LibrarySeamEdge>), BuildError> {
    build_library_object_core(cil, LibraryReferences::Link(references), wide, false).map(|(bytes, _, _, edges)| (bytes, edges))
}

/// One entry of a [`LibraryBuildReport`]: the METHOD_DEF rid, the method's readable name
/// (`Namespace.Type::Method`), and the error text that demoted it.
pub type LibraryReportEntry = (u32, alloc::string::String, alloc::string::String);

/// What a `[RuntimeProvided]` seam that this build did NOT synthesize got emitted as instead. The
/// two differ in exactly one property that matters: whether reaching it is observable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeamDisposition {
    /// The corlib's own PLACEHOLDER body lowered as written -- `return null`, `return 0`, or nothing
    /// at all. The method answers a constant and no caller can tell it apart from a real answer, so
    /// this is the silent-wrong-answer disposition (`TlsNative::SessionFlags` reporting "no
    /// validation errors" because 0 is also its "clean" encoding).
    Placeholder,
    /// A TRAP body: reaching it faults. Not silent, so it needs no build-time refusal -- the fault
    /// IS the enforcement -- except for two kinds of trapped seam whose DIRECT calls are refused as a
    /// placeholder's are ([`refuses_a_direct_call`]): a seam trapped because its placeholder misleads
    /// through a slot, and a private core a managed member hands its work to
    /// ([`split_core_placeholder_lies`]). Such a core's only direct call is the class library's own,
    /// so the linked build refuses a program that reaches that call, and only a build that makes no
    /// reach walk meets the trap. `System.Array`'s untyped element primitives take this until they
    /// are synthesized.
    Trap,
}

/// A CALL EDGE from emitted code into a `[RuntimeProvided]` seam this build left as a SILENT
/// placeholder (no synthesis, no `[IntendedDefault]`, no trap) -- the caller will be told a constant
/// and cannot tell -- or trapped because its placeholder misleads through a slot, which a direct call
/// names as plainly, or a private core a managed member hands its work to, trapped because its
/// placeholder would answer null for an object the program asked for ([`refuses_a_direct_call`]).
/// This is the edge a strict build refuses over ([`BuildError::SilentSeamCallEdge`]), and, when a
/// library's own code makes it, the edge the linked build refuses a program for reaching; an edge
/// into a marked seam, or one trapped for any other reason, is not one.
#[derive(Debug, Clone)]
pub struct SeamCallEdge {
    /// The METHOD_DEF rid of the calling method.
    pub caller_rid: u32,
    /// The caller's readable name (`Namespace.Type::Method`).
    pub caller: alloc::string::String,
    /// The METHOD_DEF rid of the seam called.
    pub seam_rid: u32,
    /// The seam's readable name.
    pub seam: alloc::string::String,
}

/// One `[RuntimeProvided]` seam that reached codegen without a synthesized body -- the third
/// silent-demotion layer of a [`LibraryBuildReport`], and the set an image's placeholder audit
/// intersects with the linker's post-`--gc-sections` symbols to answer "which of these does this
/// program actually reach".
#[derive(Debug, Clone)]
pub struct UnsynthesizedSeam {
    /// The METHOD_DEF rid of the seam.
    pub rid: u32,
    /// Its readable name (`Namespace.Type::Method`).
    pub name: alloc::string::String,
    /// The SYMBOL this build emits it under, so the row joins directly against a link map or an
    /// `llvm-nm` listing: the mangled cross-assembly export for an accessible method, else the
    /// internal `L<hash>.f<rid>` (or a program's `f<rid>`).
    pub symbol: alloc::string::String,
    /// Whether the seam declares `[IntendedDefault]` -- its compiled-out default IS the intended
    /// answer, so a build that does not synthesize it is still correct.
    pub intended_default: bool,
    /// What was emitted in place of the missing body.
    pub disposition: SeamDisposition,
    /// Whether the lowering FOLDS every `call` to this method into a backend intrinsic
    /// ([`crate::resolver::folded_intrinsic`]). A folded seam's placeholder body cannot be reached by
    /// a call, so it is NOT a live silent-wrong-answer even though nothing synthesized it, and
    /// counting it as one overstates the risk. Scope: this answers for CALLS only -- a seam reached
    /// through a VIRTUAL slot or through a reference's internals is the linker's reachability
    /// question, which this flag does not speak to.
    pub folded_to_intrinsic: bool,
    /// Whether this seam OCCUPIES A VTABLE SLOT of some type in this assembly -- so a `callvirt` on
    /// that type reaches it with no `call` naming its rid, and the call-edge audit
    /// ([`LibraryBuildReport::silent_seam_edges`]) structurally cannot see it.
    ///
    /// The failure this guards against: `System.Object::ToString` reached through every type's slot
    /// as an unsynthesized seam whose body returns `null` is refused by no build, so every AOT image
    /// answers `null` for a type name. A SILENT seam in a slot is therefore the
    /// worst row in this census rather than a milder one -- the loud guard is the one thing that
    /// does not apply to it.
    pub in_vtable_slot: bool,
}

/// What [`build_library_object_report`] observed while building: the three distinct demotion layers a
/// library method can fall through. A build refuses the first two -- a body that never became MIR and
/// a method it could not emit -- unless the library is a core library, and reports the third.
#[derive(Debug, Default)]
pub struct LibraryBuildReport {
    /// Each `(rid, name, CilError)` identifies a method whose CIL did not lower to MIR.
    /// The core library defines `System.Object` and emits a trap for each such method.
    /// A strict build of any other library fails with [`BuildError::PlaceholderLibraryMethod`].
    pub cil_fails: Vec<LibraryReportEntry>,
    /// Methods whose MIR failed the OBJECT-EMIT stage, which a bare return in their place would answer
    /// with its first argument. `(rid, name, LowerError)`; `CodeTooLarge` marks a method whose body
    /// lowers alone while the whole object could not encode with it in. Empty in any report a build
    /// returns unless the library is a core library: any other build with one refuses
    /// ([`BuildError::StubbedLibraryMethod`]).
    pub emit_stubs: Vec<LibraryReportEntry>,
    /// `[RuntimeProvided]` seams the build did not synthesize. Unlike the two above this is not a
    /// FAILURE -- the body was never in the assembly to lower -- which is exactly why it stayed
    /// invisible: the method compiles, links, and answers a constant.
    pub unsynthesized_seams: Vec<UnsynthesizedSeam>,
    /// Where this assembly's OWN emitted code calls one of those seams in its silent disposition.
    /// A seam nobody calls is a gap; a seam somebody calls is a wrong answer in waiting, and this is
    /// the list that separates them.
    pub silent_seam_edges: Vec<SeamCallEdge>,
}

/// As [`build_library_object`], but also returning the [`LibraryBuildReport`] -- the CIL->MIR fail
/// list `lower_assembly_debug` computes and the object-emit stub set the emit fixpoint tracks
/// internally. The object bytes are IDENTICAL to
/// [`build_library_object`]'s; the report is observation only. A caller diagnosing a silently
/// wrong library call reads this to separate "the method is a stub" from "dispatch reached the
/// wrong slot" in one run.
#[cfg(feature = "arm32")]
pub fn build_library_object_report(cil: &[u8]) -> Result<(Vec<u8>, LibraryBuildReport), BuildError> {
    build_library_object_inner(cil, &[], false)
}

/// [`build_library_object_with_reference`]'s report twin (see [`build_library_object_report`]).
#[cfg(feature = "arm32")]
pub fn build_library_object_report_with_reference(
    cil: &[u8],
    reference: &[u8],
) -> Result<(Vec<u8>, LibraryBuildReport), BuildError> {
    build_library_object_inner(cil, &[reference], false)
}

/// [`build_library_object_with_references`]'s report twin (see [`build_library_object_report`]);
/// `wide` is the same Mainline (M33) far-branch relaxation flag.
#[cfg(feature = "arm32")]
pub fn build_library_object_report_with_references(
    cil: &[u8],
    references: &[&[u8]],
    wide: bool,
) -> Result<(Vec<u8>, LibraryBuildReport), BuildError> {
    build_library_object_inner(cil, references, wide)
}

#[cfg(feature = "arm32")]
fn build_library_object_inner(
    cil: &[u8],
    references: &[&[u8]],
    wide: bool,
) -> Result<(Vec<u8>, LibraryBuildReport), BuildError> {
    build_library_object_core(cil, LibraryReferences::Own(references), wide, false)
        .map(|(bytes, report, _, _)| (bytes, report))
}

/// A LIBRARY object for a build that links it into ONE program and dead-strips the result, so that a
/// method this build cannot produce refuses only a program that reaches it.
///
/// If the build cannot lower or emit a method, it emits a trap under that method's symbol and
/// returns the failure alongside the object. This includes monomorphized methods and methods
/// in the core library. Only the program's link can tell which methods it needs, so
/// [`reachable_objects`] refuses the link if any of those symbols survive dead code elimination.
///
/// Returned beside them, the library's own calls into its silent seams, keyed by the caller's
/// symbol, for [`refuse_reached_silent_seam_edges`] to ask of the same link.
#[cfg(feature = "linked")]
fn build_library_object_deferring(
    cil: &[u8],
    references: &[&[u8]],
    wide: bool,
) -> Result<(Vec<u8>, Vec<DeferredBody>, Vec<LibrarySeamEdge>), BuildError> {
    build_library_object_core(cil, LibraryReferences::Link(references), wide, true)
        .map(|(bytes, _, deferred, seam_edges)| (bytes, deferred, seam_edges))
}

/// A method a deferring build could not produce and emitted as a TRAP under its own symbol: any
/// method of a library ([`build_library_object_deferring`]), or a monomorphized body of the program
/// ([`build_linked_program_object`]).
#[cfg(any(feature = "arm32", feature = "riscv32"))]
#[cfg_attr(not(feature = "linked"), allow(dead_code))]
struct DeferredBody {
    /// The symbol its object defines the trap under, which is what the link is asked about.
    symbol: alloc::string::String,
    /// The method's readable name: `Namespace.Type::Method`, or `Instantiation::Method` for a
    /// monomorphized body.
    method: alloc::string::String,
    /// Why its body could not be produced.
    reason: alloc::string::String,
    /// The assemblies its body uses that the build lowering it was not given
    /// ([`unsupplied_assemblies_used_by`]); empty when none is missing, and for a body that is not
    /// one of a library's own methods.
    unsupplied: Vec<alloc::string::String>,
}

/// [`build_library_object_inner`], or with `defer` the build [`build_library_object_deferring`]
/// describes, which also returns what it deferred.
#[cfg(feature = "arm32")]
fn build_library_object_core(
    cil: &[u8],
    inputs: LibraryReferences<'_>,
    wide: bool,
    defer: bool,
) -> Result<(Vec<u8>, LibraryBuildReport, Vec<DeferredBody>, Vec<LibrarySeamEdge>), BuildError> {
    let assembly = read_library(cil)?;
    let available = inputs.read()?;
    let names = TypeNames::for_library(&assembly, &available);
    let (assembly, available) = names.apply(assembly, &available);
    let (reference_assemblies, images) = inputs.select(assembly, available);
    let references = images.as_slice();
    // The library has no entry point. Keep every failure for the report.
    let reference_list: Vec<&Assembly> = reference_assemblies.iter().collect();
    names.check_tables(&assembly, &reference_list)?;
    let mut monomorphized = Vec::new();
    let monomorphized_failure = if defer {
        MonomorphizedFailure::Defer(&mut monomorphized)
    } else {
        MonomorphizedFailure::Refuse
    };
    let (mut funcs, _maps, fails, seams, duplicates, thunks, plan) =
        lower_assembly_seams(&assembly, None, &reference_list, monomorphized_failure, BuildKind::Release, false, true, false)?;
    refuse_duplicate_bodies(&duplicates)?;
    // The core library already has traps. Give deferred methods in other libraries the same
    // protection in case a caller links the object without checking the reported failures.
    if defer && !assembly.is_core_library() {
        for (rid, _) in &fails {
            funcs[*rid as usize] = deferred_trap_body();
        }
    }
    let unsupplied: Vec<(u32, Vec<alloc::string::String>)> = if defer {
        fails
            .iter()
            .map(|(rid, _)| {
                (
                    *rid,
                    unsupplied_assemblies_used_by(&assembly, *rid, &reference_list),
                )
            })
            .filter(|(_, missing)| !missing.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    let prefix = library_prefix(cil);
    let mut names = library_symbol_names(&assembly, &reference_list, funcs.len(), &prefix);
    name_instantiated_bodies(&plan, &prefix, &mut names);
    name_type_init_thunks(&assembly, &thunks, &mut names);
    let qualifiers = arm32::DescQualifiers {
        string: MetadataResolver::new(&assembly)
            .with_references(&reference_list)
            .string_type_meta()
            .map(|m| m.handle.0),
        type_object_class: MetadataResolver::new(&assembly)
            .with_references(&reference_list)
            .type_object_class_meta()
            .map(|m| m.handle.0),
        own: Some(alloc::format!("{:08x}", lamella_metadata::fnv1a32(0x811c_9dc5, cil))),
        references: references
            .iter()
            .map(|bytes| alloc::format!("{:08x}", lamella_metadata::fnv1a32(0x811c_9dc5, bytes)))
            .collect(),
    };
    let resolver = MetadataResolver::new(&assembly)
        .with_references(&reference_list)
        .with_monomorphized(plan);
    let mut descriptors = resolver.image_descriptors();
    names.extend(append_enum_to_string(
        &assembly,
        &resolver,
        &mut funcs,
        &mut descriptors,
        &prefix,
    ));
    names.extend(value_equals::append(&resolver, &mut funcs, &mut descriptors, &prefix));
    replace_exception_message(&assembly, &mut funcs);
    entry_arguments::share_empty_literal(&assembly, &reference_list, &mut funcs, &mut names);
    let display_names = method_display_names(&assembly, funcs.len());
    let imported_edges = imported_silent_seam_edges(&funcs, &reference_list, &display_names);
    refuse_silent_seam_edges(&imported_edges)?;
    let name_refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    append_reference_descriptors(&funcs, &resolver, &mut descriptors)?;
    point_referenced_enums_at_their_owner(&resolver, references, &mut descriptors);
    value_equals::point_references(&resolver, references, &mut descriptors);
    let statics = assembly_statics(cil, &assembly, false, resolver.monomorphized(), resolver.references());
    refuse_unrecorded_statics(&statics)?;
    let mode = arm32::ObjectBuildMode {
        emit_entry: false, defer_encode: defer, qualifiers: &qualifiers, wide, debug_bodies: 0..0,
    };
    let (bytes, stubs, _) = arm32::lower_object_with_records(
        &funcs, &name_refs, &[], &descriptors, Some(&statics), &mode, None, &Default::default(), Some(&resolver),
    )
    .map_err(BuildError::LowerArm)?;
    let name_of = |rid: usize| {
        display_names
            .get(rid)
            .cloned()
            .flatten()
            .unwrap_or_else(|| alloc::format!("f{rid}"))
    };
    let report = LibraryBuildReport {
        cil_fails: fails
            .into_iter()
            .map(|(rid, error)| (rid, name_of(rid as usize), alloc::format!("{error:?}")))
            .collect(),
        emit_stubs: stubs
            .into_iter()
            .map(|(index, error)| (index as u32, name_of(index), alloc::format!("{error:?}")))
            .collect(),
        unsynthesized_seams: unsynthesized_seam_rows(
            &assembly,
            &seams,
            &display_names,
            &names,
            &vtable_slot_rids(&resolver),
        ),
        silent_seam_edges: silent_seam_call_edges(&assembly, &funcs, &seams, &display_names),
    };
    if defer {
        let deferred = deferred_bodies(&report, monomorphized, &names, &unsupplied)?;
        let seam_edges = library_seam_edges(&report, &names);
        return Ok((bytes, report, deferred, seam_edges));
    }
    refuse_demoted_library_methods(&assembly, &report)?;
    let seam_edges = library_seam_edges(&report, &names);
    Ok((bytes, report, Vec::new(), seam_edges))
}

/// A library method's own call into one of the library's silent seams, keyed by the SYMBOL its
/// object defines the caller under -- what a program's build asks, once it knows what the program
/// reaches ([`refuse_reached_silent_seam_edges`]).
#[cfg(any(feature = "arm32", feature = "riscv32"))]
#[derive(Debug, Clone)]
pub struct LibrarySeamEdge {
    /// The calling method's symbol in the library's object.
    pub symbol: alloc::string::String,
    /// The calling method's readable name (`Namespace.Type::Method`).
    pub caller: alloc::string::String,
    /// The seam's readable name.
    pub seam: alloc::string::String,
}

/// `report`'s silent seam edges, each keyed by the symbol `names` gives its caller's function index.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn library_seam_edges(
    report: &LibraryBuildReport,
    names: &[alloc::string::String],
) -> Vec<LibrarySeamEdge> {
    report
        .silent_seam_edges
        .iter()
        .filter_map(|edge| {
            Some(LibrarySeamEdge {
                symbol: names.get(edge.caller_rid as usize)?.clone(),
                caller: edge.caller.clone(),
                seam: edge.seam.clone(),
            })
        })
        .collect()
}

/// What a deferring build deferred: the CIL fails and emit stubs `report` names, and the monomorphized
/// bodies that did not lower, each keyed by the SYMBOL `names` gives its function index. `names` is
/// the list the emission was handed, so every symbol here is one the object defines.
///
/// `unsupplied` pairs a CIL fail's rid with the assemblies its body uses that the build was not
/// given; a rid it does not list uses none.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn deferred_bodies(
    report: &LibraryBuildReport,
    monomorphized: Vec<(u32, alloc::string::String, alloc::string::String)>,
    names: &[alloc::string::String],
    unsupplied: &[(u32, Vec<alloc::string::String>)],
) -> Result<Vec<DeferredBody>, BuildError> {
    let missing_for = |rid: u32| {
        unsupplied
            .iter()
            .find(|(failed, _)| *failed == rid)
            .map_or_else(Vec::new, |(_, missing)| missing.clone())
    };
    let failed = report
        .cil_fails
        .iter()
        .cloned()
        .map(|(rid, method, reason)| (rid, method, reason, missing_for(rid)));
    let stubbed = report
        .emit_stubs
        .iter()
        .cloned()
        .chain(monomorphized)
        .map(|(index, method, reason)| (index, method, reason, Vec::new()));
    failed
        .chain(stubbed)
        .map(|(index, method, reason, unsupplied)| match names.get(index as usize) {
            Some(symbol) => Ok(DeferredBody {
                symbol: symbol.clone(),
                method,
                reason,
                unsupplied,
            }),
            None => Err(BuildError::StubbedLibraryMethod {
                method,
                reason,
                total: 1,
            }),
        })
        .collect()
}

/// The [`LibraryBuildReport`] rows for the seams [`lower_assembly_seams`] left unsynthesized: each
/// named twice -- readably, and by the SYMBOL this build emits it under, so a row joins straight
/// against a link map (`symbols` is the same rid-indexed list the emission was handed, so the two
/// cannot disagree). `[IntendedDefault]` is read here rather than in the lowering because it is a
/// property of the seam's CONTRACT, not of what the backend managed to emit.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn unsynthesized_seam_rows(
    assembly: &Assembly,
    seams: &[SeamRow],
    display_names: &[Option<alloc::string::String>],
    symbols: &[alloc::string::String],
    vtable_slot_rids: &[u32],
) -> Vec<UnsynthesizedSeam> {
    seams
        .iter()
        .map(|(rid, disposition, folded)| UnsynthesizedSeam {
            folded_to_intrinsic: *folded,
            in_vtable_slot: vtable_slot_rids.contains(rid),
            rid: *rid,
            name: display_names
                .get(*rid as usize)
                .cloned()
                .flatten()
                .unwrap_or_else(|| alloc::format!("f{rid}")),
            symbol: symbols
                .get(*rid as usize)
                .cloned()
                .unwrap_or_else(|| alloc::format!("f{rid}")),
            intended_default: assembly.is_intended_default(Token::new(table::METHOD_DEF, *rid)),
            disposition: *disposition,
        })
        .collect()
}

/// Every method rid this assembly places in a VTABLE SLOT -- the set a `callvirt` can reach without
/// any `call` naming the rid, which is precisely what [`silent_seam_call_edges`] cannot see.
///
/// A slot filled from a REFERENCED assembly is an `Extern` symbol rather than a rid and is not
/// collected: this answers "which of MY methods are virtually reachable", which is the question the
/// census rows are about. Duplicates are kept -- the caller only membership-tests -- because a method
/// legitimately occupies the same slot in every derived type that inherits it.
fn vtable_slot_rids(resolver: &MetadataResolver<'_>) -> Vec<u32> {
    resolver
        .vtables()
        .into_iter()
        .flat_map(|(_, entries)| entries)
        .filter_map(|entry| match entry {
            crate::resolver::VtableEntry::Func(rid) => Some(rid),
            crate::resolver::VtableEntry::Extern(_) | crate::resolver::VtableEntry::Membership => None,
        })
        .collect()
}

/// Every direct CALL EDGE from `funcs` into a seam of `seams` that [`refuses_a_direct_call`] -- an
/// unmarked placeholder, a seam trapped because its placeholder misleads through a slot, or a
/// private core a managed member hands its work to, the question [`imported_silent_seams`] asks of
/// a reference's. Both edge kinds a rid names directly are counted: a `call`
/// ([`Inst::Call`]) and taking the method's ADDRESS ([`Inst::FuncAddr`], a `ldftn` behind a delegate
/// -- deferring the call does not make the answer less wrong).
///
/// SCOPE, and it is a LOWER BOUND rather than the whole answer: this sees the edges a rid names, so
/// it covers every direct `call`. It does NOT resolve a `callvirt`/interface dispatch back to a
/// candidate seam -- a slot maps to a method only through a type's descriptor, and an override may
/// displace it -- and a VIRTUAL seam is a real case, not a hypothetical one: `System.Object::ToString`
/// is itself an unsynthesized seam, reached through every type's vtable slot rather than by any call
/// edge. Nor does it see what a caller reaches through a REFERENCE's own internals. Both of those are
/// decided by the linker's reachability, which is where the census rows' symbols are meant to be
/// intersected -- this refuses what a single assembly can prove on its own.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn silent_seam_call_edges(
    assembly: &Assembly,
    funcs: &[Function],
    seams: &[SeamRow],
    display_names: &[Option<alloc::string::String>],
) -> Vec<SeamCallEdge> {
    let mut declared: alloc::collections::BTreeMap<
        u32,
        (lamella_metadata::TypeName<'_>, lamella_metadata::Method<'_>),
    > = alloc::collections::BTreeMap::new();
    for type_def in assembly.type_defs() {
        let Some(type_name) = type_def.name() else {
            continue;
        };
        for method in type_def.methods() {
            if seams.iter().any(|(seam, ..)| *seam == method.rid()) {
                declared.insert(method.rid(), (type_name, method));
            }
        }
    }
    let silent: Vec<u32> = seams
        .iter()
        .filter(|(rid, disposition, folded)| {
            if declared.get(rid).is_some_and(|(owner, method)| {
                gc::required(assembly, owner, method, method.signature().as_ref())
            }) {
                return true;
            }
            let placeholder = *disposition == SeamDisposition::Placeholder;
            !*folded
                && !assembly.is_intended_default(Token::new(table::METHOD_DEF, *rid))
                && declared.get(rid).map_or(placeholder, |(type_name, method)| {
                    refuses_a_direct_call(placeholder, type_name, method)
                })
        })
        .map(|(rid, ..)| *rid)
        .collect();
    if silent.is_empty() {
        return Vec::new();
    }
    let name_of = |rid: u32| {
        display_names
            .get(rid as usize)
            .cloned()
            .flatten()
            .unwrap_or_else(|| alloc::format!("f{rid}"))
    };
    let mut edges: Vec<SeamCallEdge> = Vec::new();
    for (caller_rid, func) in funcs.iter().enumerate() {
        let caller_rid = caller_rid as u32;
        for block in &func.blocks {
            for (_, inst) in &block.insts {
                let callee = match inst {
                    Inst::Call { callee, .. } => *callee,
                    Inst::FuncAddr { func } => *func,
                    _ => continue,
                };
                if callee == caller_rid || !silent.contains(&callee) {
                    continue;
                }
                if edges
                    .iter()
                    .any(|e| e.caller_rid == caller_rid && e.seam_rid == callee)
                {
                    continue;
                }
                edges.push(SeamCallEdge {
                    caller_rid,
                    caller: name_of(caller_rid),
                    seam_rid: callee,
                    seam: name_of(callee),
                });
            }
        }
    }
    edges
}

/// The CROSS-ASSEMBLY half of the caller audit: every SILENT seam of `reference` that this module's
/// emitted code calls by symbol. A managed call into another assembly lowers to [`Inst::PInvoke`]
/// carrying the callee's mangled export symbol ([`crate::resolver::extern_method_symbol`]) -- the
/// same name the defining library object exports it under, which is exactly why the link SUCCEEDS
/// and the caller is then told a constant.
///
/// Ordered so the expensive question is asked last: the flag tests and the mangle are cheap, and only
/// a symbol this module actually imports pays for the attribute walk and the synthesis-table lookup.
/// That matters -- an unconditional `[RuntimeProvided]` walk of a corlib costs ~230 ms in a debug
/// build, which no program build can afford to spend on every reference.
///
/// It asks [`named_across_assemblies`], the predicate [`library_symbol_names`] exports by, with the
/// callable kinds reduced by what is known here: a marked method is never `is_plain_instance`, and
/// one this backend synthesizes is not silent, so a static method is the only callable kind left. A
/// symbol two methods share is DEMOTED to internal by the library build, so it cannot be a silent
/// path -- the program fails to link instead.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn imported_silent_seams<'a>(
    reference: &'a Assembly<'a>,
    reference_refs: &[&'a Assembly<'a>],
    imports: &[&str],
) -> Vec<(u32, alloc::string::String, alloc::string::String)> {
    let mut found: Vec<(u32, alloc::string::String, alloc::string::String)> = Vec::new();
    if imports.is_empty() {
        return found;
    }
    let friends = !reference.friend_assemblies().is_empty();
    for type_def in reference.type_defs() {
        let Some(type_name) = type_def.name() else {
            continue;
        };
        let mut declaring: Option<alloc::string::String> = None;
        for method in type_def.methods() {
            if !named_across_assemblies(
                &method,
                method.is_static(),
                friends,
                compiler_generated(type_name.name, &method),
            ) {
                continue;
            }
            let Some(method_name) = method.name() else {
                continue;
            };
            let Some(sig) = crate::resolver::decodable_signature(&method) else {
                continue;
            };
            let declaring = declaring.get_or_insert_with(|| crate::resolver::symbol_type_name(reference, type_def.token()));
            let symbol = crate::resolver::method_symbol(declaring, reference, method_name, &sig.parameters, &sig.return_type);
            if !imports.contains(&symbol.as_str()) {
                continue;
            }
            let token = Token::new(table::METHOD_DEF, method.rid());
            let required = gc::required(reference, &type_name, &method, Some(&sig));
            if !required
                && (!reference.is_runtime_provided(token) || reference.is_intended_default(token))
            {
                continue;
            }
            let emission = synthesized_seam_body(
                reference, reference_refs, &type_name, &method, &method.signature(), SeamTarget::Library,
            );
            let refused = if required {
                !matches!(emission, SeamEmission::Synthesized(_))
            } else {
                refuses_a_direct_call(matches!(emission, SeamEmission::Placeholder), &type_name, &method)
            };
            if !refused {
                continue;
            }
            found.push((
                method.rid(),
                alloc::format!(
                    "{}{}{}::{method_name}",
                    type_name.namespace,
                    if type_name.namespace.is_empty() { "" } else { "." },
                    type_name.name
                ),
                symbol,
            ));
        }
    }
    found
}

/// Every call edge from `funcs` into a SILENT seam that a REFERENCE owns -- the cross-assembly half of
/// the caller audit, over the whole reference list. Each reference is read against the ones before
/// it, the order its own compile saw them in, so its seam bodies resolve the way its own library
/// build resolves them. The caller is the function that imports the seam's symbol, looked up rather
/// than guessed, so a refusal names both ends of the edge.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn imported_silent_seam_edges<'a>(
    funcs: &[Function],
    references: &[&'a Assembly<'a>],
    display_names: &[Option<alloc::string::String>],
) -> Vec<SeamCallEdge> {
    let imports = pinvoke_imports(funcs);
    let import_names: Vec<&str> = imports.iter().map(|(name, _)| name.as_str()).collect();
    let mut edges: Vec<SeamCallEdge> = Vec::new();
    for (ordinal, reference) in references.iter().enumerate() {
        for (seam_rid, seam, symbol) in
            imported_silent_seams(reference, &references[..ordinal], &import_names)
        {
            let caller_rid = imports
                .iter()
                .find(|(name, _)| *name == symbol)
                .map_or(0, |(_, caller)| *caller);
            edges.push(SeamCallEdge {
                caller_rid,
                caller: display_names
                    .get(caller_rid as usize)
                    .cloned()
                    .flatten()
                    .unwrap_or_else(|| alloc::format!("f{caller_rid}")),
                seam_rid,
                seam,
            });
        }
    }
    edges
}

/// Refuses a build that has any silent-seam call edge, naming the first edge and counting them all.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn refuse_silent_seam_edges(edges: &[SeamCallEdge]) -> Result<(), BuildError> {
    match edges.first() {
        Some(edge) => Err(BuildError::SilentSeamCallEdge {
            caller: edge.caller.clone(),
            seam: edge.seam.clone(),
            total: edges.len(),
        }),
        None => Ok(()),
    }
}

/// Refuse a library build if a method fails to lower or emit. Name the first method and count
/// all failures of that kind, checking CIL lowering first. A core library reports both lists
/// so programs that use other methods can still link.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn refuse_demoted_library_methods(
    assembly: &Assembly,
    report: &LibraryBuildReport,
) -> Result<(), BuildError> {
    if assembly.is_core_library() {
        return Ok(());
    }
    if let Some((_, method, reason)) = report.cil_fails.first() {
        return Err(BuildError::PlaceholderLibraryMethod {
            method: method.clone(),
            reason: reason.clone(),
            total: report.cil_fails.len(),
        });
    }
    match report.emit_stubs.first() {
        Some((_, method, reason)) => Err(BuildError::StubbedLibraryMethod {
            method: method.clone(),
            reason: reason.clone(),
            total: report.emit_stubs.len(),
        }),
        None => Ok(()),
    }
}

/// Every extern managed symbol `funcs` calls -- the [`Inst::PInvoke`] imports, deduplicated. The
/// input side of [`imported_silent_seams`].
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn pinvoke_imports(funcs: &[Function]) -> Vec<(alloc::string::String, u32)> {
    let mut imports: Vec<(alloc::string::String, u32)> = Vec::new();
    for (caller_rid, func) in funcs.iter().enumerate() {
        for block in &func.blocks {
            for (_, inst) in &block.insts {
                if let Inst::PInvoke { import, .. } = inst {
                    if !imports.iter().any(|(name, _)| name.as_str() == &**import) {
                        imports.push((alloc::string::String::from(&**import), caller_rid as u32));
                    }
                }
            }
        }
    }
    imports
}

/// The refusal for a method whose CIL body did not lower, naming it by row and by name.
fn lower_cil_error(assembly: &Assembly, rid: u32, error: cil::CilError) -> BuildError {
    let method = method_display_names(assembly, rid as usize + 1)
        .pop()
        .flatten()
        .unwrap_or_else(|| alloc::format!("method {rid}"));
    BuildError::LowerCil { rid, method, error }
}

/// `rid -> "Namespace.Type::Method"` for every METHOD_DEF row (None for a rid no method occupies
/// -- the rid-indexed layout keeps gaps as placeholder functions).
fn method_display_names(
    assembly: &Assembly,
    count: usize,
) -> Vec<Option<alloc::string::String>> {
    let mut names: Vec<Option<alloc::string::String>> = vec![None; count];
    for type_def in assembly.type_defs() {
        let Some(type_name) = assembly.type_full_name(type_def.token()) else {
            continue;
        };
        for method in type_def.methods() {
            let rid = method.rid() as usize;
            let method_name = method.name().unwrap_or("?");
            if let Some(slot) = names.get_mut(rid) {
                *slot = Some(alloc::format!("{type_name}::{method_name}"));
            }
        }
    }
    names
}

/// Whether another assembly names a LIBRARY method by its extern symbol -- the half of the export
/// rule that is about the method itself rather than about what this build synthesizes. `callable` is
/// whether it is a kind another assembly CALLS by name: a static method, a synthesized seam, or a
/// plain instance method with a body.
///
/// **A VIRTUAL METHOD QUALIFIES WHATEVER ITS ACCESSIBILITY.** A program that allocates the type lays
/// its own copy of the descriptor, and every slot of that copy names its implementation by this
/// symbol ([`crate::resolver`]'s `reference_explicit_entry` names an explicit interface
/// implementation that way). An explicit implementation is PRIVATE, so an accessibility test refused
/// exactly the slots that copy needs, and the program failed to link on the first one. Anything else
/// must cross the boundary by accessibility (II.23.1.10's low three bits): Family (4), FamORAssem (5)
/// or Public (6) -- FamANDAssem and below cannot.
///
/// **AN ASSEMBLY THAT NAMES A FRIEND LETS THAT FRIEND CALL ITS INTERNAL MEMBERS BY NAME.** With
/// `[assembly: InternalsVisibleTo]` (`friends`, II.22.10 rows on the manifest), Assembly (3) and
/// FamANDAssem (2) cross the boundary too: the friend's compiler bound the call, so its object names
/// the member, and an internal constructor or static left with an internal symbol had no definition
/// at link. `generated` excludes what the compiler named -- a member or type whose name begins with
/// `<`, a lambda's `<Next>b__5_0` in its `<>c` -- because the compiler chooses those names, the same
/// one can arise in another library, and a friend never calls one by name.
///
/// ONE PREDICATE FOR BOTH SIDES OF THE AUDIT: [`library_symbol_names`] exports by it, and
/// `imported_silent_seams` asks it which of a reference's seams a program can have linked against.
fn named_across_assemblies(
    method: &lamella_metadata::Method<'_>,
    callable: bool,
    friends: bool,
    generated: bool,
) -> bool {
    let lowest = if friends && !generated { 0x2 } else { 0x4 };
    method.is_virtual() || (callable && (lowest..=0x6).contains(&(method.flags() & 0x7)))
}

/// Whether a library's member is the compiler's own: its name, or its type's, begins with `<`.
fn compiler_generated(type_name: &str, method: &lamella_metadata::Method<'_>) -> bool {
    type_name.starts_with('<') || method.name().is_some_and(|name| name.starts_with('<'))
}

/// The per-function symbol names for [`build_library_object`]: a cross-assembly-ACCESSIBLE static
/// method takes its stable cross-assembly symbol (`extern_method_symbol`), so a program links its
/// extern call against it; an accessible VIRTUAL instance method likewise, so a program type
/// inheriting it fills the vtable slot with an extern entry the linker resolves here
/// (cross-assembly dispatch of a never-overridden base virtual, e.g. `System.Object.ToString.` or
/// a BSP driver's inherited `protected virtual Dispose(bool)`); every other method keeps `f<rid>`
/// (internal). Accessible = Public, Family, or FamORAssem -- a `protected`/`protected internal`
/// member is exactly what a DERIVED type in another assembly calls (`base.Dispose(disposing)`)
/// or inherits into its vtable, so exporting only Public left those slots undefined at link.
/// A virtual method is exported WHATEVER its accessibility, for the same reason one step further:
/// see [`named_across_assemblies`].
///
/// **UNGATED, BECAUSE A CROSS-ASSEMBLY MONOMORPHIZED BODY NEEDS IT UNDER EVERY CODE MODEL.** A
/// call out of such a body names the symbol the OWNER's object defines, and this is the one function
/// that decides what that is (`library_function_symbols` is its caller). It was gated with the two
/// object emitters that call it directly; a `#[cfg]` on a function reached from ungated code is not
/// a smaller build, it is a build that does not exist.
fn library_symbol_names<'a>(
    assembly: &'a Assembly<'a>,
    references: &[&'a Assembly<'a>],
    count: usize,
    prefix: &str,
) -> Vec<alloc::string::String> {
    let mut names: Vec<alloc::string::String> =
        (0..count).map(|i| alloc::format!("{prefix}f{i}")).collect();
    let friends = !assembly.friend_assemblies().is_empty();
    for type_def in assembly.type_defs() {
        let Some(type_name) = type_def.name() else {
            continue;
        };
        let mut declaring: Option<alloc::string::String> = None;
        for method in type_def.methods() {
            let rid = method.rid() as usize;
            if rid >= names.len() {
                continue;
            }
            let token = Token::new(table::METHOD_DEF, method.rid());
            let runtime_provided = assembly.is_runtime_provided(token);
            let is_synth_seam = runtime_provided
                && matches!(
                    synthesized_seam_body(
                        assembly,
                        references,
                        &type_name,
                        &method,
                        &method.signature(),
                        SeamTarget::Library,
                    ),
                    SeamEmission::Synthesized(_)
                );
            let is_plain_instance = !method.is_static()
                && !method.is_virtual()
                && !runtime_provided
                && method.body().is_some();
            if named_across_assemblies(
                &method,
                method.is_static() || is_synth_seam || is_plain_instance,
                friends,
                compiler_generated(type_name.name, &method),
            ) {
                if let (Some(method_name), Some(sig)) =
                    (method.name(), crate::resolver::decodable_signature(&method))
                {
                    let declaring =
                        declaring.get_or_insert_with(|| crate::resolver::symbol_type_name(assembly, type_def.token()));
                    names[rid] =
                        crate::resolver::method_symbol(declaring, assembly, method_name, &sig.parameters, &sig.return_type);
                }
            }
        }
    }
    let mut counts: alloc::collections::BTreeMap<alloc::string::String, u32> =
        alloc::collections::BTreeMap::new();
    for name in &names {
        *counts.entry(name.clone()).or_insert(0) += 1;
    }
    for (rid, name) in names.iter_mut().enumerate() {
        if counts.get(name.as_str()).copied().unwrap_or(0) > 1 {
            *name = alloc::format!("{prefix}f{rid}");
        }
    }
    names
}

/// The per-function symbol names for [`build_object`]: `f{rid}` by default (`f0` = the startup), but a
/// method marked `[UnmanagedCallersOnly]` takes its OWN method name instead. That makes it a global symbol
/// the linker resolves a `CallNative` against -- so a managed method can back a native seam: a C#
/// `lamella_gc_alloc` the AOT's own `new` then calls (the 100%-C# allocator/GC, no native stub).
#[cfg(feature = "arm32")]
fn object_symbol_names(assembly: &Assembly, count: usize) -> Vec<alloc::string::String> {
    let mut names: Vec<alloc::string::String> =
        (0..count).map(|i| alloc::format!("f{i}")).collect();
    let exports = assembly.unmanaged_callers_only();
    if !exports.is_empty() {
        for type_def in assembly.type_defs() {
            for method in type_def.methods() {
                let rid = method.rid();
                let Some(entry_point) = exports.get(&rid) else {
                    continue;
                };
                if (rid as usize) < names.len() {
                    if let Some(name) = entry_point.as_deref().or_else(|| method.name()) {
                        names[rid as usize] = name.into();
                    }
                }
            }
        }
    }
    names
}

/// Gives a library's monomorphized bodies the names that another build finds them by
/// ([`instantiated_body_symbol`](crate::resolver::instantiated_body_symbol)), in place of `L<hash>.f<index>`,
/// which says nothing outside this build. A program's class below the library's `class Ints : Case<int>` has
/// the library's bodies of `Case<int>` in its tables.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn name_instantiated_bodies(
    plan: &crate::generics::MonoPlan,
    prefix: &str,
    names: &mut [alloc::string::String],
) {
    for body in plan.bodies().iter().filter(|body| !body.declaration_only) {
        if let Some(name) = names.get_mut(body.index as usize) {
            *name = crate::resolver::instantiated_body_symbol(prefix, &body.instantiation, &body.name, body.rid);
        }
    }
}

/// Renames a LIBRARY's initialization thunks from the internal `L<hash>.f<index>` the symbol tables
/// default to, to the exported `L<hash>.init<type_row>` a linking program's trigger sites call.
///
/// **THE NAME IS THE INTERFACE, AND IT IS DERIVED FROM METADATA ON BOTH SIDES.** A program never
/// sees this library's function table, so an index-derived name would be a fact only one side holds;
/// `type_init_thunk_symbol` computes the same string from the content hash and the `TypeDef` row,
/// which both sides have. `thunks` supplies only WHICH SLOT to write into, and it comes from the one
/// place those indices are assigned rather than from a second derivation of `thunk_base`.
///
/// A slot past the end of `names` is skipped rather than panicking: `names` is sized from the same
/// `funcs.len()` the thunks were allocated within, so that cannot happen -- and if the two ever
/// disagreed, the thunk would simply keep its internal name and a linking program would fail to
/// resolve the symbol, which is loud.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn name_type_init_thunks(
    assembly: &Assembly,
    thunks: &[(u32, u32)],
    names: &mut [alloc::string::String],
) {
    for (type_row, index) in thunks {
        let Some(symbol) = crate::resolver::type_init_thunk_symbol(assembly, *type_row) else {
            continue;
        };
        if let Some(slot) = names.get_mut(*index as usize) {
            *slot = symbol;
        }
    }
}

/// The function index of each generic instantiation's initialization thunk, as `(canonical
/// instantiation spelling, index)`, numbered up from `base` in the order
/// [`crate::resolver::generic_type_init_types`] lists them -- assigned once, where the band is laid
/// out, and handed to the resolver and to the emission alike.
fn generic_type_init_indices(
    generic_inits: &[(alloc::string::String, u32, u16, u32)],
    base: usize,
) -> Vec<(alloc::string::String, u32)> {
    generic_inits
        .iter()
        .enumerate()
        .map(|(i, (name, ..))| (name.clone(), (base + i) as u32))
        .collect()
}

/// The MethodDef row of a static `Main` (the run-once widget entry), if the assembly has one.
fn find_main(assembly: &Assembly) -> Option<u32> {
    let token = assembly.image().entry_point_token();
    let rid = token & 0x00ff_ffff;
    if u8::try_from(token >> 24) == Ok(table::METHOD_DEF) && rid != 0 {
        return Some(rid);
    }
    for type_def in assembly.type_defs() {
        for method in type_def.methods() {
            if method.is_static() && method.name() == Some("Main") {
                return Some(method.rid());
            }
        }
    }
    None
}

/// Whether the CLI entry point selected for this assembly has a void return type.
pub fn entry_returns_void(assembly: &Assembly) -> bool {
    let Some(rid) = find_main(assembly) else {
        return false;
    };
    for type_def in assembly.type_defs() {
        for method in type_def.methods() {
            if method.rid() == rid {
                return method
                    .signature()
                    .is_none_or(|sig| matches!(sig.return_type, SigType::Void));
            }
        }
    }
    false
}

/// Every type initializer (`.cctor`) in the assembly, by `MethodDef` rid, in metadata order. The
/// startup runs these before `Main` so static field initializers (`static int X = 5;`) take effect.
///
/// Asked of [`crate::resolver::type_init_cctor`], the predicate the triggers are decided by, so an
/// open generic definition's `.cctor` is in neither list: it runs once per instantiation, through
/// that instantiation's own thunk.
fn find_cctors(assembly: &Assembly) -> Vec<u32> {
    assembly
        .type_defs()
        .filter_map(|type_def| crate::resolver::type_init_cctor(assembly, &type_def))
        .collect()
}

/// The type initializers the STARTUP still runs -- [`find_cctors`] minus the ones a trigger owns.
///
/// **THIS IS THE EMPTY SET FOR ANY ASSEMBLY WHOSE INITIALIZERS CAN ALL BE TRIGGERED.** A relaxed
/// type belongs to its trigger rather than to the chain, and the difference is not only about
/// observable order: a `.cctor` in the chain is a direct call from `f0`, and `f0` is where the
/// reachability walk starts, so chaining a relaxed initializer roots everything it touches. See
/// [`crate::resolver::type_init_cctor`] for the measurement and for why the precise trigger set is
/// a conformant home for a relaxed initializer.
///
/// A `.cctor` a trigger owns must NOT also be run here: the observable order would be eager again
/// and every check would find the flag already set, which is the trigger defeated rather than added.
///
/// **THE SUBTRACTION IS THE WHOLE CHANGE IN BEHAVIOR, AND IT IS ONLY SAFE BECAUSE THE TRIGGER
/// EXISTS.** Removing a `.cctor` from this list without a site that calls it does not make the tier
/// lazy, it makes the initializer never run: `static-init-corlib` answers 2 instead of 42 that way,
/// a wrong answer rather than a smaller image.
fn startup_cctors<'x>(assembly: &'x Assembly<'x>, references: &[&'x Assembly<'x>]) -> Vec<u32> {
    let type_inits = crate::resolver::type_init_types(assembly, references);
    find_cctors(assembly)
        .into_iter()
        .filter(|rid| !type_inits.iter().any(|(_, cctor, _)| cctor == rid))
        .collect()
}

/// [`startup_cctors`] across the assembly boundary: the type initializers of a REFERENCED assembly
/// that a linking program's startup still chains, by rid in that reference.
///
/// Same subtraction, decided by the same rule -- but it asks [`crate::resolver::cross_assembly_type_init`]
/// rather than [`crate::resolver::type_init_types`], because across the boundary "owns an
/// initializer" is not sufficient on its own: the thunk must also be NAMEABLE. A reference with no
/// file bytes has no content hash and therefore no `L<hash>.init<row>` symbol for a site here to
/// call, and for such a type this keeps the `.cctor` in the chain and the trigger sites emit
/// nothing. Eager, which is a conformance deviation this tier already carried, rather than never --
/// which would be a wrong answer.
///
/// **`beforefieldinit` MARKS A TYPE WHOSE INITIALIZATION NEED NOT BE PRECISELY TIMED. IT IS A
/// RELAXATION, NOT AN INSTRUCTION TO INITIALIZE EAGERLY.** Read the other way round, every relaxed
/// `.cctor` in a referenced assembly joins the startup chain, where it is a direct call from `f0`
/// and therefore a reachability root -- which in corlib reaches `DateTimeFormatInfo`,
/// `Double.ToString`, `flt2dec` and the Unicode tables from a program that touches none of them.
///
/// **DROPPING ONE THAT HAS NO TRIGGER IS THE SILENT FAILURE, AND IT IS WHY THIS IS NOT
/// `find_cctors` MINUS [`crate::resolver::type_init_types`].** The image still links and still
/// boots; the type just answers from zeroed storage. `static-init-corlib` scores exactly that shape
/// as 2 instead of 42, `static-init-reference` scores it for a type that demands precise timing, and
/// `verify-aot-cctor-reach` scores it for a RELAXED type reached without being named -- which is the
/// case a filter written over this list, rather than over the predicate, gets wrong.
fn reference_startup_cctors(assembly: &Assembly) -> Vec<u32> {
    let triggered: Vec<u32> = assembly
        .type_defs()
        .filter_map(|type_def| {
            crate::resolver::cross_assembly_type_init(assembly, &type_def).map(|(cctor, _)| cctor)
        })
        .collect();
    find_cctors(assembly)
        .into_iter()
        .filter(|rid| !triggered.contains(rid))
        .collect()
}

/// The MIR type the AOT lowers a metadata signature type as.
///
/// **TOTAL EXCEPT FOR ONE SHAPE, AND THE ASYMMETRY IS THE POINT.** Every signature this function
/// does not name still falls to `int32` -- widening that would trade a known silent wrong answer for
/// an unknown loud one. The one case that refuses is the one measured to miscompile: an
/// instantiation of a VALUE type, whose MIR type needs a size and a trace map this tier does not
/// have. See [`BuildError::ValueTypeInstantiationSlot`].
///
/// **AND WHAT THE FALLBACK ACTUALLY COVERS IS KNOWN RATHER THAN SUSPECTED.** Four shapes could
/// reach it -- `void`, an open type's `!n`, a generic method's `!!n`, and a function pointer -- and
/// only the third ever did. A `void` return is tested before the call; an open TYPE's body is
/// skipped before lowering, and so is a generic METHOD's, which is what closed the one live case; and
/// a function pointer cannot arrive at all, because `ELEMENT_TYPE_FNPTR` has no decode arm and is a
/// loud `BadElementType` in the signature reader long before this.
///
/// **THIS IS THE HALF THE IMAGE COMES FROM.** `resolver::slot_types` types what a diagnostic
/// reads. The two are twins, they already carried comments saying so, and a refusal landed in that
/// one alone left every image byte-identical while the MIR dump reported it working. They now
/// key on ONE predicate (`generics::is_value_type_instantiation`) rather than on two arms written
/// out separately, which is the only version of "stay in step" a compiler can enforce.
fn mir_type<'x>(
    sig: &SigType,
    assembly: &'x Assembly<'x>,
    argument_world: Option<&'x Assembly<'x>>,
    references: &[&'x Assembly<'x>],
) -> Result<MirType, BuildError> {
    if crate::generics::is_value_type_instantiation(sig) {
        return crate::resolver::instantiated_value_type_slot(
            sig,
            assembly,
            references,
            &TargetLayout::ilp32(),
        )
        .ok_or_else(|| BuildError::ValueTypeInstantiationSlot {
            instantiation: crate::generics::spell_sig(assembly, sig).unwrap_or_else(|| {
                alloc::string::String::from("an unnameable value-type instantiation")
            }),
        });
    }
    Ok(match sig {
        SigType::I8 | SigType::U8 => MirType::I64,
        SigType::R4 => MirType::F32,
        SigType::R8 => MirType::F64,
        SigType::String
        | SigType::Object
        | SigType::Class(_)
        | SigType::SzArray(_)
        | SigType::Array { .. } => MirType::ObjectRef,
        SigType::GenericInst { definition, .. } if matches!(**definition, SigType::Class(_)) => {
            MirType::ObjectRef
        }
        SigType::Pointer(_) => MirType::NativeInt,
        SigType::ByRef(_) => MirType::ManagedPtr,
        SigType::IntPtr | SigType::UIntPtr => MirType::NativeInt,
        SigType::ValueType(token) => {
            if let Some(underlying) =
                crate::resolver::enum_underlying(assembly, *token, references, &TargetLayout::ilp32())
            {
                underlying
            } else {
                let layout = crate::resolver::value_type_layout_across(
                    assembly,
                    argument_world,
                    *token,
                    references,
                    &TargetLayout::ilp32(),
                );
                let size = layout.as_ref().map_or(0, |layout| layout.size);
                let align = layout.as_ref().map_or(1, |layout| layout.alignment);
                let refs = match layout.as_ref() {
                    Some(layout) => crate::resolver::ref_words_of(&layout.reference_offsets)
                        .ok_or_else(|| BuildError::ValueTypeTraceMap {
                            type_name: crate::generics::spell_sig(assembly, sig)
                                .unwrap_or_else(|| alloc::format!("{:#x}", token.0)),
                            size,
                        })?,
                    None => lamella_ir::RefWords::NONE,
                };
                MirType::ValueType {
                    handle: crate::resolver::qualified_handle_across(
                        assembly,
                        crate::resolver::marked_handle_token(*token, argument_world),
                        references,
                    ),
                    size,
                    refs,
                    align,
                }
            }
        }
        _ => MirType::I32,
    })
}

/// A single `Unreachable` block traps on entry to the method. The linker can discard it
/// along with any other method that the program never reaches.
fn deferred_trap_body() -> Function {
    Function {
        params: Vec::new(),
        ret: None,
        value_types: Vec::new(),
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: Vec::new(),
            insts: Vec::new(),
            terminator: Some(Terminator::Unreachable),
        }],
    }
}

/// A void no-op placeholder for a method that does not lower (never called by lowered code).
fn stub() -> Function {
    Function {
        params: Vec::new(),
        ret: None,
        value_types: Vec::new(),
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: Vec::new(),
            insts: Vec::new(),
            terminator: Some(Terminator::Return(None)),
        }],
    }
}

/// The flag starts at zero. Mark it before calling the initializer so
/// recursive access sees the state assigned so far. If the call fails,
/// later accesses must raise the failure without running the initializer
/// again (ECMA-335 1st ed II.9.5.3.1, Type Initialization Guarantees).
/// While the initializer of a linked program runs, the flag holds the
/// address of a word on the stack of the thread that runs it.
const TYPE_INIT_RAN: i64 = 1;
const TYPE_INIT_POISONED: i64 = 2;
const FAILED_INITIALIZER: &str = "__lamella_failed_initializer";
/// Takes the address of the flag of a class whose initializer runs. The
/// thread that runs it goes on at once and sees the class as it is. Any
/// other thread waits for the end, except where that would be a deadlock
/// between initializers (ECMA-335 6th ed II.10.5.3.3, Races and deadlocks).
/// The program's own function is right for a single thread. The linker
/// puts the scheduler's in its place in an image with more than one.
const RUNNING_INITIALIZER: &str = "__lamella_running_initializer";

/// The wrapper names the declaring type, including the arity of a generic
/// definition. Each closed type has a separate flag for that same name.
fn type_init_thunk(
    resolver: &MetadataResolver<'_>,
    owner: StaticOwner,
    flag_offset: u32,
    cctor: u32,
) -> Result<Function, BuildError> {
    if !cil::CallResolver::carries_exception_objects(resolver) {
        return Ok(type_init_thunk_body(owner, flag_offset, cctor, None));
    }
    let (assembly, rid) = match owner {
        StaticOwner::Own => (resolver.assembly(), cctor),
        StaticOwner::Constructed(_) => {
            let body = resolver.monomorphized().bodies().iter()
                .find(|body| body.index == cctor).ok_or(BuildError::Parse)?;
            let declaring = match body.owner {
                crate::generics::BodyOwner::Own => resolver.assembly(),
                crate::generics::BodyOwner::Reference(n) =>
                    *resolver.references().get(usize::from(n)).ok_or(BuildError::Parse)?,
            };
            (declaring, body.rid)
        }
        StaticOwner::Reference(_) => return Err(BuildError::Parse),
    };
    let ty = assembly.method_def_owner(Token::new(table::METHOD_DEF, rid)).ok_or(BuildError::Parse)?;
    let name = crate::resolver::joined_full_name(&ty.name().ok_or(BuildError::Parse)?);
    // Only a constructor with handlers or calls can start a search
    // before returning to this thunk. A direct throw just sets the tag.
    use lamella_cil::Opcode;
    let isolate = cil::CallResolver::exception_tests(resolver).is_some()
        && assembly.method(rid).and_then(|m| m.body()).is_some_and(|body| {
            !body.handlers.is_empty() || body.code.iter().any(|i| {
                matches!(i.opcode, Opcode::Newobj | Opcode::Call | Opcode::Callvirt | Opcode::Calli)
            })
        });
    Ok(type_init_thunk_body(owner, flag_offset, cctor, Some((&name, isolate))))
}

/// Native callers pass the address of the flag and the name to a shared
/// function, which waits for another thread's initializer and raises a
/// failure. A flat image has a single thread and publishes only the tag.
/// In both, the thread that runs the initializer goes on when it meets the
/// class again.
fn type_init_thunk_body(
    owner: StaticOwner,
    flag_offset: u32,
    cctor: u32,
    native: Option<(&str, bool)>,
) -> Function {
    let (mut mb, _) = MirBuilder::new(&[]);
    let run = mb.block();
    let poison = mb.block();
    let already = mb.block();
    let raise = native.is_none().then(|| mb.block());
    let done = mb.block();

    let flag = mb.emit(MirType::I32, Inst::StaticLoad { owner, offset: flag_offset });
    let ran = mb.emit(MirType::I32, Inst::ConstInt { ty: MirType::I32, value: TYPE_INIT_RAN });
    let flat = raise.map(|raise| {
        let poisoned = mb.emit(
            MirType::I32,
            Inst::ConstInt { ty: MirType::I32, value: TYPE_INIT_POISONED },
        );
        let tag = cil::ImplicitFault::INITIALIZER.tag();
        let exception =
            mb.emit(MirType::I32, Inst::ConstInt { ty: MirType::I32, value: i64::from(tag) });
        (raise, poisoned, exception)
    });
    mb.branch(flag, already, run);

    mb.at(run);
    let running = if native.is_some() { mb.frame_address() } else { ran };
    mb.side(Inst::StaticStore { owner, offset: flag_offset, value: running });
    mb.with_saved_exception(poison, |mb| {
        let call = Inst::Call { callee: cctor, args: Vec::new() };
        let result = if native.is_some_and(|(_, isolate)| isolate) {
            cil::filters::isolated_call(call, &mut mb.value_types, &mut mb.blocks[mb.cur].insts)
        } else {
            mb.emit(MirType::I32, call)
        };
        // The initializer has ended. The shared function marks a failure
        // before any other thread can run.
        if native.is_some() {
            let ended = mb.emit(MirType::I32, Inst::ConstInt { ty: MirType::I32, value: TYPE_INIT_RAN });
            mb.side(Inst::StaticStore { owner, offset: flag_offset, value: ended });
        }
        result
    });
    mb.jump(done, Vec::new());

    if let Some((raise, poisoned, exception)) = flat {
        mb.at(poison);
        mb.side(Inst::StaticStore { owner, offset: flag_offset, value: poisoned });
        mb.publish_exception(exception, None);
        mb.jump(done, Vec::new());

        mb.at(already);
        let failed = mb.emit(MirType::I32, Inst::Compare { op: CmpOp::Eq, lhs: flag, rhs: poisoned });
        mb.branch(failed, raise, done);

        mb.at(raise);
        mb.publish_exception(exception, None);
        mb.jump(done, Vec::new());
    } else if let Some((name, _)) = native {
        mb.at(poison);
        let key = mb.emit(MirType::ManagedPtr, Inst::StaticAddr { owner, offset: flag_offset });
        let name = mb.emit(MirType::ObjectRef, Inst::StringLiteral { utf16: name.encode_utf16().collect() });
        mb.side(Inst::PInvoke { import: FAILED_INITIALIZER.into(), args: vec![key, name] });
        mb.jump(done, Vec::new());

        mb.at(already);
        let failed = mb.emit(MirType::I32, Inst::Compare { op: CmpOp::Ne, lhs: flag, rhs: ran });
        mb.branch(failed, poison, done);
    }

    mb.at(done);
    mb.ret_void();
    mb.finish(None)
}

/// The program startup at index 0 (exported as `main`): runs each type initializer (`.cctor`) for
/// its side effects, then `return entry()`. With no `.cctor`s this is just `return entry()` -- the
/// plain trampoline.
///
/// **THE CHAIN IS NOW THE RESIDUE, NOT THE MECHANISM.** Every initializer a trigger can reach is
/// taken out of it ([`startup_cctors`], [`reference_startup_cctors`]), so what arrives here is only
/// what nothing could trigger -- today, a reference with no file bytes to hash and therefore no
/// thunk symbol to call. Eager for those, which is early rather than wrong.
///
/// **A CONFORMANT CHOICE AT THE SEMANTIC LAYER IS A ROOT SET AT THE LINK LAYER, AND NOTHING
/// CONNECTS THE TWO.** Running a relaxed initializer before `Main` is permitted (ECMA-335 I.8.9.5),
/// so a chain carrying every one of them is correct and costs nothing observable. It is not free:
/// a `.cctor` named here is a direct call from `f0`, and `f0` is the root of the reachability walk,
/// so whatever the chain names, the image keeps. Keep the chain to what nothing can trigger.
fn startup(
    init: Option<u32>,
    cctors: &[u32],
    entry_init: Option<cil::TypeInitThunk>,
    entry_rid: u32,
    argument: EntryArgument,
    void_status: Option<Inst>,
) -> Function {
    startup_with_references(init, &[], cctors, entry_init, entry_rid, argument, void_status)
}

/// Reads the process status after a void entry point (ECMA-335 6th ed IV.5.3,
/// `Environment.ExitCode`). A corlib without the property leaves the status at its initial value
/// of zero. An integer entry point supplies its own result (ECMA-334 2nd ed 10.2).
fn void_exit_status(assembly: &Assembly, references: &[&Assembly], entry: u32) -> Option<Inst> {
    if assembly.method(entry)?.signature()?.return_type != SigType::Void {
        return None;
    }
    let core = references.first().copied().unwrap_or(assembly);
    let getter = core.find_type("System", "Object")
        .and_then(|_| core.find_type("System", "Environment"))
        .and_then(|ty| ty.methods().find(|m| {
            m.name() == Some("get_ExitCode") && m.is_static() && m.signature()
                .is_some_and(|s| s.parameters.is_empty() && s.return_type == SigType::I4)
        }));
    Some(match getter {
        Some(method) if core::ptr::eq(core, assembly) => Inst::Call { callee: method.rid(), args: Vec::new() },
        Some(_) => Inst::PInvoke {
            import: crate::resolver::extern_method_symbol(
                "System", "Environment", "get_ExitCode", &[], &SigType::I4, &|_| None,
            ).into(),
            args: Vec::new(),
        },
        None => Inst::ConstInt { ty: MirType::I32, value: 0 },
    })
}

/// An entry point accepts no parameter or a vector of host arguments in order
/// (ECMA-335 6th ed II.15.4.1.2).
enum EntryArgument {
    None,
    /// A release entry point that never reads its parameter can omit the allocation.
    Null,
    Array { element: cil::ArrayElement, count: u32 },
}

/// Selects the entry argument using the signature, the method body and the build kind.
/// A board without a command line supplies a new zero-length string array, since the array is
/// never null (ECMA-334 2nd ed 10.1).
///
/// A debug build supplies the array even when only a debugger can observe it. A release
/// build can elide an unread parameter and omit its debug location. A build without a
/// string type refuses an entry point that reads the array.
fn entry_argument<'x>(
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
    entry_rid: u32,
    kind: BuildKind,
    count: u32,
) -> Result<EntryArgument, BuildError> {
    let Some(method) = assembly.method(entry_rid) else {
        return Ok(EntryArgument::None);
    };
    if method
        .signature()
        .is_none_or(|signature| signature.parameters.is_empty())
    {
        return Ok(EntryArgument::None);
    }
    let names_args = method
        .body()
        .is_none_or(|body| cil::names_argument(&body.code, 0));
    if !names_args && kind == BuildKind::Release {
        return Ok(EntryArgument::Null);
    }
    match MetadataResolver::new(assembly)
        .with_references(references)
        .string_array_element()
    {
        Some(element) => Ok(EntryArgument::Array { element, count }),
        None if names_args => Err(BuildError::EntryArgumentUnavailable),
        None => Ok(EntryArgument::Null),
    }
}

/// Whether `argument` leaves the entry point's `args` holding a null the program never asked for,
/// which its debug information must not describe as `args`' value.
fn entry_args_withheld(argument: &EntryArgument) -> bool {
    matches!(argument, EntryArgument::Null)
}

/// As [`startup`], but also chaining REFERENCE-assembly `.cctor`s (as extern `PInvoke` calls to
/// the library object's internal `L<hash>.f<rid>` symbols). ORDER:
/// board-init hook, then REFERENCE cctors, then the program's own, then the entry. Reference-FIRST
/// is the dependency direction: a program `.cctor` may call referenced-assembly surface that reads
/// referenced statics (`new AutoResetEvent(false)` reaches `WaitHandle.coordinator`), while a
/// reference `.cctor` cannot name program state at all -- corlib does not know the program. Each
/// call before the entry is void (its result is a dead placeholder).
///
/// `entry_init` is the thunk of the entry's own class, for a class whose initializer is precisely
/// timed: this call is the first invocation of a static method of that class (ECMA-335 6th ed
/// I.8.9.5), and no other site asks for it. If it throws, the entry does not run, and the startup
/// returns with the exception in flight, as it does when the entry throws.
///
/// The entry is given `argument`, made after the last initializer has run and immediately before
/// the call, so no initializer's allocation finds it live.
fn startup_with_references(
    init: Option<u32>,
    reference_cctors: &[alloc::string::String],
    cctors: &[u32],
    entry_init: Option<cil::TypeInitThunk>,
    entry_rid: u32,
    argument: EntryArgument,
    void_status: Option<Inst>,
) -> Function {
    let (mut mb, _) = MirBuilder::new(&[]);
    for callee in init.into_iter() {
        mb.emit(
            MirType::I32,
            Inst::Call {
                callee,
                args: Vec::new(),
            },
        );
    }
    for import in reference_cctors {
        mb.emit(
            MirType::I32,
            Inst::PInvoke {
                import: import.as_str().into(),
                args: Vec::new(),
            },
        );
    }
    for &callee in cctors {
        mb.emit(
            MirType::I32,
            Inst::Call {
                callee,
                args: Vec::new(),
            },
        );
    }
    let failed = entry_init.map(|init| {
        let failed = mb.block();
        let enter = mb.block();
        mb.side(init.into_call());
        let exception = mb.load_own_static(MirType::I32, cil::G_EXCEPTION_TAG_OFFSET);
        mb.branch(exception, failed, enter);
        mb.at(enter);
        failed
    });
    let args = match argument {
        EntryArgument::None => Vec::new(),
        EntryArgument::Null => {
            let zero = mb.emit(
                MirType::I32,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: 0,
                },
            );
            vec![mb.emit(
                MirType::ObjectRef,
                Inst::Convert {
                    value: zero,
                    kind: ConvKind::IntToRef,
                },
            )]
        }
        EntryArgument::Array { element, count } => {
            let length = mb.emit(MirType::I32, Inst::ConstInt {
                ty: MirType::I32, value: i64::from(count),
            });
            let array = mb.emit(MirType::ObjectRef, Inst::AllocArray {
                handle: element.handle,
                element: element.element,
                length,
                element_size: element.element_size,
                element_kind: element.element_kind,
                element_cast_class: element.element_cast_class,
            });
            if count != 0 {
                let string = element.element.expect("resolved string array element");
                entry_arguments::fill(&mut mb, array, length, string);
            }
            vec![array]
        }
    };
    let result = mb.emit(
        MirType::I32,
        Inst::Call {
            callee: entry_rid,
            args,
        },
    );
    let result = void_status.map_or(result, |status| mb.emit(MirType::I32, status));
    mb.ret(result);
    if let Some(failed) = failed {
        mb.at(failed);
        let status = mb.emit(MirType::I32, Inst::ConstInt { ty: MirType::I32, value: 0 });
        mb.ret(status);
    }
    mb.finish(Some(MirType::I32))
}

/// The `MethodDef` rid of the method this assembly exports under native-seam name `export` (its
/// `[UnmanagedCallersOnly]` EntryPoint, or its own name), if any -- e.g. `lamella_time_init`, which the
/// startup chains in ahead of the `.cctor`s.
fn find_native_export(assembly: &Assembly, export: &str) -> Option<u32> {
    let marked = assembly.unmanaged_callers_only();
    if marked.is_empty() {
        return None;
    }
    for type_def in assembly.type_defs() {
        for method in type_def.methods() {
            let rid = method.rid();
            if let Some(entry_point) = marked.get(&rid) {
                if entry_point.as_deref().or_else(|| method.name()) == Some(export) {
                    return Some(rid);
                }
            }
        }
    }
    None
}

/// The string constructor allocates its result once the count is known
/// (ECMA-335 III.4.21). Check the signed value before computing the byte size.
fn repeat_string_body(library: Option<&Assembly<'_>>) -> Option<Function> {
    let (mut mb, args) = MirBuilder::new(&[MirType::I32, MirType::I32]);
    let zero = mb.emit(MirType::I32, cil::zero_inst(MirType::I32));
    let negative = mb.emit(MirType::I32, Inst::Compare {
        op: CmpOp::SignedLt, lhs: args[1], rhs: zero,
    });
    let allocate = mb.block();
    mb.branch(negative, mb.blocks.len(), allocate);
    mb.at(allocate);
    let text = mb.emit(MirType::ObjectRef, Inst::PInvoke {
        import: "lamella_string_repeat".into(), args,
    });
    mb.ret(text);
    with_out_of_range_block(mb.finish(Some(MirType::ObjectRef)), library, StringRange::Count)
}

/// The failing operation determines the parameter and its index in the entry block.
enum StringRange {
    Count,
    Substring {
        negative_start: ValueId,
        past_end: ValueId,
        negative_length: Option<ValueId>,
    },
}

/// Append the failure block. A native handler can retain the exception,
/// including its parameter name and the boxed value of a negative argument.
fn with_out_of_range_block(
    body: Function,
    library: Option<&Assembly<'_>>,
    range: StringRange,
) -> Option<Function> {
    let mut mb = MirBuilder {
        cur: body.blocks.len(),
        n_params: body.params.len(),
        blocks: body.blocks,
        value_types: body.value_types,
    };
    let failure = mb.block();
    mb.at(failure);
    let tag = lamella_metadata::exception_tag_for_name("System", "ArgumentOutOfRangeException");
    let object = MirType::ObjectRef;
    if let Some(core) = library {
        let failed = mb.block();
        let instance = string_range_exception(&mut mb, core, range, failed)?;
        let tag = mb.emit(MirType::I32, Inst::ConstInt { ty: MirType::I32, value: i64::from(tag) });
        mb.publish_exception(tag, Some(instance));
        mb.jump(failed, Vec::new());
        mb.at(failed);
    } else {
        cil::emit_exception_tag(tag, &mut mb.value_types, &mut mb.blocks[failure].insts);
    }
    let null = mb.emit(object, cil::zero_inst(object));
    mb.ret(null);
    Some(mb.finish(Some(object)))
}

/// Report an invalid start before checking the length. An argument past the
/// end has no ActualValue. A negative argument supplies an Int32 and its
/// decimal spelling. The managed getter appends the parameter and value.
fn string_range_exception(
    mb: &mut MirBuilder,
    core: &Assembly<'_>,
    range: StringRange,
    failed: usize,
) -> Option<ValueId> {
    use cil::CallResolver;
    use lamella_cil::Operand;
    let resolver = MetadataResolver::new(core);
    let ty = core.find_type("System", "ArgumentOutOfRangeException")?;
    let exception = resolver.catch_binding_layout(&Operand::Token(ty.token()))?;
    let int = core.find_type("System", "Int32")?;
    let boxed = resolver.boxed_layout(&Operand::Token(int.token()))?;
    let ctor = ty.methods().find(|m| {
        m.name() == Some(".ctor") && m.signature().is_some_and(|s| {
            s.has_this && s.return_type == SigType::Void
                && s.parameters == [SigType::String, SigType::Object, SigType::String]
        })
    })?;
    let object = MirType::ObjectRef;
    let literal = |mb: &mut MirBuilder, s: &str| {
        mb.emit(object, Inst::StringLiteral { utf16: s.encode_utf16().collect() })
    };
    let format = mb.block();
    let construct = mb.block();
    let error = |mb: &mut MirBuilder, arg: usize, negative, name: &str, message| {
        let parameter = literal(mb, name);
        let below = mb.block();
        let above = mb.block();
        mb.branch(negative, below, above);
        mb.at(below);
        let prefix = literal(mb, &alloc::format!("{name} ('"));
        mb.jump(format, vec![parameter, mb.blocks[0].params[arg], prefix]);
        mb.at(above);
        let text = literal(mb, message);
        let null = mb.emit(object, cil::zero_inst(object));
        mb.jump(construct, vec![parameter, null, text]);
    };
    match range {
        StringRange::Count => {
            let parameter = literal(mb, "count");
            let prefix = literal(mb, "count ('");
            mb.jump(format, vec![parameter, mb.blocks[0].params[1], prefix]);
        }
        StringRange::Substring { negative_start, past_end, negative_length } => {
            if let Some(negative) = negative_length {
                let bad_start = mb.emit(MirType::I32, Inst::Binary {
                    op: BinOp::Or, lhs: negative_start, rhs: past_end,
                });
                let index = mb.block();
                let length = mb.block();
                mb.branch(bad_start, index, length);
                mb.at(length);
                error(mb, 2, negative, "length", "Index and length must refer to a location within the string.");
                mb.at(index);
            }
            error(mb, 1, negative_start, "startIndex", "startIndex cannot be larger than length of string.");
        }
    }

    let values = mb.enter(format, &[object, MirType::I32, object]);
    // Each string operation can allocate. Preserve a failure from the
    // operation itself before attempting the next allocation.
    let checked = |mb: &mut MirBuilder, inst| {
        let value = mb.emit(object, inst);
        let tag = mb.load_own_static(MirType::I32, cil::G_EXCEPTION_TAG_OFFSET);
        let next = mb.block();
        mb.branch(tag, failed, next);
        mb.at(next);
        value
    };
    let number = checked(mb, Inst::IntToString { value: values[1] });
    let prefix = checked(mb, Inst::StringConcat { lhs: values[2], rhs: number });
    let suffix = literal(mb, "') must be a non-negative value.");
    let text = checked(mb, Inst::StringConcat { lhs: prefix, rhs: suffix });
    let actual = mb.emit(object, Inst::Alloc {
        handle: boxed.handle, payload_size: boxed.size, ref_offsets: boxed.reference_offsets.into_boxed_slice(),
    });
    mb.side(Inst::FieldStore { base: actual, offset: 0, value: values[1] });
    mb.jump(construct, vec![values[0], actual, text]);

    let fields = mb.enter(construct, &[object, object, object]);
    let instance = mb.emit(object, Inst::Alloc {
        handle: exception.handle, payload_size: exception.size,
        ref_offsets: exception.reference_offsets.into_boxed_slice(),
    });
    mb.call_preserving_exception(Inst::Call {
        callee: ctor.rid(), args: vec![instance, fields[0], fields[1], fields[2]],
    }, failed);
    Some(instance)
}

/// A synthesized MIR body for a `[RuntimeProvided]` `System.String` / `System.Array` reader, over the
/// AOT `[len: u32][data ...]` layout both share (an ObjectRef points at the `len` word). `get_Length`
/// loads the len word at `this + 0` -- for `String` the unit count, for `Array` the element count.
/// `Array.get_Length` MATTERS because lcsc emits `arr.Length` as a `callvirt` of this getter where csc
/// emits `ldlen`: without a synthesized body the placeholder's `return 0` lowers as-is and every
/// lcsc-compiled array length is 0 on device (Socket.Send(buffer) sent zero bytes). A rank-N (2D+)
/// rectangular array's TOTAL length (the dims' product) is a follow-up -- this reads its first header
/// word (dim0); the 1-D vector, every corlib use, is exact. `String.get_Chars(i)` loads the `u16` at
/// `this + 4 + i*2`, zero-extended to i32. These are non-virtual now (the getter-virtual fix), so a
/// program's `s.Length` / `arr.Length` / `s[i]` is a direct cross-assembly call that links to corlib's
/// copy of this. Returns `None` for a marked method this backend does not synthesize
/// (Substring/Concat/Console.*): it keeps its placeholder body, so a program calling one fails to LINK
/// loudly rather than binding a wrong value.
fn synthesize_runtime_reader(
    namespace: &str,
    type_name: &str,
    method_name: Option<&str>,
    param_count: usize,
    library: Option<&Assembly<'_>>,
) -> Option<Function> {
    if namespace != "System" || !matches!(type_name, "String" | "Array") {
        return None;
    }
    match (method_name, param_count) {
        (Some("get_Length"), 0) if type_name == "Array" => Some(array_total_length_body()),
        (Some("get_Length"), 0) => Some(Function {
            params: vec![MirType::ObjectRef],
            ret: Some(MirType::I32),
            value_types: vec![MirType::ObjectRef, MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![(
                    ValueId(1),
                    Inst::FieldLoad {
                        base: ValueId(0),
                        offset: 0,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        }),
        (Some("get_Chars"), 1) if type_name == "String" => Some(string_char_at_body()),
        (Some("Substring"), 1) => with_out_of_range_block(Function {
            params: vec![MirType::ObjectRef, MirType::I32],
            ret: Some(MirType::ObjectRef),
            value_types: vec![
                MirType::ObjectRef,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::ObjectRef,
            ],
            entry: BlockId(0),
            blocks: vec![
                BasicBlock {
                    params: vec![ValueId(0), ValueId(1)],
                    insts: vec![
                        (
                            ValueId(2),
                            Inst::Convert {
                                value: ValueId(0),
                                kind: ConvKind::RefToInt,
                            },
                        ),
                        (
                            ValueId(3),
                            Inst::Load {
                                address: ValueId(2),
                                width: 4,
                                signed: false,
                            },
                        ),
                        (
                            ValueId(4),
                            Inst::Binary {
                                op: BinOp::Sub,
                                lhs: ValueId(3),
                                rhs: ValueId(1),
                            },
                        ),
                        (
                            ValueId(5),
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: 0,
                            },
                        ),
                        (
                            ValueId(6),
                            Inst::Compare {
                                op: CmpOp::SignedLt,
                                lhs: ValueId(1),
                                rhs: ValueId(5),
                            },
                        ),
                        (
                            ValueId(7),
                            Inst::Compare {
                                op: CmpOp::SignedGt,
                                lhs: ValueId(1),
                                rhs: ValueId(3),
                            },
                        ),
                        (
                            ValueId(8),
                            Inst::Binary {
                                op: BinOp::Or,
                                lhs: ValueId(6),
                                rhs: ValueId(7),
                            },
                        ),
                    ],
                    terminator: Some(Terminator::Branch {
                        cond: ValueId(8),
                        if_true: BlockId(2),
                        true_args: Vec::new(),
                        if_false: BlockId(1),
                        false_args: Vec::new(),
                    }),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![(
                        ValueId(9),
                        Inst::PInvoke {
                            import: "lamella_string_substring".into(),
                            args: vec![ValueId(2), ValueId(1), ValueId(4)],
                        },
                    )],
                    terminator: Some(Terminator::Return(Some(ValueId(9)))),
                },
            ],
        }, library, StringRange::Substring {
            negative_start: ValueId(6), past_end: ValueId(7), negative_length: None,
        }),
        (Some("Substring"), 2) => with_out_of_range_block(Function {
            params: vec![MirType::ObjectRef, MirType::I32, MirType::I32],
            ret: Some(MirType::ObjectRef),
            value_types: vec![
                MirType::ObjectRef,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::ObjectRef,
            ],
            entry: BlockId(0),
            blocks: vec![
                BasicBlock {
                    params: vec![ValueId(0), ValueId(1), ValueId(2)],
                    insts: vec![
                        (
                            ValueId(3),
                            Inst::Convert {
                                value: ValueId(0),
                                kind: ConvKind::RefToInt,
                            },
                        ),
                        (
                            ValueId(4),
                            Inst::Load {
                                address: ValueId(3),
                                width: 4,
                                signed: false,
                            },
                        ),
                        (
                            ValueId(5),
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: 0,
                            },
                        ),
                        (
                            ValueId(6),
                            Inst::Compare {
                                op: CmpOp::SignedLt,
                                lhs: ValueId(1),
                                rhs: ValueId(5),
                            },
                        ),
                        (
                            ValueId(7),
                            Inst::Compare {
                                op: CmpOp::SignedLt,
                                lhs: ValueId(2),
                                rhs: ValueId(5),
                            },
                        ),
                        (
                            ValueId(8),
                            Inst::Compare {
                                op: CmpOp::SignedGt,
                                lhs: ValueId(1),
                                rhs: ValueId(4),
                            },
                        ),
                        (
                            ValueId(9),
                            Inst::Binary {
                                op: BinOp::Sub,
                                lhs: ValueId(4),
                                rhs: ValueId(2),
                            },
                        ),
                        (
                            ValueId(10),
                            Inst::Compare {
                                op: CmpOp::SignedGt,
                                lhs: ValueId(1),
                                rhs: ValueId(9),
                            },
                        ),
                        (
                            ValueId(11),
                            Inst::Binary {
                                op: BinOp::Or,
                                lhs: ValueId(6),
                                rhs: ValueId(7),
                            },
                        ),
                        (
                            ValueId(12),
                            Inst::Binary {
                                op: BinOp::Or,
                                lhs: ValueId(11),
                                rhs: ValueId(8),
                            },
                        ),
                        (
                            ValueId(13),
                            Inst::Binary {
                                op: BinOp::Or,
                                lhs: ValueId(12),
                                rhs: ValueId(10),
                            },
                        ),
                    ],
                    terminator: Some(Terminator::Branch {
                        cond: ValueId(13),
                        if_true: BlockId(2),
                        true_args: Vec::new(),
                        if_false: BlockId(1),
                        false_args: Vec::new(),
                    }),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![(
                        ValueId(14),
                        Inst::PInvoke {
                            import: "lamella_string_substring".into(),
                            args: vec![ValueId(3), ValueId(1), ValueId(2)],
                        },
                    )],
                    terminator: Some(Terminator::Return(Some(ValueId(14)))),
                },
            ],
        }, library, StringRange::Substring {
            negative_start: ValueId(6), past_end: ValueId(8), negative_length: Some(ValueId(7)),
        }),
        (Some("CreateFromChars"), 3) => Some(Function {
            params: vec![MirType::ObjectRef, MirType::I32, MirType::I32],
            ret: Some(MirType::ObjectRef),
            value_types: vec![
                MirType::ObjectRef,
                MirType::I32,
                MirType::I32,
                MirType::I32,
                MirType::ObjectRef,
            ],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0), ValueId(1), ValueId(2)],
                insts: vec![
                    (
                        ValueId(3),
                        Inst::Convert {
                            value: ValueId(0),
                            kind: ConvKind::RefToInt,
                        },
                    ),
                    (
                        ValueId(4),
                        Inst::PInvoke {
                            import: "lamella_string_substring".into(),
                            args: vec![ValueId(3), ValueId(1), ValueId(2)],
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(4)))),
            }],
        }),
        _ => None,
    }
}

/// A synthesized MIR body for the `[RuntimeProvided]` seams of `System.Type` and `System.RuntimeType`
/// this tier backs: `GetTypeFromHandle`, `HandleEquals`, `FullName`, `ToString`, `BaseType`,
/// `IsPointer`, `IsArray` and `GetElementType`.
///
/// `typeof(T)` is the one `System.Type` object for `T` (ECMA-334 4th ed, 14.5.11), and csc and lcsc
/// compile it to `ldtoken T ; call GetTypeFromHandle`: `ldtoken` pushes the type's `RuntimeTypeHandle`
/// for the library's reflection methods (ECMA-335 4th ed, III.4.17), and `GetTypeFromHandle` answers the
/// `Type` that handle references (IV.5.2, the library XML's `System.Type.GetTypeFromHandle`). Here
/// `ldtoken` lowers to the type's CANONICAL descriptor address (`Inst::TypeDescAddr`).
/// The `Type` is the read-only object that descriptor carries ([`Inst::TypeObject`]): a header naming
/// the descriptor of the class it dispatches as ([`type_object_class_handle`]), so a virtual call on it
/// dispatches through that class's vtable, and one payload word naming the descriptor back. So
/// `GetTypeFromHandle(handle)` is `TypeObject(handle)` and
/// `HandleEquals(a, b)` is a POINTER COMPARE: one descriptor per type (one symbol, dedup'd strong/weak
/// across assemblies) carries one object per type, so `typeof(P) == typeof(P)` holds and two distinct
/// types never collide -- the identity both standards ask for: one `Type` object for any given type
/// (ECMA-334 4th ed, 14.5.11), and `Type`s that `ReferenceEquals` for two objects of identical run-time
/// types (ECMA-335 4th ed, IV.5.3, the library XML's `System.Object.GetType`). `FullName` is
/// [`synthesize_type_full_name`] and `ToString` is [`synthesize_type_to_string`].
///
/// The `Type` is an object of its own rather than the descriptor address, because a descriptor has no
/// object header -- the word before it is a vtable slot, a relative offset -- so `Equals`, `GetHashCode`
/// or `ToString` on a `Type` that WAS the descriptor would take that offset for a descriptor pointer:
/// a fault on the lookup or a branch to an invalid address, a lockup on ARM, a trap on RISC-V.
///
/// Without these the placeholders lower AS WRITTEN -- `GetTypeFromHandle` returns `null` and
/// `HandleEquals` `false` -- so `typeof(P) == typeof(P)` is silently FALSE on device (the
/// `[RuntimeProvided]`-compiled-out-returns-default hazard).
///
/// Each arm answers whichever of the two classes declares the seam. `System.Type` is abstract, and
/// the bodies of its abstract members (`FullName`, `BaseType`, `GetElementType`) are
/// `System.RuntimeType`'s overrides; a corlib that declares no `RuntimeType` declares them on a
/// concrete `Type`, and the same bodies answer there.
fn synthesize_type_seam(
    assembly: &Assembly<'_>,
    namespace: &str,
    type_name: &str,
    method_name: Option<&str>,
    param_count: usize,
) -> Option<Function> {
    if namespace != "System" || !matches!(type_name, "Type" | "RuntimeType") {
        return None;
    }
    match (method_name, param_count) {
        (Some("GetTypeFromHandle"), 1) => {
            let (mut mb, params) = MirBuilder::new(&[MirType::I32]);
            keep_type_object_class(&mut mb, type_object_class_handle(assembly));
            let object = mb.emit(MirType::ObjectRef, Inst::TypeObject { descriptor: params[0] });
            mb.ret(object);
            Some(mb.finish(Some(MirType::ObjectRef)))
        }
        (Some("get_FullName"), 0) => Some(synthesize_type_full_name()),
        (Some(name @ ("get_BaseType" | "get_IsPointer" | "get_IsArray" | "GetElementType")), 0) => {
            let handle = type_object_class_handle(assembly)?;
            let query = match name {
                "get_BaseType" => TypeQuery::Base,
                "get_IsPointer" => TypeQuery::Kind(crate::resolver::POINTER_TYPE_KIND),
                "get_IsArray" => TypeQuery::Kind(crate::resolver::ARRAY_TYPE_KIND),
                _ => TypeQuery::Element,
            };
            Some(synthesize_type_query(handle, query))
        }
        (Some("ToString"), 0) => Some(synthesize_type_to_string()),
        (Some("HandleEquals"), 2) => Some(Function {
            params: vec![MirType::ObjectRef, MirType::ObjectRef],
            ret: Some(MirType::I32),
            value_types: vec![
                MirType::ObjectRef,
                MirType::ObjectRef,
                MirType::I32,
                MirType::I32,
                MirType::I32,
            ],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0), ValueId(1)],
                insts: vec![
                    (
                        ValueId(2),
                        Inst::Convert {
                            value: ValueId(0),
                            kind: ConvKind::RefToInt,
                        },
                    ),
                    (
                        ValueId(3),
                        Inst::Convert {
                            value: ValueId(1),
                            kind: ConvKind::RefToInt,
                        },
                    ),
                    (
                        ValueId(4),
                        Inst::Compare {
                            op: CmpOp::Eq,
                            lhs: ValueId(2),
                            rhs: ValueId(3),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(4)))),
            }],
        }),
        _ => None,
    }
}

/// The handle of the class this corlib's `Type` objects dispatch as: `System.RuntimeType` where the
/// corlib declares it, else `System.Type`. A seam that reads `this` as a `Type` object checks the
/// receiver's header against this class's descriptor, the one the header names.
///
/// [`crate::resolver::MetadataResolver::type_object_class_meta`] makes the same choice, but over the
/// assembly and its references, where this looks in `assembly` alone. The two agree because every
/// caller here synthesizes a seam's body, and a seam is always the corlib's own method, so `assembly`
/// is the corlib that declares both classes.
fn type_object_class_handle(assembly: &Assembly<'_>) -> Option<TypeHandle> {
    assembly
        .find_type("System", "RuntimeType")
        .or_else(|| assembly.find_type("System", "Type"))
        .map(|type_def| TypeHandle(type_def.token().0))
}

/// Names the descriptor of `class`, the class `Type` objects dispatch as, in a body that HANDS A
/// `Type` OBJECT OUT, so the link keeps that class wherever it keeps the body.
///
/// Every descriptor carries its type's `Type` object, and that object's header names `class`
/// through a word that does not keep it (the linker's `R_LAMELLA_ABS32_IF_KEPT`): the word resolves
/// to the class's descriptor when the link keeps that descriptor for another reason, and to 0 when
/// nothing does. A body that hands a `Type` object out is such a reason, since every call made on the
/// object it answers dispatches through that header; an image with no such body carries neither the
/// class nor what only the class keeps. The bodies that make one are `Type.GetTypeFromHandle`'s,
/// `Object.GetType`'s, and the type queries' that answer a linked type (`BaseType`,
/// `GetElementType`), whose receiver check names `class` already. A body that builds a `Type` object
/// only to read its kind word, as the check of an unboxed primitive does, hands none out and keeps
/// nothing.
///
/// The value is never read: the reference is what this is for. `None`, for a class library that
/// declares no class of `Type` objects, lays no header and names nothing.
fn keep_type_object_class(mb: &mut MirBuilder, class: Option<TypeHandle>) {
    if let Some(handle) = class {
        mb.emit(MirType::I32, Inst::TypeDescAddr { handle });
    }
}

/// What the synthesis table answers for `MemberInfo.get_Name`: [`synthesize_member_name`]'s body, or a
/// trap where that body cannot be right.
///
/// * With no class of `Type` objects to check the receiver against ([`type_object_class_handle`]),
///   no `Type` can reach the getter, and a receiver that does is one the body cannot read.
/// * In the UTF-8 storage tiers (`string-utf8`, `string-utf8-wtf8`) a string is its unit count, its
///   byte length and its bytes, where the body reads UTF-16 units from offset 4 -- and the substring
///   seam it cuts with (`lamella_string_substring`) reads UTF-16 too. A trap there rather than a slice
///   of the wrong bytes.
fn member_name_emission(type_object_class: Option<TypeHandle>) -> SeamEmission {
    match type_object_class {
        Some(handle) if !crate::resolver::STORAGE_IS_BYTES => SeamEmission::Synthesized(synthesize_member_name(handle)),
        _ => SeamEmission::Trap(deferred_trap_body()),
    }
}

/// Reads the descriptor at the signed displacement stored in a reflection type object.
fn reflected_descriptor(mb: &mut MirBuilder, receiver: ValueId) -> ValueId {
    let ty = MirType::I32;
    let object = mb.emit(ty, Inst::Convert { value: receiver, kind: ConvKind::RefToInt });
    let relative = mb.emit(ty, Inst::Load { address: object, width: 4, signed: false });
    mb.emit(ty, Inst::Binary { op: BinOp::Add, lhs: object, rhs: relative })
}

enum TypeQuery {
    Base,
    Kind(u8),
    Element,
}

/// Returns the type object reached by a relative descriptor link.
///
/// It hands a `Type` object out, so its body must keep the class those objects dispatch as
/// ([`keep_type_object_class`]). The one body it is part of, [`synthesize_type_query`]'s, names that
/// class already: it checks its receiver against the class's descriptor before anything is read.
fn return_linked_type(mb: &mut MirBuilder, descriptor: ValueId, offset: i64, missing: usize) {
    let word = MirType::I32;
    let constant = mb.emit(word, Inst::ConstInt { ty: word, value: offset });
    let address = mb.emit(word, Inst::Binary { op: BinOp::Add, lhs: descriptor, rhs: constant });
    let relative = mb.emit(word, Inst::Load { address, width: 4, signed: false });
    let linked = mb.block();
    mb.branch(relative, linked, missing);
    mb.at(linked);
    let target = mb.emit(word, Inst::Binary { op: BinOp::Add, lhs: descriptor, rhs: relative });
    let result = mb.emit(MirType::ObjectRef, Inst::TypeObject { descriptor: target });
    mb.ret(result);
}

/// A pointer's descriptor links to its pointee. An array keeps its parent and element separately.
///
/// The receiver must be a `Type` object, and the body checks that it is: its header must name
/// `type_object_class`'s descriptor ([`type_object_class_handle`]), and any other receiver traps.
fn synthesize_type_query(type_object_class: TypeHandle, query: TypeQuery) -> Function {
    let obj = MirType::ObjectRef;
    let word = MirType::I32;
    let (mut mb, params) = MirBuilder::new(&[obj]);
    let receiver = params[0];
    let read = mb.block();
    let trap = mb.block();

    let actual = mb.emit(word, Inst::LoadTypeDesc { object: receiver });
    let expected = mb.emit(word, Inst::TypeDescAddr { handle: type_object_class });
    let is_type = mb.emit(word, Inst::Compare { op: CmpOp::Eq, lhs: actual, rhs: expected });
    mb.branch(is_type, read, trap);

    mb.at(read);
    let kind = mb.emit(word, Inst::FieldLoad { base: receiver, offset: crate::resolver::TYPE_KIND_OFFSET });
    let has_kind = |mb: &mut MirBuilder, k: u8| {
        let value = mb.emit(word, Inst::ConstInt { ty: word, value: i64::from(k) });
        mb.emit(word, Inst::Compare { op: CmpOp::Eq, lhs: kind, rhs: value })
    };
    let result = match query {
        TypeQuery::Kind(expected) => {
            let answer = has_kind(&mut mb, expected);
            mb.ret(answer);
            word
        }
        TypeQuery::Base | TypeQuery::Element => {
            let pointer = has_kind(&mut mb, crate::resolver::POINTER_TYPE_KIND);
            let descriptor = reflected_descriptor(&mut mb, receiver);
            let none = mb.block();
            let link = mb.block();
            if matches!(query, TypeQuery::Base) {
                let nullable = has_kind(&mut mb, crate::resolver::NULLABLE_TYPE_KIND);
                let linkable = mb.block();
                mb.branch(nullable, trap, linkable);
                mb.at(linkable);
                mb.branch(pointer, none, link);
                mb.at(link);
                let missing = mb.block();
                return_linked_type(&mut mb, descriptor, 12, missing);
                mb.at(missing);
                let root = has_kind(&mut mb, crate::resolver::ROOT_TYPE_KIND);
                mb.branch(root, none, trap);
            } else {
                let other = mb.block();
                mb.branch(pointer, link, other);
                mb.at(link);
                return_linked_type(&mut mb, descriptor, 12, trap);
                mb.at(other);
                let array = has_kind(&mut mb, crate::resolver::ARRAY_TYPE_KIND);
                let element = mb.block();
                mb.branch(array, element, none);
                mb.at(element);
                return_linked_type(&mut mb, descriptor, 16, trap);
            }
            mb.at(none);
            let null = mb.emit(obj, Inst::ConstInt { ty: obj, value: 0 });
            mb.ret(null);
            obj
        }
    };
    mb.at(trap);
    mb.unreachable();
    mb.finish(Some(result))
}

/// A synthesized MIR body for `[RuntimeProvided] System.Type.get_FullName`: the NAME of the descriptor
/// this `Type` belongs to -- the object's payload word is the descriptor relative to the object, so
/// adding it back reaches the descriptor, and `TypeName` answers its name.
///
/// A type laid with no name (the `strip-type-names` tier, a synthetic handle) TRAPS: a type's
/// `FullName` is null only for an unassigned generic type parameter (ECMA-335 4th ed, IV.5.3, the
/// library XML's `System.Type.FullName`), which this tier never hands out as a `Type`.
///
/// A nested type's name is `Ns.Outer+Inner`, `FullName`'s own form: `.` separates namespace identifiers
/// and `+` precedes a nested class (ECMA-335 4th ed, IV.5.5, the library XML's
/// `System.Type.AssemblyQualifiedName`, which gives the name syntax). A CONSTRUCTED generic type's name
/// is its `ToString()` text, ``Pair`2[System.Int32,System.String]``, its arguments qualified by
/// namespace and nested type but not by assembly (IV.5.3, `System.Type.ToString`), where `FullName`
/// qualifies each type argument by its assembly (IV.5.3, `System.Type.FullName`), and this tier carries
/// no assembly identity to print: that answer is short of .NET's.
///
/// A null receiver never arrives: the `callvirt` that reaches an instance getter tests it first
/// (ECMA-335 4th ed, III.4.2).
fn synthesize_type_full_name() -> Function {
    let objt = MirType::ObjectRef;
    let i32t = MirType::I32;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let this = params[0];
    let named = mb.block();
    let trap = mb.block();

    mb.at(0);
    let descriptor = reflected_descriptor(&mut mb, this);
    let full = mb.emit(objt, Inst::TypeName { descriptor });
    let text = mb.emit(
        i32t,
        Inst::Convert {
            value: full,
            kind: ConvKind::RefToInt,
        },
    );
    let zero = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 0 });
    let is_null = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: text,
            rhs: zero,
        },
    );
    mb.branch(is_null, trap, named);

    mb.at(named);
    mb.ret(full);

    mb.at(trap);
    mb.unreachable();
    mb.finish(Some(objt))
}

/// A synthesized MIR body for `[RuntimeProvided] System.Type.ToString()`: the NAME of the descriptor
/// this `Type` belongs to, the body [`synthesize_type_full_name`] gives `FullName`.
///
/// `ToString` answers `FullName` (ECMA-335 4th ed, IV.5.3, the library XML's `System.Type.ToString`),
/// except that for a generic type "the type and its type arguments are qualified by namespace and by
/// nested type, but not by assembly", where `FullName` qualifies the type arguments by their assembly
/// (IV.5.3, `System.Type.FullName`). The descriptor's name is the first form -- `Ns.Outer+Inner`,
/// `System.Int32`, ``Ns.Pair`2[System.Int32,System.String]``, ``Ns.Holder`1+Inner[System.Int32]`` --
/// so for every type this tier hands out as a `Type` this seam answers the standard's text, where
/// `FullName` falls short of it for a constructed generic type. The two stay separate seams so that
/// `FullName` can come to qualify its type arguments without moving this answer, which
/// `Exception.ToString` names an exception's type by.
///
/// A `callvirt` reaches it through `System.Type`'s vtable slot with no `call` naming it, so the caller
/// audit cannot see it ([`UnsynthesizedSeam::in_vtable_slot`]). Left as the placeholder, it answered
/// null, and every exception's text lost its type name: `: the reason` for `System.Exception: the
/// reason`.
///
/// A type laid with no name (the `strip-type-names` tier, a synthetic handle) traps, as `FullName`
/// does, rather than answering null: the standard's `ToString` names every type, an unassigned type
/// parameter by its unqualified name (IV.5.3), and this tier never hands out a type parameter as a
/// `Type`.
fn synthesize_type_to_string() -> Function {
    synthesize_type_full_name()
}

/// A synthesized MIR body for `[RuntimeProvided] System.Reflection.MemberInfo.get_Name` on a `Type`:
/// its SIMPLE name, not its fully qualified one (ECMA-335 4th ed, IV.5.5, the library XML's
/// `System.Reflection.MemberInfo.Name`) -- `Int32` for `System.Int32`, `Inner` for a nested type, and
/// ``List`1`` for a constructed `List<int>`, a generic type's name being its `name`arity` encoding
/// (I.10.7.2).
///
/// The `Type` is the read-only object its descriptor carries ([`Inst::TypeObject`]), and the
/// descriptor's NAME is the qualified text `Type.FullName` answers. The simple name is the part of
/// that text after its last `.` or `+`, up to the `[` that opens a constructed type's arguments (the
/// name syntax of IV.5.5's `System.Type.AssemblyQualifiedName`), so
/// ``System.Collections.Generic.List`1[System.Int32]`` gives ``List`1`` and the `.` inside the
/// arguments is never read, and a nested type spelled with its enclosing type, `Ns.Outer+Inner`,
/// gives `Inner`. A name with no namespace is answered as the very string `FullName` answers; any
/// other part is a new string. A type this build laid no name for (the `strip-type-names` tier, a
/// synthetic handle) TRAPS: every type has a name, a TypeDef's being a non-empty string (ECMA-335 4th
/// ed, II.22.37, rule 3), so `MemberInfo.Name` never answers null.
///
/// The scan reads UTF-16 units, so the UTF-8 storage tiers do not use this body: see
/// [`member_name_emission`].
///
/// THE RECEIVER MUST BE A `Type`, AND THE BODY CHECKS THAT IT IS: its header must name
/// `type_object_class`'s descriptor ([`type_object_class_handle`]), and any other receiver traps.
/// This is the getter a member inherits unless it overrides it. The other members this tier can
/// hand out, `PropertyInfo` and `EventInfo`, override it, so a receiver that is not a `Type` is a
/// member whose name this body cannot read, and a trap is the honest answer for it where reading its
/// words as a `Type`'s would be a guess.
fn synthesize_member_name(type_object_class: TypeHandle) -> Function {
    let objt = MirType::ObjectRef;
    let i32t = MirType::I32;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let this = params[0];
    let read = mb.block();
    let foreign = mb.block();
    let unnamed = mb.block();
    let scan = mb.block();
    let head = mb.block();
    let ended = mb.block();
    let body = mb.block();
    let bracket = mb.block();
    let step = mb.block();
    let dot = mb.block();
    let other = mb.block();
    let cut = mb.block();
    let whole = mb.block();
    let part = mb.block();
    let int = |mb: &mut MirBuilder, value: i64| mb.emit(i32t, Inst::ConstInt { ty: i32t, value });

    mb.at(0);
    let header = mb.emit(i32t, Inst::LoadTypeDesc { object: this });
    let expected = mb.emit(i32t, Inst::TypeDescAddr { handle: type_object_class });
    let is_type = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: header,
            rhs: expected,
        },
    );
    mb.branch(is_type, read, foreign);

    mb.at(foreign);
    mb.unreachable();

    mb.at(read);
    let descriptor = reflected_descriptor(&mut mb, this);
    let full = mb.emit(objt, Inst::TypeName { descriptor });
    let text = mb.emit(
        i32t,
        Inst::Convert {
            value: full,
            kind: ConvKind::RefToInt,
        },
    );
    let zero = int(&mut mb, 0);
    let is_null = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: text,
            rhs: zero,
        },
    );
    mb.branch(is_null, unnamed, scan);

    mb.at(unnamed);
    mb.unreachable();

    mb.at(scan);
    let length = mb.emit(
        i32t,
        Inst::Load {
            address: text,
            width: 4,
            signed: false,
        },
    );
    let one = int(&mut mb, 1);
    let four = int(&mut mb, 4);
    let open = int(&mut mb, i64::from(b'['));
    let period = int(&mut mb, i64::from(b'.'));
    let plus = int(&mut mb, i64::from(b'+'));
    mb.jump(head, vec![zero, zero]);

    let at = mb.enter(head, &[i32t, i32t]);
    let (index, start) = (at[0], at[1]);
    let more = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::SignedLt,
            lhs: index,
            rhs: length,
        },
    );
    mb.branch(more, body, ended);

    mb.at(ended);
    mb.jump(cut, vec![length, start]);

    mb.at(body);
    let doubled = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: index,
            rhs: index,
        },
    );
    let offset = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: doubled,
            rhs: four,
        },
    );
    let address = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: text,
            rhs: offset,
        },
    );
    let unit = mb.emit(
        i32t,
        Inst::Load {
            address,
            width: 2,
            signed: false,
        },
    );
    let is_open = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: unit,
            rhs: open,
        },
    );
    mb.branch(is_open, bracket, step);

    mb.at(bracket);
    // The brackets in a vector name are part of the simple name. Only a
    // constructed type drops its argument list here.
    let kind = mb.emit(i32t, Inst::FieldLoad { base: this, offset: crate::resolver::TYPE_KIND_OFFSET });
    let array = int(&mut mb, i64::from(crate::resolver::ARRAY_TYPE_KIND));
    let keep = mb.emit(i32t, Inst::Compare { op: CmpOp::Eq, lhs: kind, rhs: array });
    let arguments = mb.block();
    mb.branch(keep, ended, arguments);
    mb.at(arguments);
    mb.jump(cut, vec![index, start]);

    mb.at(step);
    let next = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: index,
            rhs: one,
        },
    );
    let is_period = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: unit,
            rhs: period,
        },
    );
    let is_plus = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: unit,
            rhs: plus,
        },
    );
    let separates = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Or,
            lhs: is_period,
            rhs: is_plus,
        },
    );
    mb.branch(separates, dot, other);

    mb.at(dot);
    mb.jump(head, vec![next, next]);

    mb.at(other);
    mb.jump(head, vec![next, start]);

    let range = mb.enter(cut, &[i32t, i32t]);
    let (end, first) = (range[0], range[1]);
    let from_start = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: first,
            rhs: zero,
        },
    );
    let to_end = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: end,
            rhs: length,
        },
    );
    let all = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::And,
            lhs: from_start,
            rhs: to_end,
        },
    );
    mb.branch(all, whole, part);

    mb.at(whole);
    mb.ret(full);

    mb.at(part);
    let count = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Sub,
            lhs: end,
            rhs: first,
        },
    );
    let name = mb.emit(
        objt,
        Inst::PInvoke {
            import: "lamella_string_substring".into(),
            args: vec![text, first, count],
        },
    );
    mb.ret(name);
    mb.finish(Some(objt))
}

/// A synthesized MIR body for `[RuntimeProvided] System.Object.GetType()`: the `Type` object the
/// receiver's descriptor carries ([`Inst::TypeObject`]), or a TRAP for an array.
///
/// ECMA-335 4th ed, IV.5.3, the library XML's `System.Object.GetType`, asks that two objects with
/// identical run-time types answer `Type`s for which `ReferenceEquals` is true. One
/// descriptor per type, and so one `Type`, holds for a class, a struct and a constructed generic
/// type, whose descriptors are canonical across the link. It does NOT hold for an array: each
/// assembly that allocates an `int[]` lays its own array-form descriptor, so `int[]`s made in two
/// assemblies would answer two `Type`s and compare unequal. An array-form receiver therefore traps.
/// A reflected signature can name a vector because the program supplies the member records for
/// every assembly and gives that vector a single descriptor.
///
/// `System.String` is laid in the array form too, but by one owner, so its descriptor IS canonical
/// and `string`'s receiver answers its `Type`: `string` is matched by its own descriptor's address,
/// the corlib's `string`, when the build declaring `Object` declares it. A null receiver's 0 answers
/// null; the `callvirt` reaching this has already refused one (ECMA-335 4th ed, III.4.2: a null `obj`
/// raises NullReferenceException).
///
/// It hands a `Type` object out, so it keeps `type_object_class`, the class those objects dispatch as
/// ([`keep_type_object_class`]).
fn synthesize_object_get_type(string: Option<TypeHandle>, type_object_class: Option<TypeHandle>) -> Function {
    let objt = MirType::ObjectRef;
    let i32t = MirType::I32;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let this = params[0];
    let check = mb.block();
    let array = mb.block();
    let trap = mb.block();
    let answer = mb.block();

    mb.at(0);
    let descriptor = mb.emit(i32t, Inst::LoadTypeDesc { object: this });
    let zero = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 0 });
    let is_null = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: descriptor,
            rhs: zero,
        },
    );
    mb.branch(is_null, answer, check);

    mb.at(check);
    let word = mb.emit(
        i32t,
        Inst::Load {
            address: descriptor,
            width: 4,
            signed: false,
        },
    );
    let shift = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 24 });
    let high = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::ShrUnsigned,
            lhs: word,
            rhs: shift,
        },
    );
    let mark = mb.emit(
        i32t,
        Inst::ConstInt {
            ty: i32t,
            value: i64::from(crate::resolver::ARRAY_DESC_MARK >> 24),
        },
    );
    let is_array = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: high,
            rhs: mark,
        },
    );
    mb.branch(is_array, array, answer);

    mb.at(array);
    match string {
        Some(handle) => {
            let expected = mb.emit(i32t, Inst::TypeDescAddr { handle });
            let is_string = mb.emit(
                i32t,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: descriptor,
                    rhs: expected,
                },
            );
            mb.branch(is_string, answer, trap);
        }
        None => mb.jump(trap, Vec::new()),
    }

    mb.at(trap);
    mb.unreachable();

    mb.at(answer);
    keep_type_object_class(&mut mb, type_object_class);
    let object = mb.emit(objt, Inst::TypeObject { descriptor });
    mb.ret(object);
    mb.finish(Some(objt))
}

/// A synthesized MIR body for `[RuntimeProvided] System.Object.ReferenceEquals(object, object)` --
/// reference identity, which is the two operands' addresses compared as words. Two nulls are equal
/// (both are the zero word); a null and an object are not; two separately boxed copies of one value
/// compare unequal, because boxing allocates and the addresses differ.
///
/// The same shape as `System.Type.HandleEquals` above, and for the same reason: the CLI's reference
/// equality IS a pointer compare once the references are in registers, so the body is one `Compare`
/// over the two words. `RefToInt` is a pure retype that costs no instruction.
///
/// Left as the placeholder the corlib declares it as, it returns `false` for every pair, including a
/// reference compared with itself. It is also not EXPORTED in that state -- an unsynthesized seam is
/// deliberately kept out of the library object's symbol table so a caller gets a loud link error
/// rather than a silent constant -- so a program that calls it does not link at all.
/// The `[RuntimeProvided]` body for one of `System.Math`'s `double` methods, or `None` for a method
/// this backend does not back.
///
/// **Matched on the parameter SIGNATURE, never on the arity, and that is load-bearing here more than
/// anywhere else in this table.** `Math.Max` has eleven overloads and only the `(double, double)` one
/// is a seam; the rest carry real managed bodies. An arity match would hand the `(int, int)`
/// overload a body that reads its arguments as doubles, which is not a diagnosable error at any
/// later stage -- the words are the right size and the answer is simply wrong.
///
/// `Sign(double)` is deliberately ABSENT. It is the one member of this group that is not a total
/// function: .NET throws `ArithmeticException` for NaN, and a synthesized body has no way to raise
/// one -- the IR has `Jump`, `Branch`, `Return` and `Unreachable` and no throw. Returning a sign for
/// NaN instead would be a silent wrong answer, and answering 0 would disagree with the interpreter,
/// which refuses. Left unsynthesized it keeps the loud refusal a caller already gets.
fn math_seam_body(name: Option<&str>, params: &[SigType]) -> Option<Function> {
    let import = match (name?, params) {
        ("Abs", [SigType::R8]) => "lamella_fabs",
        ("Round", [SigType::R8]) => "lamella_rint",
        ("Floor", [SigType::R8]) => "lamella_math_floor",
        ("Ceiling", [SigType::R8]) => "lamella_math_ceiling",
        ("Truncate", [SigType::R8]) => "lamella_math_truncate",
        ("Max", [SigType::R8, SigType::R8]) => "lamella_math_max",
        ("Min", [SigType::R8, SigType::R8]) => "lamella_math_min",
        _ => return None,
    };
    Some(float_seam_call(import, u32::try_from(params.len()).ok()?))
}

/// A body that hands its `double` arguments straight to a `runtime-support` symbol and returns the
/// `double` it answers: one block, one call, no conversion. Every member of the `Math` group above
/// has that shape, so they share one builder rather than seven near-copies that could drift.
fn float_seam_call(import: &str, arity: u32) -> Function {
    let params = vec![MirType::F64; arity as usize];
    let mut value_types = params.clone();
    value_types.push(MirType::F64);
    let args: Vec<ValueId> = (0..arity).map(ValueId).collect();
    let result = ValueId(arity);
    Function {
        params,
        ret: Some(MirType::F64),
        value_types,
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: args.clone(),
            insts: vec![(
                result,
                Inst::PInvoke {
                    import: import.into(),
                    args,
                },
            )],
            terminator: Some(Terminator::Return(Some(result))),
        }],
    }
}

/// `Lamella.Runtime.Clock`'s two `[RuntimeProvided]` seams: the monotonic read, as a call to the board's
/// counter, and the report that the wall clock was set ([`wall_clock_changed_body`]).
///
/// They are all that the managed clock leaves. `SetTicks`, `IsSet` and `NowTicks` are ordinary
/// managed members over private statics, so the AOT compiles them like any other corlib code and
/// needs no entry here -- the anchoring arithmetic lives in one place and this tier inherits it.
/// What it cannot inherit is a reading of real time.
///
/// # WHAT IT PREVENTS, WHICH IS NOT A ROUNDING ERROR
///
/// Without it the member falls through to its `[IntendedDefault]` body -- `return 0` -- so a clock
/// anchored to zero elapsed makes `DateTime.UtcNow` answer the epoch forever. Two failures follow
/// and they point opposite ways: a `Thread.Sleep` deadline is already past and returns AT ONCE, and
/// a timeout comparing `UtcNow.Ticks < deadline` is true forever and NEVER returns. Neither reports
/// anything.
///
/// `lamella_clock_now_ms` is the archive's one clock entry point, and the archive decides what is
/// behind it -- a board counter, the net stack's, or 0. Naming the BOARD symbol here would make
/// every image using `DateTime` fail to link unless its board supplied one.
///
/// The counter is `u64` and the managed member returns `long`; no conversion is emitted because
/// on this target both are two registers and a millisecond count does not reach the sign bit for
/// roughly 292 million years. The interpreter's intrinsic saturates instead, which is the same
/// answer by a different route.
fn clock_seam_body(name: Option<&str>, params: &[SigType]) -> Option<Function> {
    if name? == "WallClockChanged" && matches!(params, [SigType::I8, SigType::Boolean]) {
        return Some(wall_clock_changed_body());
    }
    if name? != "MonotonicMilliseconds" || !params.is_empty() {
        return None;
    }
    let result = ValueId(0);
    Some(Function {
        params: Vec::new(),
        ret: Some(MirType::I64),
        value_types: vec![MirType::I64],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: Vec::new(),
            insts: vec![(
                result,
                Inst::PInvoke {
                    import: "lamella_clock_now_ms".into(),
                    args: Vec::new(),
                },
            )],
            terminator: Some(Terminator::Return(Some(result))),
        }],
    })
}

/// `Lamella.Runtime.Clock.WallClockChanged(long utcTicks, bool isSet)`: tells the runtime-support archive
/// what the managed clock was just set to, or that it is unset again.
///
/// A TLS engine checks the dates of a certificate against a clock of its own, which the archive keeps in step
/// with the managed one by this call, because the engine cannot call managed code. An archive without an engine
/// has nobody to tell and does nothing.
fn wall_clock_changed_body() -> Function {
    let (mut b, params) = MirBuilder::new(&[MirType::I64, MirType::I32]);
    b.side(Inst::PInvoke { import: "lamella_clock_wall_changed".into(), args: params });
    b.ret_void();
    b.finish(None)
}

/// `System.Environment.TickCount`'s `[RuntimeProvided]` getter, as the low 32 bits of the counter
/// the managed clock reads.
///
/// .NET's `TickCount` counts milliseconds from an arbitrary origin and wraps: it rises from zero to
/// `int.MaxValue` in about 24.9 days, continues from `int.MinValue`, and is back at zero 24.9 days
/// later. The 64-bit `lamella_clock_now_ms` reading truncated to 32 bits is exactly that wrap, and it
/// is the reading `Lamella.Runtime.Clock`'s monotonic seam takes ([`clock_seam_body`]), so
/// `TickCount`, `Stopwatch`, `DateTime` and every timeout measured through the clock share one
/// timebase. The interpreter answers the same truncation of the same counter, and the archive's `0`
/// for "no clock" truncates to the `0` the interpreter answers without one.
///
/// `Environment.ProcessorCount`'s getter, the type's other `[RuntimeProvided]` member with no intended
/// default, answers `1`, as the interpreter's intrinsic does: the one core a program runs on.
fn environment_seam_body(name: Option<&str>, params: &[SigType]) -> Option<Function> {
    if name? == "get_ProcessorCount" && params.is_empty() {
        let count = ValueId(0);
        return Some(Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    count,
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value: 1,
                    },
                )],
                terminator: Some(Terminator::Return(Some(count))),
            }],
        });
    }
    if name? != "get_TickCount" || !params.is_empty() {
        return None;
    }
    let (now, ticks) = (ValueId(0), ValueId(1));
    Some(Function {
        params: Vec::new(),
        ret: Some(MirType::I32),
        value_types: vec![MirType::I64, MirType::I32],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: Vec::new(),
            insts: vec![
                (
                    now,
                    Inst::PInvoke {
                        import: "lamella_clock_now_ms".into(),
                        args: Vec::new(),
                    },
                ),
                (ticks, Inst::Truncate { value: now }),
            ],
            terminator: Some(Terminator::Return(Some(ticks))),
        }],
    })
}

/// `Lamella.Hardware.BoardBuses`' two seams, the lookups `System.Device`'s factories make in the bus
/// table of the board the build names. Each is one call into the runtime-support archive, which reads
/// the table at `lamella_board_buses` through `lamella-board-buses`, the reading the bake and the
/// interpreter share:
///
/// - `Length(kind, bus)` answers -1 when the image carries no table, 0 for a bus the table lacks or a
///   negative argument, and the bus's descriptor word count otherwise;
/// - `Word(kind, bus, index)` answers that descriptor's word `index`, and 0 outside it.
///
/// A build that names a board lays its table (`build_linked_cortex_m_with_board`). Without one, the
/// archive's own weak one-word default reads as no table, so every bus is absent.
fn board_buses_seam_body(name: Option<&str>, params: &[SigType]) -> Option<Function> {
    let (import, arity): (&str, u32) = match (name?, params) {
        ("Length", [SigType::I4, SigType::I4]) => ("lamella_board_buses_length", 2),
        ("Word", [SigType::I4, SigType::I4, SigType::I4]) => ("lamella_board_buses_word", 3),
        _ => return None,
    };
    let args: Vec<ValueId> = (0..arity).map(ValueId).collect();
    let result = ValueId(arity);
    Some(Function {
        params: vec![MirType::I32; arity as usize],
        ret: Some(MirType::I32),
        value_types: vec![MirType::I32; arity as usize + 1],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: args.clone(),
            insts: vec![(
                result,
                Inst::PInvoke {
                    import: import.into(),
                    args,
                },
            )],
            terminator: Some(Terminator::Return(Some(result))),
        }],
    })
}

fn reference_equals_body() -> Function {
    Function {
        params: vec![MirType::ObjectRef, MirType::ObjectRef],
        ret: Some(MirType::I32),
        value_types: vec![
            MirType::ObjectRef,
            MirType::ObjectRef,
            MirType::I32,
            MirType::I32,
            MirType::I32,
        ],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0), ValueId(1)],
            insts: vec![
                (
                    ValueId(2),
                    Inst::Convert {
                        value: ValueId(0),
                        kind: ConvKind::RefToInt,
                    },
                ),
                (
                    ValueId(3),
                    Inst::Convert {
                        value: ValueId(1),
                        kind: ConvKind::RefToInt,
                    },
                ),
                (
                    ValueId(4),
                    Inst::Compare {
                        op: CmpOp::Eq,
                        lhs: ValueId(2),
                        rhs: ValueId(3),
                    },
                ),
            ],
            terminator: Some(Terminator::Return(Some(ValueId(4)))),
        }],
    }
}

/// A synthesized MIR body for a `System.Console` output overload. It threads an optional argument
/// (`param`) -- reinterpreted from an ObjectRef to a raw pointer first when `ref_to_int` (the string
/// form) -- into a runtime-support value-writer (`writer`), then optionally a trailing newline. So
/// `Write(x)` = the writer, `WriteLine(x)` = the writer + newline, `WriteLine()` = just the newline.
/// All are void `[RuntimeProvided]` statics; the object path rewrites each `PInvoke` to a `CallNative`
/// the linker resolves against `tools/runtime/runtime-support`. The writer matches the interpreter / .NET
/// formatting (signed/unsigned decimal, `True`/`False`, a `char`'s code unit).
fn console_body(
    param: Option<MirType>,
    ref_to_int: bool,
    writer: Option<&str>,
    newline: bool,
) -> Function {
    let mut value_types: Vec<MirType> = Vec::new();
    let mut block_params: Vec<ValueId> = Vec::new();
    let mut insts: Vec<(ValueId, Inst)> = Vec::new();
    let mut next = 0u32;
    let arg = param.map(|ty| {
        value_types.push(ty);
        block_params.push(ValueId(next));
        next += 1;
        ValueId(next - 1)
    });
    let write_arg = if ref_to_int {
        let src = arg.expect("ref_to_int implies a parameter");
        value_types.push(MirType::I32);
        next += 1;
        insts.push((
            ValueId(next - 1),
            Inst::Convert {
                value: src,
                kind: ConvKind::RefToInt,
            },
        ));
        Some(ValueId(next - 1))
    } else {
        arg
    };
    if let Some(symbol) = writer {
        value_types.push(MirType::I32);
        next += 1;
        insts.push((
            ValueId(next - 1),
            Inst::PInvoke {
                import: symbol.into(),
                args: write_arg.map(|a| vec![a]).unwrap_or_default(),
            },
        ));
    }
    if newline {
        value_types.push(MirType::I32);
        next += 1;
        insts.push((
            ValueId(next - 1),
            Inst::PInvoke {
                import: "lamella_console_newline".into(),
                args: Vec::new(),
            },
        ));
    }
    Function {
        params: param.map(|p| vec![p]).unwrap_or_default(),
        ret: None,
        value_types,
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: block_params,
            insts,
            terminator: Some(Terminator::Return(None)),
        }],
    }
}

/// A synthesized MIR body for `System.Double.ToString()` (its `[RuntimeProvided]` placeholder). `this` is
/// a managed pointer to the `f64` value; load the 8-byte value from it and hand it to the runtime-support
/// `lamella_double_to_string`, which formats it (byte-identical to the interpreter's `format_double`) and
/// returns a GC-allocated `[len: u32][u16 units ...]` string. The object path rewrites the `PInvoke` to a
/// `CallNative` the linker resolves against `tools/runtime/runtime-support`. `this` is dead by the allocating call,
/// so nothing improper is a GC root there; the returned ObjectRef is rooted as the live result.
/// A synthesized MIR body for one of `System.BitConverter`'s bit-reinterpretation seams: the same
/// bits read as the other type of the same width, which is what `Double.NaN`'s own definition
/// (`Int64BitsToDouble(0x7FF8000000000000L)`) is written in terms of.
///
/// **IT GOES THROUGH MEMORY BECAUSE MIR HAS NO BITCAST, AND EVERY `Convert` KIND IS A VALUE
/// CONVERSION.** `ConvKind::LongToFloat64` computes the nearest `double` TO an integer -- for
/// `0x7FF8000000000000` that is about 9.2e18, not a NaN -- which is the opposite of what this asks.
/// A one-cell value type of the operand's width, written as one type and read back as the other, is
/// the reinterpretation; the cell is the same memory-backing an address-taken scalar local gets.
///
/// `width` comes from the DESTINATION rather than being passed, so the two halves of a pair cannot
/// be given different sizes: a 4-byte cell written with an `f64` would keep half the bits.
fn bit_reinterpret_body(from: MirType, to: MirType) -> Function {
    let cell = MirType::ValueType {
        handle: TypeHandle(0),
        refs: lamella_ir::RefWords::NONE,
        size: to.stack_slot_bytes(),
        align: 4,
    };
    Function {
        params: alloc::vec![from],
        ret: Some(to),
        value_types: alloc::vec![from, cell, MirType::I32, to],
        entry: BlockId(0),
        blocks: alloc::vec![BasicBlock {
            params: alloc::vec![ValueId(0)],
            insts: alloc::vec![
                (ValueId(1), Inst::InitStruct),
                (
                    ValueId(2),
                    Inst::FieldStore {
                        base: ValueId(1),
                        offset: 0,
                        value: ValueId(0),
                    },
                ),
                (
                    ValueId(3),
                    Inst::FieldLoad {
                        base: ValueId(1),
                        offset: 0,
                    },
                ),
            ],
            terminator: Some(Terminator::Return(Some(ValueId(3)))),
        }],
    }
}

/// `IntPtr.FromRawValue(long)` and `UIntPtr.FromRawValue(ulong)`: the native int is the 64-bit
/// value's low word. Every target this tier builds for lays a pointer out in 32 bits (the
/// resolver's `TargetLayout::ilp32()`), so the low word is the whole native int.
fn native_int_from_raw_body() -> Function {
    Function {
        params: alloc::vec![MirType::I64],
        ret: Some(MirType::NativeInt),
        value_types: alloc::vec![MirType::I64, MirType::I32, MirType::NativeInt],
        entry: BlockId(0),
        blocks: alloc::vec![BasicBlock {
            params: alloc::vec![ValueId(0)],
            insts: alloc::vec![
                (ValueId(1), Inst::Truncate { value: ValueId(0) }),
                (
                    ValueId(2),
                    Inst::Convert {
                        value: ValueId(1),
                        kind: ConvKind::ToNativeInt,
                    },
                ),
            ],
            terminator: Some(Terminator::Return(Some(ValueId(2)))),
        }],
    }
}

/// `IntPtr.ToRawValue` and `UIntPtr.ToRawValue`: the native int widened to 64 bits, sign-extended
/// for `IntPtr` (`signed`), whose value is `nint`, and zero-extended for `UIntPtr`, whose value
/// reads as unsigned (`nuint`).
fn native_int_to_raw_body(signed: bool) -> Function {
    Function {
        params: alloc::vec![MirType::NativeInt],
        ret: Some(MirType::I64),
        value_types: alloc::vec![MirType::NativeInt, MirType::I64],
        entry: BlockId(0),
        blocks: alloc::vec![BasicBlock {
            params: alloc::vec![ValueId(0)],
            insts: alloc::vec![(
                ValueId(1),
                Inst::Widen {
                    value: ValueId(0),
                    signed,
                },
            )],
            terminator: Some(Terminator::Return(Some(ValueId(1)))),
        }],
    }
}

/// `IntPtr.Size` and `UIntPtr.Size`: the pointer width of the target layout this tier builds every
/// value type against, the width `sizeof(IntPtr)` answers too.
fn native_int_size_body() -> Function {
    constant_i32_body(&[], i64::from(TargetLayout::ilp32().pointer_size))
}

/// The runtime-support symbol behind one `System.Decimal` seam, or `None` for a marked method of
/// that type which is not one of the eight.
///
/// Both archives export exactly these, from a module of their own so that they land in an archive
/// member of their own: a program that does no decimal arithmetic references none of the names and
/// the link never pulls the 96-bit kernel into the image.
fn decimal_seam_import(name: Option<&str>, params: usize) -> Option<&'static str> {
    match (name?, params) {
        ("DecAdd", 2) => Some("lamella_decimal_add"),
        ("DecSub", 2) => Some("lamella_decimal_subtract"),
        ("DecMul", 2) => Some("lamella_decimal_multiply"),
        ("DecDiv", 2) => Some("lamella_decimal_divide"),
        ("DecRem", 2) => Some("lamella_decimal_remainder"),
        ("Compare", 2) => Some("lamella_decimal_compare"),
        ("FromDouble", 1) => Some("lamella_decimal_from_double"),
        ("ToDouble", 1) => Some("lamella_decimal_to_double"),
        _ => None,
    }
}

/// The MIR slot an `int32` occupies when its ADDRESS is needed: a one-cell value type, which is the
/// same memory-backing an address-taken scalar local gets (`cil`'s `mem_elem` pre-pass). Only
/// `lamella_decimal_compare` needs one -- its `-1`/`0`/`1` is written through a pointer because its
/// RETURN carries the status.
const INT_OUT_CELL: MirType = MirType::ValueType {
    handle: TypeHandle(0),
    refs: lamella_ir::RefWords::NONE,
    size: 4,
    align: 4,
};

/// A synthesized MIR body for one `System.Decimal` seam: marshal the managed signature onto the
/// C ABI the two runtime-support archives export, then raise on the status it answers.
///
/// **THE CONTRACT IS THE ARCHIVES', NOT THIS FUNCTION'S.** A `Decimal` crosses as a POINTER to the
/// four inline words it already occupies -- `lo`, `mid`, `hi`, `flags`, 16 bytes in field
/// declaration order -- so every value-type argument becomes a `FieldAddr` at offset 0 of the
/// caller's own storage and no copy is made. Seven of the eight return an `i32` STATUS and write
/// their result through a trailing out pointer ONLY on success; `lamella_decimal_to_double` returns
/// its `double` directly, because it is the only one that cannot fail.
///
/// **THE STATUS BRANCH IS THE WHOLE REASON THIS IS NOT A ONE-LINE `PInvoke`.** A body that loaded
/// the destination unconditionally would read whatever it held on a fault, which for `1m / 0m` is
/// the zeroed buffer -- a `0` where .NET raises. The fault edge stores the exception's tag into the
/// in-flight word and returns, which is how every other raise on this tier reaches its caller.
///
/// The tag for a status comes from `exception_tag_for_name`, the SAME function a `catch` clause's
/// tag comes from, so `catch (DivideByZeroException)` matches by construction. The status numbering
/// is `lamella_decimal`'s own (`STATUS_OK`, `Fault::status`), read here as `1 = OverflowException`
/// and `2 = DivideByZeroException` -- the one place this tier spells it, mirroring the archives'.
///
/// `None` declines a result shape that is not the value type the seam writes into. Declining is
/// the LOUD outcome -- the seam stays unsynthesized, the census records it, and
/// [`BuildError::SilentSeamCallEdge`] refuses any build whose code calls it.
///
/// It takes MIR types rather than the signature it came from so that the STRUCTURE can be pinned by
/// a `cargo test` with no assembly to hand. The decode is the caller's, beside the placeholder
/// decision a failed one has to make.
fn decimal_seam_body(import: &str, param_types: Vec<MirType>, ret: MirType) -> Option<Function> {
    fn next(types: &mut Vec<MirType>, ty: MirType) -> ValueId {
        types.push(ty);
        ValueId((types.len() - 1) as u32)
    }

    let returns_double_directly = import == "lamella_decimal_to_double";

    let out_type = if returns_double_directly {
        None
    } else if import == "lamella_decimal_compare" {
        Some(INT_OUT_CELL)
    } else {
        matches!(ret, MirType::ValueType { .. }).then_some(ret)?.into()
    };

    let mut types = param_types.clone();
    let mut insts: Vec<(ValueId, Inst)> = Vec::new();
    let out_cell = out_type.map(|ty| {
        let id = next(&mut types, ty);
        insts.push((id, Inst::InitStruct));
        id
    });

    let mut args: Vec<ValueId> = Vec::new();
    for (index, ty) in param_types.iter().enumerate() {
        let value = ValueId(index as u32);
        if matches!(ty, MirType::ValueType { .. }) {
            let addr = next(&mut types, MirType::I32);
            insts.push((
                addr,
                Inst::FieldAddr {
                    base: value,
                    offset: 0,
                },
            ));
            args.push(addr);
        } else {
            args.push(value);
        }
    }
    if let Some(cell) = out_cell {
        let addr = next(&mut types, MirType::I32);
        insts.push((
            addr,
            Inst::FieldAddr {
                base: cell,
                offset: 0,
            },
        ));
        args.push(addr);
    }

    let call = next(&mut types, if returns_double_directly { ret } else { MirType::I32 });
    insts.push((
        call,
        Inst::PInvoke {
            import: import.into(),
            args,
        },
    ));

    let entry_params: Vec<ValueId> = (0..param_types.len() as u32).map(ValueId).collect();
    if returns_double_directly {
        return Some(Function {
            params: param_types,
            ret: Some(ret),
            value_types: types,
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: entry_params,
                insts,
                terminator: Some(Terminator::Return(Some(call))),
            }],
        });
    }

    const OK: u32 = 1;
    const FAULT: u32 = 2;
    const OVERFLOW: u32 = 3;
    const DIVIDE_BY_ZERO: u32 = 4;
    let cell = out_cell?;

    let (ok_value, fault_value, mut ok_insts) = if import == "lamella_decimal_compare" {
        let loaded = next(&mut types, MirType::I32);
        let zero = next(&mut types, MirType::I32);
        (
            loaded,
            zero,
            vec![(
                loaded,
                Inst::FieldLoad {
                    base: cell,
                    offset: 0,
                },
            )],
        )
    } else {
        (cell, cell, Vec::new())
    };
    if import == "lamella_decimal_compare" {
        insts.push((
            fault_value,
            Inst::ConstInt {
                ty: MirType::I32,
                value: 0,
            },
        ));
    }
    ok_insts.shrink_to_fit();

    let divide_by_zero_status = next(&mut types, MirType::I32);
    let is_divide_by_zero = next(&mut types, MirType::I32);
    let mut fault = |kind: cil::ImplicitFault| {
        let mut insts = Vec::new();
        cil::emit_exception_tag(kind.tag(), &mut types, &mut insts);
        BasicBlock {
            params: Vec::new(),
            insts,
            terminator: Some(Terminator::Return(Some(fault_value))),
        }
    };
    let overflow = fault(cil::ImplicitFault::OVERFLOW);
    let divide_by_zero = fault(cil::ImplicitFault::DIVIDE);

    Some(Function {
        params: param_types,
        ret: Some(ret),
        value_types: types,
        entry: BlockId(0),
        blocks: vec![
            BasicBlock {
                params: entry_params,
                insts,
                terminator: Some(Terminator::Branch {
                    cond: call,
                    if_true: BlockId(FAULT),
                    true_args: Vec::new(),
                    if_false: BlockId(OK),
                    false_args: Vec::new(),
                }),
            },
            BasicBlock {
                params: Vec::new(),
                insts: ok_insts,
                terminator: Some(Terminator::Return(Some(ok_value))),
            },
            BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        divide_by_zero_status,
                        Inst::ConstInt {
                            ty: MirType::I32,
                            value: 2,
                        },
                    ),
                    (
                        is_divide_by_zero,
                        Inst::Compare {
                            op: CmpOp::Eq,
                            lhs: call,
                            rhs: divide_by_zero_status,
                        },
                    ),
                ],
                terminator: Some(Terminator::Branch {
                    cond: is_divide_by_zero,
                    if_true: BlockId(DIVIDE_BY_ZERO),
                    true_args: Vec::new(),
                    if_false: BlockId(OVERFLOW),
                    false_args: Vec::new(),
                }),
            },
            overflow,
            divide_by_zero,
        ],
    })
}

/// A synthesized MIR body for `System.Single.ToString()`: `this` is a managed pointer to the `f32`.
/// It widens, as [`single_to_fixed_body`] does, because that is the path both backends already carry
/// a float through; the runtime narrows it again and formats at the float's own precision.
fn single_to_string_body() -> Function {
    Function {
        params: vec![MirType::ManagedPtr],
        ret: Some(MirType::ObjectRef),
        value_types: vec![
            MirType::ManagedPtr,
            MirType::F32,
            MirType::F64,
            MirType::ObjectRef,
        ],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0)],
            insts: vec![
                (
                    ValueId(1),
                    Inst::Load {
                        address: ValueId(0),
                        width: 4,
                        signed: false,
                    },
                ),
                (
                    ValueId(2),
                    Inst::Convert {
                        value: ValueId(1),
                        kind: ConvKind::Float32ToFloat64,
                    },
                ),
                (
                    ValueId(3),
                    Inst::PInvoke {
                        import: "lamella_single_to_string".into(),
                        args: vec![ValueId(2)],
                    },
                ),
            ],
            terminator: Some(Terminator::Return(Some(ValueId(3)))),
        }],
    }
}

fn double_to_string_body() -> Function {
    Function {
        params: vec![MirType::ManagedPtr],
        ret: Some(MirType::ObjectRef),
        value_types: vec![MirType::ManagedPtr, MirType::F64, MirType::ObjectRef],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0)],
            insts: vec![
                (
                    ValueId(1),
                    Inst::Load {
                        address: ValueId(0),
                        width: 8,
                        signed: false,
                    },
                ),
                (
                    ValueId(2),
                    Inst::PInvoke {
                        import: "lamella_double_to_string".into(),
                        args: vec![ValueId(1)],
                    },
                ),
            ],
            terminator: Some(Terminator::Return(Some(ValueId(2)))),
        }],
    }
}

/// A synthesized MIR body for `System.Double.ToFixed(value, decimals)` -- the fixed-point digit engine
/// behind the managed `"F"` and `"N"` specifiers.
///
/// STATIC, so there is no `this` and the two arguments arrive directly; contrast
/// [`double_to_string_body`], which loads its `f64` through a managed pointer. The runtime seam
/// `lamella_double_to_fixed` rounds the EXACT decimal value of the IEEE double half-to-even, which is
/// why `(2.005).ToString("F2")` is `"2.00"` -- the nearest double to 2.005 sits just below it, and a
/// scale-then-round would answer `"2.01"`.
///
/// **THE DEVICE HALF OF THIS SEAM HAS EXISTED IN `runtime-support` ALL ALONG, SHIM AND ALL.** Only
/// the backend body was missing, so a program calling it lowered the assembly's own placeholder and
/// got `null` back from a formatter that was linked and ready.
fn double_to_fixed_body() -> Function {
    Function {
        params: vec![MirType::F64, MirType::I32],
        ret: Some(MirType::ObjectRef),
        value_types: vec![MirType::F64, MirType::I32, MirType::ObjectRef],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0), ValueId(1)],
            insts: vec![(
                ValueId(2),
                Inst::PInvoke {
                    import: "lamella_double_to_fixed".into(),
                    args: vec![ValueId(0), ValueId(1)],
                },
            )],
            terminator: Some(Terminator::Return(Some(ValueId(2)))),
        }],
    }
}

/// A synthesized MIR body for `System.Double.ToExponential(value, precision, upper)` -- the E-notation
/// digit engine behind the managed `"E"`/`"e"` specifiers.
///
/// `upper` is a `bool` and arrives as an `I32`: MIR has no boolean type, and the CLI already widens a
/// `bool` argument to `int32` on the evaluation stack, so the seam takes the same word the caller
/// pushed. The runtime side reads it as "nonzero picks `E`".
fn double_to_exponential_body() -> Function {
    Function {
        params: vec![MirType::F64, MirType::I32, MirType::I32],
        ret: Some(MirType::ObjectRef),
        value_types: vec![
            MirType::F64,
            MirType::I32,
            MirType::I32,
            MirType::ObjectRef,
        ],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0), ValueId(1), ValueId(2)],
            insts: vec![(
                ValueId(3),
                Inst::PInvoke {
                    import: "lamella_double_to_exponential".into(),
                    args: vec![ValueId(0), ValueId(1), ValueId(2)],
                },
            )],
            terminator: Some(Terminator::Return(Some(ValueId(3)))),
        }],
    }
}

/// A synthesized MIR body for `System.Single.ToFixed(value, decimals)` -- the `f32` twin of
/// [`double_to_fixed_body`], which it reaches by WIDENING rather than by a seam of its own.
///
/// **THE WIDEN IS EXACT AND IT IS NOT A SHORTCUT.** Every `f32` is representable in `f64`, so the
/// real number is unchanged and a fixed-point rendering of it to the same decimal count is the same
/// text. corlib already argues this for the `C` and `P` specifiers in its own comment ("an f32 is a
/// subset of f64"), and the INTERPRETER's `single_to_fixed` is literally
/// `format!("{:.*}", decimals, f64::from(value))` -- so widening here does not approximate the
/// interpreter, it performs the same operation. The device seam handles NaN and the infinities
/// before formatting, exactly as the interpreter does, and a widened `f32` NaN or infinity is still
/// one.
///
/// THE SAME REASONING DOES NOT REACH `Single.ToString()`. The general form is shortest-round-trip at
/// the SOURCE type's precision -- 7 significant digits for a float against 17 for a double -- so
/// `3000000000f` renders as `"3E+09"` where the double holding the same value renders as
/// `"3000000000"`. Widening cannot express that difference, because the two renderings differ in
/// how many digits are asked for and not in the value. It has an `f32` formatter of its own, in
/// [`single_to_string_body`].
fn single_to_fixed_body() -> Function {
    Function {
        params: vec![MirType::F32, MirType::I32],
        ret: Some(MirType::ObjectRef),
        value_types: vec![
            MirType::F32,
            MirType::I32,
            MirType::F64,
            MirType::ObjectRef,
        ],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0), ValueId(1)],
            insts: vec![
                (
                    ValueId(2),
                    Inst::Convert {
                        value: ValueId(0),
                        kind: ConvKind::Float32ToFloat64,
                    },
                ),
                (
                    ValueId(3),
                    Inst::PInvoke {
                        import: "lamella_double_to_fixed".into(),
                        args: vec![ValueId(2), ValueId(1)],
                    },
                ),
            ],
            terminator: Some(Terminator::Return(Some(ValueId(3)))),
        }],
    }
}

/// A synthesized MIR body for `System.Single.ToExponential(value, precision, upper)` -- the `f32`
/// twin of [`double_to_exponential_body`], reached by the same exact widen
/// ([`single_to_fixed_body`] carries the argument for why that is not an approximation).
fn single_to_exponential_body() -> Function {
    Function {
        params: vec![MirType::F32, MirType::I32, MirType::I32],
        ret: Some(MirType::ObjectRef),
        value_types: vec![
            MirType::F32,
            MirType::I32,
            MirType::I32,
            MirType::F64,
            MirType::ObjectRef,
        ],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0), ValueId(1), ValueId(2)],
            insts: vec![
                (
                    ValueId(3),
                    Inst::Convert {
                        value: ValueId(0),
                        kind: ConvKind::Float32ToFloat64,
                    },
                ),
                (
                    ValueId(4),
                    Inst::PInvoke {
                        import: "lamella_double_to_exponential".into(),
                        args: vec![ValueId(3), ValueId(1), ValueId(2)],
                    },
                ),
            ],
            terminator: Some(Terminator::Return(Some(ValueId(4)))),
        }],
    }
}

/// A synthesized MIR body for `System.Double.ParseValid(string)` -- the decimal-to-nearest-`f64`
/// rounding behind the managed `Double.Parse` and `TryParse`.
///
/// STATIC and single-argument: the managed string arrives as the only parameter and goes straight to
/// the runtime seam, which trims, drops group separators, recognizes the .NET specials and rounds
/// with the same `from_str` the interpreter uses.
///
/// UNLIKE THE FORMAT SEAMS THIS ONE DOES NOT ALLOCATE -- it takes a reference and returns a number --
/// so it is NOT a safepoint, is not on `STRING_ALLOCATING_SEAMS`, and its runtime half carries no
/// `anchor_seam_shim!`. The receiver is dead by the call and nothing improper can be a root there.
///
/// Unsynthesized, this lowered the assembly's placeholder `return 0`, so on this tier
/// `Double.Parse("1.5")` was 0 and so was every string a program parsed -- silently, because zero is
/// what a great deal of real input legitimately produces.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn double_parse_body() -> Function {
    Function {
        params: vec![MirType::ObjectRef],
        ret: Some(MirType::F64),
        value_types: vec![MirType::ObjectRef, MirType::F64],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0)],
            insts: vec![(
                ValueId(1),
                Inst::PInvoke {
                    import: "lamella_double_parse".into(),
                    args: vec![ValueId(0)],
                },
            )],
            terminator: Some(Terminator::Return(Some(ValueId(1)))),
        }],
    }
}

/// A synthesized MIR body for `System.Single.ParseValid(string)` -- the `f32` twin of
/// [`double_parse_body`], and a SEPARATE runtime seam rather than a narrowed `f64`.
///
/// Parsing to `f64` and narrowing rounds TWICE, and the two roundings do not compose: a decimal
/// exactly between two `f32` values can round to an `f64` that then rounds the other way. The
/// interpreter parses `f32` directly for that reason and so does the seam this calls.
///
/// This is the opposite disposition from the FORMAT seams, where widening `f32` to `f64` is exact
/// and one implementation serves both. Widening is lossless; narrowing is not, and which direction a
/// seam travels decides whether it may share.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn single_parse_body() -> Function {
    Function {
        params: vec![MirType::ObjectRef],
        ret: Some(MirType::F32),
        value_types: vec![MirType::ObjectRef, MirType::F32],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0)],
            insts: vec![(
                ValueId(1),
                Inst::PInvoke {
                    import: "lamella_single_parse".into(),
                    args: vec![ValueId(0)],
                },
            )],
            terminator: Some(Terminator::Return(Some(ValueId(1)))),
        }],
    }
}

/// A synthesized MIR body for `System.Char.ToString()` (its `[RuntimeProvided]` placeholder). `this` is a
/// managed pointer to the `char`; load the code unit and hand it to the runtime-support
/// `lamella_char_to_string`, which allocates a one-unit `[len][u16]` string. Like `Double.ToString`, the
/// object path turns the `PInvoke` into a linker-resolved `CallNative`.
fn char_to_string_body() -> Function {
    Function {
        params: vec![MirType::ManagedPtr],
        ret: Some(MirType::ObjectRef),
        value_types: vec![MirType::ManagedPtr, MirType::I32, MirType::ObjectRef],
        entry: BlockId(0),
        blocks: vec![BasicBlock {
            params: vec![ValueId(0)],
            insts: vec![
                (
                    ValueId(1),
                    Inst::Load {
                        address: ValueId(0),
                        width: 2,
                        signed: false,
                    },
                ),
                (
                    ValueId(2),
                    Inst::PInvoke {
                        import: "lamella_char_to_string".into(),
                        args: vec![ValueId(1)],
                    },
                ),
            ],
            terminator: Some(Terminator::Return(Some(ValueId(2)))),
        }],
    }
}

/// What the `[RuntimeProvided]` SYNTHESIS TABLE ([`synthesized_seam_body`]) produced for one marked
/// method. The three cases are what the seam census reports on
/// ([`LibraryBuildReport::unsynthesized_seams`]), and they differ in one property: whether a caller
/// can tell the seam is missing.
enum SeamEmission {
    /// A real body -- this build backs the seam, and it is not a gap at all.
    Synthesized(Function),
    /// A TRAP body: the gap is loud. Reaching it faults instead of answering.
    Trap(Function),
    /// Nothing: the assembly's own placeholder body lowers as written, so the seam answers a
    /// constant and the caller cannot tell.
    Placeholder,
}

/// The `System.Console` output overloads: a body that formats + writes the argument over the device
/// console seam, or `None` for an overload this table does not back (the managed `decimal` forms,
/// which have real bodies). Routed by the parameter's EXACT signature type -- `int` vs `uint`, `long`
/// vs `ulong` differ only in signedness, which the MIR type collapses, so the sink symbol is what
/// distinguishes them.
///
/// `Write` and `WriteLine` come in PAIRS, differing only in the trailing newline, and the pairing is
/// a test rather than a convention: four `Write` overloads were missing here while their `WriteLine`
/// twins were present, so `Console.Write(true)` and `Console.Write(1L)` compiled to the corlib
/// placeholder and printed NOTHING -- on the program's primary observable, which is how a user
/// diagnoses everything else.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn console_seam_body(name: Option<&str>, params: &[SigType]) -> Option<Function> {
    let s = |sym| Some(sym);
    match (name, params) {
    (Some("WriteLine"), []) => Some(console_body(None, false, None, true)),
    (Some("Write"), [SigType::String]) => Some(console_body(
        Some(MirType::ObjectRef),
        true,
        s("lamella_console_write"),
        false,
    )),
    (Some("WriteLine"), [SigType::String]) => Some(console_body(
        Some(MirType::ObjectRef),
        true,
        s("lamella_console_write"),
        true,
    )),
    (Some("Write"), [SigType::I4]) => Some(console_body(
        Some(MirType::I32),
        false,
        s("lamella_console_write_i32"),
        false,
    )),
    (Some("WriteLine"), [SigType::I4]) => Some(console_body(
        Some(MirType::I32),
        false,
        s("lamella_console_write_i32"),
        true,
    )),
    (Some("Write"), [SigType::U4]) => Some(console_body(
        Some(MirType::I32),
        false,
        s("lamella_console_write_u32"),
        false,
    )),
    (Some("WriteLine"), [SigType::U4]) => Some(console_body(
        Some(MirType::I32),
        false,
        s("lamella_console_write_u32"),
        true,
    )),
    (Some("Write"), [SigType::Char]) => Some(console_body(
        Some(MirType::I32),
        false,
        s("lamella_console_write_char"),
        false,
    )),
    (Some("WriteLine"), [SigType::Char]) => Some(console_body(
        Some(MirType::I32),
        false,
        s("lamella_console_write_char"),
        true,
    )),
    (Some("Write"), [SigType::Boolean]) => Some(console_body(
        Some(MirType::I32),
        false,
        s("lamella_console_write_bool"),
        false,
    )),
    (Some("WriteLine"), [SigType::Boolean]) => Some(console_body(
        Some(MirType::I32),
        false,
        s("lamella_console_write_bool"),
        true,
    )),
    (Some("Write"), [SigType::I8]) => Some(console_body(
        Some(MirType::I64),
        false,
        s("lamella_console_write_i64"),
        false,
    )),
    (Some("WriteLine"), [SigType::I8]) => Some(console_body(
        Some(MirType::I64),
        false,
        s("lamella_console_write_i64"),
        true,
    )),
    (Some("Write"), [SigType::U8]) => Some(console_body(
        Some(MirType::I64),
        false,
        s("lamella_console_write_u64"),
        false,
    )),
    (Some("WriteLine"), [SigType::U8]) => Some(console_body(
        Some(MirType::I64),
        false,
        s("lamella_console_write_u64"),
        true,
    )),
        _ => None,
    }
}

/// The MIR types of a CLOSED-LIST seam's parameters, or `None` when one of them does not type.
///
/// Every caller sits behind a table that names its method by hand (`net_seam_import`,
/// `thread_seam_import`, `monitor_seam_import`, `Thread.StartThread`), so the one shape
/// `mir_type` refuses -- an instantiation of a value type -- cannot reach a signature here. It is
/// threaded anyway rather than unwrapped, because **a refusal a caller maps to a default is not a
/// refusal**, and that is the shape this tier has now paid for five times.
///
/// Declining to synthesize is the LOUD outcome, not a quiet one: the seam census records the method
/// as unsynthesized, and [`BuildError::SilentSeamCallEdge`] then refuses any build whose code calls
/// it. So an untypable seam becomes a named row and, if reachable, a failed build.
fn seam_param_types<'x>(
    parameters: &[SigType],
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> Option<Vec<MirType>> {
    parameters
        .iter()
        .map(|p| mir_type(p, assembly, None, references).ok())
        .collect()
}

#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn native_seam_body(
    assembly: &Assembly<'_>,
    owner: &lamella_metadata::TypeName<'_>,
    method: &lamella_metadata::Method<'_>,
    signature: &lamella_metadata::MethodSig,
) -> Option<SeamEmission> {
    if !assembly.is_core_library() {
        return None;
    }
    if (owner.namespace, owner.name) == ("System", "Exception") {
        if method.flags() & 7 != 1 || method.is_static() || method.is_virtual()
            || !signature.has_this || signature.explicit_this || signature.is_vararg
            || signature.generic_param_count != 0 || !signature.parameters.is_empty()
            || !signature.required_modifiers.is_empty() || !assembly.is_runtime_provided(method.token())
        {
            return None;
        }
        match (method.name()?, &signature.return_type) {
            ("RuntimeMessage", SigType::String) => {}
            ("RuntimeInnerException", SigType::Class(ty))
                if *ty == assembly.find_type("System", "Exception")?.token() => {}
            _ => return None,
        }
        // Native exceptions have fields even when an instruction raised
        // them. A null result directs the managed getters to those fields.
        let (mut mb, _) = MirBuilder::new(&[MirType::ObjectRef]);
        let null = mb.emit(MirType::ObjectRef, cil::zero_inst(MirType::ObjectRef));
        mb.ret(null);
        return Some(SeamEmission::Synthesized(mb.finish(Some(MirType::ObjectRef))));
    }
    if gc::required(assembly, owner, method, Some(signature)) {
        return gc::body(assembly, method, signature).map(SeamEmission::Synthesized);
    }
    if owner.namespace == "System.Threading" && matches!(owner.name, "Thread" | "Monitor") {
        if !method.is_static() || method.is_virtual() || signature.has_this || signature.explicit_this
            || signature.is_vararg || signature.generic_param_count != 0
            || !signature.required_modifiers.is_empty() || !assembly.is_runtime_provided(method.token())
        {
            return None;
        }
        let params = signature.parameters.as_slice();
        let lock = &[MirType::ObjectRef, MirType::I32][..];
        // The scheduler keeps one answer for each thread: how its last wait with a time ended.
        let (import, types, returns_value) = match (owner.name, method.name()?, params, &signature.return_type) {
            ("Thread", "JoinThreadTimeout", [SigType::I4, SigType::I4], SigType::Void) => {
                ("lamella_thread_join_timeout", &[MirType::I32; 2][..], false)
            }
            ("Monitor", "TryEnterLockTimeout", [SigType::Object, SigType::I4], SigType::Void) => {
                ("lamella_monitor_try_enter_timeout", lock, false)
            }
            ("Monitor", "WaitLockTimeout", [SigType::Object, SigType::I4], SigType::Void) => {
                let body = monitor_owner_only_body(lock, "lamella_monitor_wait_timeout", SeamTarget::Library);
                return Some(SeamEmission::Synthesized(body));
            }
            ("Thread", "JoinTimedOut", [], SigType::Boolean) | ("Monitor", "WaitTimedOut", [], SigType::Boolean) => {
                ("lamella_thread_join_timed_out", &[][..], true)
            }
            _ => return None,
        };
        return Some(SeamEmission::Synthesized(runtime_seam_body(
            types, params, returns_value, false, import,
        )));
    }
    reflection::seam(assembly, owner, method, signature)
}

/// Programs and libraries pass exception objects to one another. Only a
/// library supplies the native entry points that its callers import.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SeamTarget {
    Flat,
    Program,
    Library,
}

/// THE `[RuntimeProvided]` SYNTHESIS TABLE: the body this backend supplies for a marked method whose
/// real one lives in the runtime, or [`SeamEmission::Placeholder`] when it supplies none.
///
/// Factored out of the lowering loop so it can be asked WITHOUT lowering an assembly -- the caller
/// audit needs "would this seam be synthesized?" for a REFERENCE's method, and a second copy of the
/// answer is the one thing that must not exist (a seam the audit thinks is synthesized and the
/// emission leaves a placeholder is exactly the silent wrong answer the audit is for).
#[allow(clippy::too_many_lines)]
fn synthesized_seam_body<'a>(
    assembly: &'a Assembly<'a>,
    references: &[&'a Assembly<'a>],
    type_name: &lamella_metadata::TypeName<'a>,
    method: &lamella_metadata::Method<'a>,
    signature: &Option<lamella_metadata::MethodSig>,
    target: SeamTarget,
) -> SeamEmission {
    let params = signature.as_ref().map_or(0, |sig| sig.parameters.len());
    if assembly.is_core_library()
        && signature.as_ref().is_some_and(|sig| crate::resolver::value_type_equals(*type_name, method.name(), sig))
    {
        return SeamEmission::Synthesized(value_equals::dispatch());
    }
    if (type_name.namespace, type_name.name, method.name())
        == ("System.Runtime.CompilerServices", "RuntimeHelpers", Some("get_OffsetToStringData"))
        && signature.as_ref().is_some_and(|sig| {
            !sig.has_this && !sig.explicit_this && !sig.is_vararg && sig.generic_param_count == 0
                && sig.parameters.is_empty() && sig.return_type == SigType::I4
                && sig.required_modifiers.is_empty()
        })
    {
        // The length word precedes the UTF-16 units. Byte-encoded storage has no such address.
        return if crate::stringgen::STORAGE_IS_BYTES {
            SeamEmission::Trap(deferred_trap_body())
        } else {
            SeamEmission::Synthesized(constant_i32_body(&[], 4))
        };
    }
    if (type_name.namespace, type_name.name, method.name()) == ("System", "String", Some(".ctor"))
        && signature.as_ref().is_some_and(|sig| {
            sig.has_this && sig.return_type == SigType::Void
                && crate::resolver::string_ctor_form(&sig.parameters) == Some(cil::StringCtorForm::Repeat)
        })
    {
        return repeat_string_body((target != SeamTarget::Flat).then_some(assembly))
            .map_or(SeamEmission::Placeholder, SeamEmission::Synthesized);
    }
    if let Some(func) = synthesize_runtime_reader(
        type_name.namespace,
        type_name.name,
        method.name(),
        params,
        (target != SeamTarget::Flat).then_some(assembly),
    ) {
        return SeamEmission::Synthesized(func);
    }
    if let Some(func) =
        synthesize_type_seam(assembly, type_name.namespace, type_name.name, method.name(), params)
    {
        return SeamEmission::Synthesized(func);
    }
    if (type_name.namespace, type_name.name) == ("System.Reflection", "MemberInfo")
        && method.name() == Some("get_Name")
        && params == 0
    {
        return member_name_emission(type_object_class_handle(assembly));
    }
    if (type_name.namespace, type_name.name) == ("System", "Object")
        && method.name() == Some("ToString")
        && params == 0
    {
        return SeamEmission::Synthesized(Function {
            params: vec![MirType::ObjectRef],
            ret: Some(MirType::ObjectRef),
            value_types: vec![MirType::ObjectRef, MirType::I32, MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![
                    (
                        ValueId(1),
                        Inst::LoadTypeDesc {
                            object: ValueId(0),
                        },
                    ),
                    (
                        ValueId(2),
                        Inst::TypeName {
                            descriptor: ValueId(1),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(2)))),
            }],
        });
    }
    if (type_name.namespace, type_name.name) == ("System", "Object")
        && method.name() == Some("GetType")
        && params == 0
    {
        let string = assembly
            .type_defs()
            .find(|type_def| {
                assembly
                    .type_token_name(type_def.token())
                    .is_some_and(|n| n.namespace == "System" && n.name == "String")
            })
            .map(|type_def| TypeHandle(type_def.token().0));
        return SeamEmission::Synthesized(synthesize_object_get_type(string, type_object_class_handle(assembly)));
    }
    if (type_name.namespace, type_name.name) == ("System", "Object")
        && method.name() == Some("ReferenceEquals")
        && matches!(
            signature.as_ref().map(|sig| sig.parameters.as_slice()),
            Some([SigType::Object, SigType::Object])
        )
    {
        return SeamEmission::Synthesized(reference_equals_body());
    }
    if (type_name.namespace, type_name.name) == ("System", "Object")
        && method.name() == Some("MemberwiseClone")
        && signature.as_ref().is_some_and(|sig| {
            sig.has_this
                && !sig.explicit_this
                && !sig.is_vararg
                && sig.generic_param_count == 0
                && sig.parameters.is_empty()
                && matches!(sig.return_type, SigType::Object)
        })
    {
        return SeamEmission::Synthesized(object_memberwise_clone_body());
    }
    if (type_name.namespace, type_name.name) == ("System", "Console") {
        let params = signature
            .as_ref()
            .map(|s| s.parameters.as_slice())
            .unwrap_or(&[]);
        if let Some(func) = console_seam_body(method.name(), params) {
            return SeamEmission::Synthesized(func);
        }
    }
    if (type_name.namespace, type_name.name) == ("Lamella.Runtime", "Clock") {
        let params = signature
            .as_ref()
            .map(|s| s.parameters.as_slice())
            .unwrap_or(&[]);
        if let Some(func) = clock_seam_body(method.name(), params) {
            return SeamEmission::Synthesized(func);
        }
    }
    if (type_name.namespace, type_name.name) == ("System", "Environment") {
        let params = signature
            .as_ref()
            .map(|s| s.parameters.as_slice())
            .unwrap_or(&[]);
        if let Some(func) = environment_seam_body(method.name(), params) {
            return SeamEmission::Synthesized(func);
        }
    }
    if (type_name.namespace, type_name.name) == ("System", "Math") {
        let params = signature
            .as_ref()
            .map(|s| s.parameters.as_slice())
            .unwrap_or(&[]);
        if let Some(func) = math_seam_body(method.name(), params) {
            return SeamEmission::Synthesized(func);
        }
    }
    if (type_name.namespace, type_name.name) == ("System", "Double") {
        let core = match (method.name(), params) {
            (Some("ToString"), 0) => Some(double_to_string_body()),
            (Some("ToFixed"), 2) => Some(double_to_fixed_body()),
            (Some("ToExponential"), 3) => Some(double_to_exponential_body()),
            (Some("ParseValid"), 1) => Some(double_parse_body()),
            _ => None,
        };
        if let Some(body) = core {
            return SeamEmission::Synthesized(body);
        }
    }
    if (type_name.namespace, type_name.name) == ("System", "Single") {
        let core = match (method.name(), params) {
            (Some("ToString"), 0) => Some(single_to_string_body()),
            (Some("ToFixed"), 2) => Some(single_to_fixed_body()),
            (Some("ToExponential"), 3) => Some(single_to_exponential_body()),
            (Some("ParseValid"), 1) => Some(single_parse_body()),
            _ => None,
        };
        if let Some(body) = core {
            return SeamEmission::Synthesized(body);
        }
    }
    if (type_name.namespace, type_name.name) == ("System", "Char")
        && method.name() == Some("ToString")
        && params == 0
    {
        return SeamEmission::Synthesized(char_to_string_body());
    }
    if type_name.namespace == "System" && matches!(type_name.name, "Delegate" | "MulticastDelegate") {
        let body = match (type_name.name, method.name(), params) {
            ("Delegate", Some("Combine"), 2) => Some(delegate_combine_body()),
            ("Delegate", Some("Remove"), 2) => Some(delegate_remove_body()),
            ("Delegate", Some("op_Equality"), 2) | (_, Some("Equals"), 1) => {
                Some(delegates::equality(false))
            }
            ("Delegate", Some("op_Inequality"), 2) => Some(delegates::equality(true)),
            (_, Some("GetHashCode"), 0) => Some(delegates::hash_code()),
            ("Delegate", Some("Clone"), 0) => Some(delegates::clone_delegate()),
            _ => None,
        };
        if let Some(body) = body {
            return SeamEmission::Synthesized(body);
        }
    }
    if matches!((type_name.namespace, type_name.name), ("System", "IntPtr" | "UIntPtr")) {
        let raw = |ty: &SigType| matches!(ty, SigType::I8 | SigType::U8);
        match (method.name(), params) {
            (Some("FromRawValue"), 1) if signature.as_ref().is_some_and(|sig| raw(&sig.parameters[0])) => {
                return SeamEmission::Synthesized(native_int_from_raw_body());
            }
            (Some("ToRawValue"), 1) if signature.as_ref().is_some_and(|sig| raw(&sig.return_type)) => {
                return SeamEmission::Synthesized(native_int_to_raw_body(type_name.name == "IntPtr"));
            }
            (Some("get_Size"), 0)
                if signature.as_ref().is_some_and(|sig| !sig.has_this && sig.return_type == SigType::I4) =>
            {
                return SeamEmission::Synthesized(native_int_size_body());
            }
            _ => {}
        }
    }
    if (type_name.namespace, type_name.name) == ("System", "BitConverter") {
        let bits = match (method.name(), params) {
            (Some("Int64BitsToDouble"), 1) => Some((MirType::I64, MirType::F64)),
            (Some("DoubleToInt64Bits"), 1) => Some((MirType::F64, MirType::I64)),
            (Some("Int32BitsToSingle"), 1) => Some((MirType::I32, MirType::F32)),
            (Some("SingleToInt32Bits"), 1) => Some((MirType::F32, MirType::I32)),
            _ => None,
        };
        if let Some((from, to)) = bits {
            return SeamEmission::Synthesized(bit_reinterpret_body(from, to));
        }
    }
    if (type_name.namespace, type_name.name) == ("System", "Decimal") {
        if let Some(import) = decimal_seam_import(method.name(), params) {
            if let Some(sig) = signature {
                let decoded = seam_param_types(&sig.parameters, assembly, references)
                    .zip(mir_type(&sig.return_type, assembly, None, references).ok());
                if let Some((param_types, ret)) = decoded {
                    if let Some(body) = decimal_seam_body(import, param_types, ret) {
                        return SeamEmission::Synthesized(body);
                    }
                }
                return SeamEmission::Placeholder;
            }
        }
    }
    if (type_name.namespace, type_name.name) == ("Lamella.Hardware", "Mmio") {
        let mmio_body = match (method.name(), params) {
            (Some("Read8"), 1) => Some(mmio_read_body(1)),
            (Some("Read16"), 1) => Some(mmio_read_body(2)),
            (Some("Read32"), 1) => Some(mmio_read_body(4)),
            (Some("Write8"), 2) => Some(mmio_write_body(1)),
            (Some("Write16"), 2) => Some(mmio_write_body(2)),
            (Some("Write32"), 2) => Some(mmio_write_body(4)),
            _ => None,
        };
        if let Some(body) = mmio_body {
            return SeamEmission::Synthesized(body);
        }
    }
    if (type_name.namespace, type_name.name) == ("Lamella.Hardware", "BoardBuses") {
        let params = signature
            .as_ref()
            .map(|s| s.parameters.as_slice())
            .unwrap_or(&[]);
        if let Some(func) = board_buses_seam_body(method.name(), params) {
            return SeamEmission::Synthesized(func);
        }
    }
    if (type_name.namespace, type_name.name) == ("System", "Buffer") {
        let core = match (method.name(), params) {
            (Some("ByteLengthInternal"), 1) => Some(buffer_byte_length_body()),
            (Some("BlockCopyInternal"), 5) => Some(buffer_block_copy_body()),
            _ => None,
        };
        if let Some(body) = core {
            return SeamEmission::Synthesized(body);
        }
    }
    if assembly.is_core_library()
        && (type_name.namespace, type_name.name) == ("Lamella.Runtime", "ArrayAccess")
        && let Some(sig) = signature.as_ref()
        && !sig.has_this && !sig.explicit_this && !sig.is_vararg && sig.generic_param_count == 0
    {
        match (method.name(), sig.parameters.as_slice(), &sig.return_type) {
            (Some("ElementType"), [SigType::Class(_)], SigType::Class(_)) => {
                return SeamEmission::Synthesized(array_element_type_body(
                    type_object_class_handle(assembly),
                ));
            }
            (Some("CanWriteAs"), [SigType::Class(_), SigType::Class(_)], SigType::Boolean) => {
                return SeamEmission::Synthesized(array_can_write_as_body());
            }
            (Some("GetFlatValue"), [SigType::Class(_), SigType::I4], SigType::Object) => {
                return SeamEmission::Synthesized(array_value_read(ArrayShape::AnyRank));
            }
            (Some("SetFlatValue"), [SigType::Class(_), SigType::Object, SigType::I4], SigType::Void) => {
                return SeamEmission::Synthesized(array_value_write(ArrayShape::AnyRank));
            }
            _ => {}
        }
    }
    if (type_name.namespace, type_name.name) == ("System", "Array") {
        let core = match (method.name(), params) {
            (Some("CopyCore"), 5) => Some(array_copy_core_body()),
            (Some("ClearCore"), 3) => Some(array_clear_core_body()),
            (Some("get_Rank"), 0) => Some(array_rank_body()),
            (Some("GetValue"), 1) => Some(array_get_value_body()),
            (Some("SetValue"), 2) => Some(array_set_value_body()),
            (Some("Clone"), 0) => Some(array_clone_body()),
            (Some("GetLength"), 1) => Some(array_get_length_body()),
            _ => None,
        };
        if let Some(body) = core {
            return SeamEmission::Synthesized(body);
        }
    }
    if let Some(import) =
        net_seam_import(type_name.namespace, type_name.name, method.name())
    {
        if let Some(sig) = &signature {
            let Some(param_types) = seam_param_types(&sig.parameters, assembly, references)
            else {
                return SeamEmission::Trap(deferred_trap_body());
            };
            return SeamEmission::Synthesized(runtime_seam_body(
                &param_types,
                &sig.parameters,
                !matches!(sig.return_type, SigType::Void),
                net_seam_folds_buffer(method.name()),
                import,
            ));
        }
    }
    // StartThread supplies the code address of ThreadEntry and its managed
    // argument. GetCurrentThread also handles threads with no Start call.
    if (type_name.namespace, type_name.name) == ("System.Threading", "Thread")
        && method.name() == Some("GetCurrentThread")
    {
        let reset = find_method_rid(assembly, "System.Threading", "Thread", "ResetFinalizerThread");
        return SeamEmission::Synthesized(thread_current_body(reset));
    }
    if (type_name.namespace, type_name.name) == ("System.Threading", "Thread")
        && method.name() == Some("StartThread")
    {
        if let (Some(sig), Some(entry_rid)) = (
            &signature,
            find_method_rid(assembly, "System.Threading", "Thread", "ThreadEntry"),
        ) {
            let Some(param_types) = seam_param_types(&sig.parameters, assembly, references)
            else {
                return SeamEmission::Trap(deferred_trap_body());
            };
            return SeamEmission::Synthesized(thread_start_body(&param_types, entry_rid));
        }
    }
    if let Some(import) =
        thread_seam_import(type_name.namespace, type_name.name, method.name())
    {
        if let Some(sig) = &signature {
            let Some(param_types) = seam_param_types(&sig.parameters, assembly, references)
            else {
                return SeamEmission::Trap(deferred_trap_body());
            };
            return SeamEmission::Synthesized(runtime_seam_body(
                &param_types,
                &sig.parameters,
                !matches!(sig.return_type, SigType::Void),
                false,
                import,
            ));
        }
    }
    if let Some(import) =
        monitor_seam_import(type_name.namespace, type_name.name, method.name())
    {
        if let Some(sig) = &signature {
            let Some(param_types) = seam_param_types(&sig.parameters, assembly, references)
            else {
                return SeamEmission::Trap(deferred_trap_body());
            };
            if matches!(method.name(), Some("ExitLock" | "WaitLock" | "PulseLock" | "PulseAllLock")) {
                return SeamEmission::Synthesized(monitor_owner_only_body(&param_types, import, target));
            }
            return SeamEmission::Synthesized(runtime_seam_body(
                &param_types,
                &sig.parameters,
                !matches!(sig.return_type, SigType::Void),
                false,
                import,
            ));
        }
    }
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    if target == SeamTarget::Library
        && let Some(sig) = signature
        && let Some(emission) = native_seam_body(assembly, type_name, method, sig)
    {
        return emission;
    }
    if (type_name.namespace, type_name.name) == ("System", "Array") {
        return SeamEmission::Trap(deferred_trap_body());
    }
    // Without a scheduler call, the managed wrappers would report success even
    // if the thread was still running or the monitor had never been pulsed.
    if timed_seam_placeholder_lies(type_name.namespace, type_name.name, method.name()) {
        return SeamEmission::Trap(deferred_trap_body());
    }
    if split_core_placeholder_lies(type_name.namespace, type_name.name, method.name()) {
        return SeamEmission::Trap(deferred_trap_body());
    }
    // A lookup without a linked program has no metadata to read.
    if matches!(
        (type_name.namespace, type_name.name, method.name(), params),
        ("System.Reflection", "MemberInfo", Some("GetCustomAttributes"), 1)
            | ("System.Reflection", "MemberInfo", Some("get_DeclaringType"), 0)
            | ("System.Reflection", "MethodBase", Some("ParametersAre"), 1)
            | ("System.Reflection", "Module", Some("get_Assembly"), 0)
            | ("System.Reflection", "Module", Some("GetCustomAttributes"), 1)
            | ("System.Reflection", "RuntimeAssembly", Some("GetEntryPointCore"), 0)
            | ("System.Reflection", "RuntimeAssembly", Some("GetCustomAttributesCore"), 1)
            | ("System.Reflection", "RuntimeAssembly" | "Module", Some("GetCustomAttributesCore" | "IsDefinedCore"), 2)
            | ("System", "RuntimeType", Some("get_Assembly" | "get_Module"), 0)
            | ("System", "RuntimeType", Some("GetMethods"), 1)
            | ("System", "RuntimeType", Some("MethodsNamed"), 2)
            | ("System", "RuntimeType", Some("GetFields"), 1)
            | ("System", "RuntimeType", Some("FieldsNamed"), 2)
            | ("System", "Type", Some("GetAccessorPairs"), 2)
            | ("System", "Type", Some("GetPropertyRow" | "GetEventRow"), 1)
    )
        || slot_seam_placeholder_misleads(type_name.namespace, type_name.name, method.name(), params)
    {
        return SeamEmission::Trap(deferred_trap_body());
    }
    SeamEmission::Placeholder
}

/// These private methods implement object creation, enum boxing, reflection lookups,
/// field access and invocation. If the image lacks the operation, a placeholder could
/// return null, skip a write or omit a call. The method traps instead.
///
/// `Activator.CreateInstance<T>()` is with them, though it is public. Its placeholder returns
/// `default(T)`, which is null for every class, and what it does depends on `T`, so no one body of the
/// class library can do it.
///
/// A program reaches each core only through its managed member, and no program can name a private
/// core, so a program's own build sees no call into it. The class library's own call into the core
/// is an edge [`refuses_a_direct_call`] counts, so the linked build refuses a program whose
/// dead-strip keeps that call, naming the member and the core, as it refuses one that reaches a
/// placeholder. A build that makes no reach walk, as the differential harness's runners make none,
/// meets the trap.
fn split_core_placeholder_lies(namespace: &str, type_name: &str, method: Option<&str>) -> bool {
    matches!(
        (namespace, type_name, method),
        ("System", "Activator", Some("CreateInstance" | "CreateInstanceCore"))
            | ("System", "Enum", Some("ToObjectCore"))
            | ("System", "Type", Some("GetConstructorCore"))
            | ("System.Reflection", "FieldInfo", Some("GetValueCore" | "SetValueCore"))
            | ("System.Reflection", "MethodBase", Some("FirstMisfit" | "InvokeCore"))
            | ("System.Reflection", "ConstructorInfo", Some("ConstructCore"))
            | (
                "System.Reflection",
                "RuntimeAssembly",
                Some("GetFullNameCore" | "GetTypeCore" | "GetTypesCore")
            )
    )
}

/// Whether a DIRECT call to the `[RuntimeProvided]` seam `method` of `type_name` -- a `call` naming
/// it, or `ldftn` taking its address -- is refused at build, given whether this build left it as its
/// placeholder. Both halves of the caller audit ask this one question, [`silent_seam_call_edges`] of
/// a seam the assembly declares itself and [`imported_silent_seams`] of a reference's, so a seam is
/// refused alike whichever assembly declares it:
///
/// * a seam left as its PLACEHOLDER answers a constant no caller can tell from a real answer;
/// * a virtual seam whose placeholder would mislead a caller traps on dispatch. A direct call
///   identifies that seam at build time and can be refused there;
/// * a private core a managed member hands its work to traps where it is reached
///   ([`split_core_placeholder_lies`]). No program can name it, so the only direct call into it is
///   the class library's own, and counting that call is what lets the linked build refuse a program
///   that reaches it, at build, rather than build the program to stop at the trap.
fn refuses_a_direct_call(
    placeholder: bool,
    type_name: &lamella_metadata::TypeName<'_>,
    method: &lamella_metadata::Method<'_>,
) -> bool {
    let params = method.signature().as_ref().map_or(0, |sig| sig.parameters.len());
    placeholder
        || slot_seam_placeholder_misleads(type_name.namespace, type_name.name, method.name(), params)
        || split_core_placeholder_lies(type_name.namespace, type_name.name, method.name())
}

/// Reflection slots whose placeholder would hide a type's attributes or its declaring type, or
/// answer for a `Type` object as though the runtime had read its type: the `System.RuntimeType`
/// seams this tier does not back, which a `callvirt` of `Type`'s abstract or virtual member reaches
/// through `RuntimeType`'s slot alone. `IsAssignableFrom` would answer `false` for a type and
/// itself, `IsGenericType` `false` for a constructed type, and the rest null where every type has an
/// answer. `IsEnum` is not among them: `RuntimeType` does not override it, and `Type`'s own body
/// answers through `IsSubclassOf`, over the seams this tier backs.
/// An indirect call reaches the trap through the vtable. The builder refuses a direct call.
fn slot_seam_placeholder_misleads(
    namespace: &str,
    type_name: &str,
    method: Option<&str>,
    params: usize,
) -> bool {
    matches!(
        (namespace, type_name, method, params),
        (
                "System",
                "RuntimeType",
                Some(
                    "get_Namespace"
                        | "get_IsGenericType"
                        | "get_IsGenericTypeDefinition"
                        | "get_ContainsGenericParameters"
                ),
                0
            )
            | ("System", "RuntimeType", Some("IsAssignableFrom"), 1)
    )
}

/// The methods with a body that this tier lowers to a trap instead, because what the body promises
/// needs a runtime path this tier does not have, and the body would answer as though it had one:
///
/// * `Lamella.Hardware.PinEvents.Register`, which records the callback a GPIO driver is given for a
///   pin's edges. Nothing in an image this tier builds carries an interrupt to managed code, so a
///   callback registered here would never run while the registration reported success.
/// * `Lamella.Runtime.WaitHandleErrors.Throw` requires callers to be able to read
///   the parameter or object name. Some of those readers require runtime support
///   to distinguish a runtime fault from an exception constructed by the caller.
///
/// These are not seams, so neither of the seam rules reaches them. And refusing the build would be
/// wrong: a driver's vtable keeps the method that registers in every image that uses the driver,
/// including every image that never registers. The trap faults at the call, which only a program
/// that registers reaches.
fn traps_in_place_of_its_body(namespace: &str, type_name: &str, method: Option<&str>, params: usize) -> bool {
    matches!(
        (namespace, type_name, method, params),
        ("Lamella.Hardware", "PinEvents", Some("Register"), 5)
            | ("Lamella.Runtime", "WaitHandleErrors", Some("Throw"), 1)
    )
}

/// Trap either half of a timed wait if synthesis could not supply it. A linked
/// native image supplies both halves of Thread.Join and of Monitor.Wait. Sleep has
/// no result to report.
fn timed_seam_placeholder_lies(namespace: &str, type_name: &str, method: Option<&str>) -> bool {
    matches!(
        (namespace, type_name, method),
        ("System.Threading", "Monitor", Some("WaitLockTimeout" | "WaitTimedOut"))
            | ("System.Threading", "Thread", Some("JoinThreadTimeout" | "JoinTimedOut"))
    )
}

/// Lowers an assembly's methods to a `Vec<Function>` keyed by MethodDef row. Index 0 is a trampoline
/// to `entry` (if any) -- the `main` export -- or a stub. A method that does not lower stays a stub.
/// `references` are the referenced assemblies (corlib first) for cross-assembly vtable-slot
/// agreement, in resolution order; empty for this-assembly-relative numbering.
fn lower_assembly<'a>(
    assembly: &'a Assembly<'a>,
    entry: Option<u32>,
    references: &[&'a Assembly<'a>],
    kind: BuildKind,
) -> Result<(Vec<Function>, crate::generics::MonoPlan), BuildError> {
    let (funcs, _maps, fails, duplicates, plan, _thunks) =
        lower_assembly_debug(assembly, entry, references, kind)?;
    refuse_duplicate_bodies(&duplicates)?;
    if let Some((rid, error)) = fails.into_iter().next() {
        return Err(lower_cil_error(assembly, rid, error));
    }
    Ok((funcs, plan))
}

/// As [`lower_assembly`], but also returns each function's [`cil::CilSourceMap`] (rid-indexed, empty for
/// the trampoline and the stub gaps) -- so the SAME image build()'s chip path produces also carries debug
/// info, and a debugger's line tables match the flashed layout by construction.
fn lower_assembly_debug<'a>(
    assembly: &'a Assembly<'a>,
    entry: Option<u32>,
    references: &[&'a Assembly<'a>],
    kind: BuildKind,
) -> Result<LoweredAssemblyDebug, BuildError> {
    let (mut funcs, maps, fails, _seams, duplicates, thunks, plan) =
        lower_assembly_seams(assembly, entry, references, MonomorphizedFailure::Refuse, kind, false, false, false)?;
    lay_constructed_statics_flat(&mut funcs, &crate::resolver::constructed_statics(assembly, &plan, references));
    Ok((funcs, maps, fails, duplicates, plan, thunks))
}

/// Puts each constructed type's static fields where a FLAT image has them. Such an image has one static
/// region, in which each type's block stands behind the assembly's own statics
/// ([`crate::resolver::static_region_words`]). An object for the link names each type's region instead.
fn lay_constructed_statics_flat(funcs: &mut [Function], blocks: &[crate::resolver::ConstructedStatics]) {
    let insts = funcs
        .iter_mut()
        .flat_map(|func| func.blocks.iter_mut())
        .flat_map(|block| block.insts.iter_mut());
    for (_, inst) in insts {
        if let Inst::StaticLoad { owner, offset }
        | Inst::StaticStore { owner, offset, .. }
        | Inst::StaticAddr { owner, offset } = inst
            && let StaticOwner::Constructed(place) = *owner
        {
            *offset += blocks[usize::from(place)].slot * 4;
            *owner = StaticOwner::Own;
        }
    }
}

/// What [`lower_assembly_debug`] returns: [`LoweredAssembly`] without the seam census, which its
/// callers do not read.
type LoweredAssemblyDebug = (
    Vec<Function>,
    Vec<cil::CilSourceMap>,
    Vec<(u32, cil::CilError)>,
    Vec<u32>,
    crate::generics::MonoPlan,
    Vec<(u32, u32)>,
);

/// The rid-indexed function table, with the 1:1 invariant MADE OBSERVABLE.
///
/// A program is a `Vec<Function>` indexed by MethodDef rid and every emitted symbol is `f<rid>`, so
/// writing a body is an index assignment: a SECOND body for one row does not collide, it REPLACES
/// the first, and the image is built around whichever won with no diagnostic anywhere. This type
/// exists so that write cannot happen without being recorded. It does not refuse -- the caller
/// does, through [`refuse_duplicate_bodies`] -- because the lowering has a lenient path and the
/// decision about what is tolerable belongs at the build entry point, not here.
///
/// Unreachable from well-formed C# 1.0 metadata, where one row means one method means one body. A
/// monomorphizer meets it immediately, because N instantiations of one generic method share a rid.
struct BodySlots {
    /// The bodies, indexed by MethodDef rid.
    funcs: Vec<Function>,
    /// Which rids [`Self::write`] has already filled. Not derivable from `funcs` -- every slot
    /// starts as a `stub()` and a legitimately-stubbed body is indistinguishable from an empty one.
    written: Vec<bool>,
    /// The rids a second body was written to, in the order the collisions happened.
    duplicates: Vec<u32>,
}

impl BodySlots {
    fn new(len: usize) -> Self {
        Self {
            funcs: (0..len).map(|_| stub()).collect(),
            written: alloc::vec![false; len],
            duplicates: Vec::new(),
        }
    }

    /// Writes `func` as the body of MethodDef row `rid`, recording the rid if it already had one.
    /// The FIRST body is the one that is lost, matching the existing assignment's behavior exactly
    /// -- this changes what is observable, not what is emitted.
    fn write(&mut self, rid: u32, func: Function) {
        let slot = rid as usize;
        if self.written[slot] {
            self.duplicates.push(rid);
        }
        self.written[slot] = true;
        self.funcs[slot] = func;
    }
}

/// Turns the rows [`lower_assembly_seams`] saw a second body written to into a refusal.
///
/// One call per build entry point rather than one check inside the lowering, because the lowering
/// has a LENIENT path that tolerates CIL failures (`build_object_with_libraries_report` collects
/// them into a report instead of refusing), and a duplicate body must not be tolerable there: a
/// method that failed to lower is a known hole a caller can read, while a method that lowered TWICE
/// is a wrong answer nothing downstream can see.
fn refuse_duplicate_bodies(duplicates: &[u32]) -> Result<(), BuildError> {
    match duplicates.first() {
        Some(&rid) => Err(BuildError::DuplicateMethodBody {
            rid,
            total: duplicates.len(),
        }),
        None => Ok(()),
    }
}

/// What [`lower_assembly_seams`] observed: the rid-indexed functions and source maps, the methods
/// whose CIL did not lower, the `[RuntimeProvided]` seams nothing synthesized, and any MethodDef row
/// a SECOND body was written to (see [`BuildError::DuplicateMethodBody`]) -- and the initialization
/// thunks it emitted as `(TypeDef row, function index)`, which a library build needs to give each
/// one the exported name a linking program's trigger sites call it by.
///
/// **AND THE MONOMORPHIZATION PLAN, WHICH IS HANDED OUT RATHER THAN RE-DERIVED.** The caller needs
/// it to build the descriptor table -- an instantiation's descriptor is keyed by the plan's
/// spelling -- and deriving it a second time means two answers that agree until one meets a case the
/// other does not. It is decided here, once, beside the `max_rid` it is indexed from.
type LoweredAssembly = (
    Vec<Function>,
    Vec<cil::CilSourceMap>,
    Vec<(u32, cil::CilError)>,
    Vec<SeamRow>,
    Vec<u32>,
    Vec<(u32, u32)>,
    crate::generics::MonoPlan,
);

/// One census row as the lowering decided it: the seam's rid, what was emitted in its place, and
/// whether every `call` to it is FOLDED to an intrinsic. The fold flag is captured HERE, beside the
/// synthesis decision, so the report cannot answer differently from the emission -- the same reason
/// `seams` records the disposition rather than re-deriving it.
type SeamRow = (u32, SeamDisposition, bool);

/// What [`lower_assembly_seams`] does with a MONOMORPHIZED body it cannot lower.
///
/// **REFUSING IS THE DEFAULT, AND FOR A REASON.** A planned body that is never written stays a
/// `stub()` that RETURNS, so a build that shrugged here would answer zero at every call to it.
/// Deferring is right only for a build whose caller goes on to ask the link whether anything keeps
/// the body, and refuses if something does.
enum MonomorphizedFailure<'s> {
    /// Stop the build with the first such body's error.
    Refuse,
    /// Write a TRAP at the body's index and record `(index, method, reason)` here.
    #[cfg_attr(not(feature = "arm32"), allow(dead_code))]
    Defer(&'s mut Vec<(u32, alloc::string::String, alloc::string::String)>),
}

impl MonomorphizedFailure<'_> {
    /// The body to write in place of one that did not lower -- a trap, once the failure is recorded
    /// -- or the failure itself, for a build that refuses.
    fn absorb(
        &mut self,
        index: u32,
        instantiation: &str,
        name: &str,
        error: BuildError,
    ) -> Result<Function, BuildError> {
        let Self::Defer(deferred) = self else {
            return Err(error);
        };
        let reason = match error {
            BuildError::MonomorphizedBody { reason, .. } => alloc::format!("{reason}"),
            other => alloc::format!("{other}"),
        };
        deferred.push((index, alloc::format!("{instantiation}::{name}"), reason));
        Ok(deferred_trap_body())
    }

    /// Records that `method`, the row at `index`, is a trap, and `reason` why, for a build that asks the link afterwards whether the image keeps it.
    fn defer(&mut self, index: u32, method: &str, reason: &str) {
        if let Self::Defer(deferred) = self {
            deferred.push((index, method.into(), reason.into()));
        }
    }
}

/// `lowered`, the body at `index` of `plan`, or a trap where it did not lower and only a library's call can reach it
/// ([`MonoPlan::only_for_a_library`](crate::generics::MonoPlan::only_for_a_library)). A program whose classes override a library's generic method is
/// built for all that the library calls the method with, also where the program never does what would lead to such a call.
fn trap_if_only_for_a_library(
    plan: &crate::generics::MonoPlan,
    index: u32,
    lowered: Result<Function, BuildError>,
) -> Result<Function, BuildError> {
    match lowered {
        Err(_) if plan.only_for_a_library(index) => Ok(deferred_trap_body()),
        lowered => lowered,
    }
}

/// Like [`lower_assembly_debug`], this reports methods whose CIL did not lower. It also reports
/// the `[RuntimeProvided]` methods for which the build did not synthesize a body so the caller
/// can check for calls to a placeholder (see [`LibraryBuildReport`]).
///
/// `monomorphized` says what a monomorphized body that does not lower becomes. An ordinary method
/// that does not lower is always reported rather than refused here (the `fails` list), because its
/// row names it and the caller decides.
fn lower_assembly_seams<'a>(
    assembly: &'a Assembly<'a>,
    entry: Option<u32>,
    references: &[&'a Assembly<'a>],
    mut monomorphized: MonomorphizedFailure<'_>,
    kind: BuildKind,
    debug_lowering: bool,
    linked_library: bool,
    catch_matchers: bool,
) -> Result<LoweredAssembly, BuildError> {
    let mut methods = Vec::new();
    let mut max_rid = entry.unwrap_or(0);
    let generic_types = assembly.type_parameter_names();
    let generic_methods = assembly.method_type_parameter_names();
    let mut open_virtuals = Vec::new();
    for type_def in assembly.type_defs() {
        let type_name = type_def.name();
        let delegate = type_def.is_delegate();
        let open_generic = generic_types.contains_key(&type_def.token().row());
        for method in type_def.methods() {
            let rid = method.rid();
            max_rid = max_rid.max(rid);
            if open_generic || generic_methods.contains_key(&rid) {
                if method.is_virtual() && generic_methods.contains_key(&rid) {
                    open_virtuals.push(rid);
                }
                continue;
            }
            methods.push((rid, method, type_name, delegate, type_def.is_value_type()));
        }
    }
    let plan = crate::generics::MonoPlan::for_assembly_with_references(
        assembly,
        references,
        max_rid + 1,
    )
    .map_err(BuildError::Instantiations)?;
    let type_inits = crate::resolver::type_init_types(assembly, references);
    let thunk_base = max_rid as usize + 1 + plan.len();
    let generic_inits = crate::resolver::generic_type_init_types(assembly, &plan, references);
    let generic_thunk_indices = generic_type_init_indices(&generic_inits, thunk_base + type_inits.len());
    let total = thunk_base + type_inits.len() + generic_inits.len();
    let mut bodies = BodySlots::new(total);
    let mut maps: Vec<cil::CilSourceMap> =
        (0..total).map(|_| cil::CilSourceMap::default()).collect();
    // The row of a virtual generic method has a place in its type's table, and no code, because it has no type for its parameters. A call names the
    // type arguments and finds the body for them. Where a table has no such body, the row stands in its place, and must not return as if it had run.
    for rid in open_virtuals {
        bodies.write(rid, deferred_trap_body());
    }
    let thunk_indices: Vec<(u32, u32)> = type_inits
        .iter()
        .enumerate()
        .map(|(i, (type_row, _, _))| (*type_row, (thunk_base + i) as u32))
        .collect();
    let resolver = MetadataResolver::new(assembly)
        .with_references(references)
        .with_monomorphized(plan.clone())
        .with_linked_library(linked_library)
        .with_catch_matchers(catch_matchers)
        .with_exception_tests(total)
        .with_type_init_thunks(thunk_indices.clone())
        .with_generic_type_init_thunks(generic_thunk_indices.clone());
    let (resolver, vectors) = vector_interfaces::Routes::plan(resolver);
    if let Some(entry_rid) = entry {
        bodies.funcs[0] = startup(
            find_native_export(assembly, "lamella_time_init"),
            &startup_cctors(assembly, references),
            resolver.addressed_static_init(entry_rid),
            entry_rid,
            entry_argument(assembly, references, entry_rid, kind, 0)?,
            void_exit_status(assembly, references, entry_rid),
        );
    }
    refuse_undispatchable_instantiations(&resolver)?;
    let mut fails: Vec<(u32, cil::CilError)> = Vec::new();
    let mut seams: Vec<SeamRow> = Vec::new();
    for (rid, method, type_name, is_delegate, value_type) in &methods {
        let signature = method.signature();
        if assembly.is_delegate_copy(*type_name, method, signature.as_ref()) {
            bodies.write(*rid, delegates::copy_entries());
            continue;
        }
        #[cfg(any(feature = "arm32", feature = "riscv32"))]
        if let Some(owner) = type_name
            && (linked_library || catch_matchers)
            && gc::required(assembly, owner, method, signature.as_ref())
        {
            bodies.write(*rid, gc::required_body(assembly, references, owner, method, &signature)?);
            continue;
        }
        let Some(mut body) = method.body() else {
            if let Some(func) = delegate_invoke_synthesis(
                assembly,
                resolver.references(),
                *is_delegate,
                method.name(),
                &signature,
            )? {
                bodies.write(*rid, func);
            }
            continue;
        };
        if type_name.as_ref().is_some_and(|name| {
            traps_in_place_of_its_body(
                name.namespace,
                name.name,
                method.name(),
                signature.as_ref().map_or(0, |sig| sig.parameters.len()),
            )
        }) {
            bodies.write(*rid, deferred_trap_body());
            continue;
        }
        if assembly.is_core_library()
            && cil::CallResolver::carries_exception_objects(&resolver)
            && let Some(mut func) =
                type_name.as_ref().and_then(|owner| array_conversions::body_in_place_of_its_own(owner, method.name()))
        {
            materialize_seam_exceptions(&resolver, &mut func, false)
                .map_err(|error| lower_cil_error(assembly, *rid, error))?;
            bodies.write(*rid, func);
            continue;
        }
        let folded = type_name.as_ref().is_some_and(|name| {
            crate::resolver::folded_intrinsic(
                name.namespace,
                name.name,
                method.name(),
                signature
                    .as_ref()
                    .map_or(&[][..], |sig| sig.parameters.as_slice()),
            )
            .is_some()
        });
        if assembly.is_runtime_provided(Token::new(table::METHOD_DEF, method.rid())) {
            let target = if !cil::CallResolver::carries_exception_objects(&resolver) {
                SeamTarget::Flat
            } else if linked_library {
                SeamTarget::Library
            } else {
                SeamTarget::Program
            };
            let emission = type_name.as_ref().map_or(SeamEmission::Placeholder, |name| {
                synthesized_seam_body(assembly, references, name, method, &signature, target)
            });
            match emission {
                SeamEmission::Synthesized(mut func) => {
                    if target != SeamTarget::Flat {
                        let decimal = type_name.as_ref().is_some_and(|name| {
                            (name.namespace, name.name) == ("System", "Decimal")
                        });
                        materialize_seam_exceptions(&resolver, &mut func, decimal)
                            .map_err(|error| lower_cil_error(assembly, *rid, error))?;
                    }
                    bodies.write(*rid, func);
                    continue;
                }
                SeamEmission::Trap(func) => {
                    bodies.write(*rid, func);
                    seams.push((*rid, SeamDisposition::Trap, folded));
                    continue;
                }
                SeamEmission::Placeholder => {
                    seams.push((*rid, SeamDisposition::Placeholder, folded));
                }
            }
        }
        resolver.mark_calls_as_stored(method, &mut body);
        let mut arg_types = Vec::new();
        if let Some(sig) = &signature {
            if sig.has_this {
                arg_types.push(receiver_type(*value_type));
            }
            for parameter in &sig.parameters {
                arg_types.push(mir_type(parameter, assembly, None, resolver.references())?);
            }
        }
        let local_types: Vec<MirType> = method
            .local_variables()
            .iter()
            .map(|sig| mir_type(sig, assembly, None, resolver.references()))
            .collect::<Result<_, BuildError>>()?;
        let returns = cil::Returns::declared(signature.as_ref(), |sig| {
            mir_type(sig, assembly, None, resolver.references())
        })?;
        let (arg_narrow, local_narrow) =
            crate::resolver::narrowing_of(assembly, method, resolver.references());
        match cil::lower_method_typed_as(
            &body,
            &resolver,
            &arg_types,
            &local_types,
            returns,
            cil::Narrowing {
                args: &arg_narrow,
                locals: &local_narrow,
                pointees: &[],
            },
            if debug_lowering { BuildKind::Debug } else { BuildKind::Release },
        ) {
            Ok(body_ir) => {
                let init = resolver.instance_method_init(method, None);
                let (func, map) = with_entry_initializer(body_ir, init);
                bodies.write(*rid, func);
                maps[*rid as usize] = map;
            }
            Err(error) => {
                // A core library can link even when this method does not lower. An empty
                // body would skip its effects and could return the receiver as the result.
                if linked_library && assembly.is_core_library() {
                    bodies.write(*rid, deferred_trap_body());
                }
                fails.push((*rid, error));
            }
        }
    }
    for body in plan.bodies() {
        let func = if body.declaration_only {
            deferred_trap_body()
        } else {
            match lower_monomorphized_body(assembly, &resolver, body) {
                Ok(func) => func,
                Err(error) => trap_if_only_for_a_library(
                    &plan,
                    body.index,
                    monomorphized.absorb(body.index, &body.instantiation, &body.name, error),
                )?,
            }
        };
        bodies.write(body.index, func);
    }
    for body in plan.method_bodies() {
        let func = match lower_monomorphized_method_body(assembly, &resolver, body) {
            Ok(func) => func,
            Err(error) => trap_if_only_for_a_library(
                &plan,
                body.index,
                monomorphized.absorb(body.index, &body.instantiation, &body.name, error),
            )?,
        };
        bodies.write(body.index, func);
    }
    for answer in plan.unwritten_answers() {
        monomorphized.defer(answer.rid, &answer.method, &alloc::format!(
            "the library `{}` calls `{}`, and this program does not name a type in that call, or has another type of that name. Name the library's type \
             in the program, as the type of a field for example, or rename the program's",
            answer.library,
            crate::generics::csharp_spelling(&answer.called),
        ));
    }
    for (i, (_, cctor, flag_slot)) in type_inits.iter().enumerate() {
        bodies.write(
            (thunk_base + i) as u32,
            type_init_thunk(&resolver, StaticOwner::Own, flag_slot * 4, *cctor)?,
        );
    }
    for ((_, cctor, place, flag_slot), (_, index)) in generic_inits.iter().zip(&generic_thunk_indices) {
        bodies.write(*index, type_init_thunk(&resolver, StaticOwner::Constructed(*place), flag_slot * 4, *cctor)?);
    }
    resolver.append_exception_tests(&mut bodies.funcs);
    vectors.bind(&mut bodies.funcs);
    lay_null_receivers(&mut bodies.funcs);
    maps.resize_with(bodies.funcs.len(), cil::CilSourceMap::default);
    guard_addressed_statics(&resolver, &mut bodies.funcs, &mut maps);
    Ok((
        bodies.funcs,
        maps,
        fails,
        seams,
        bodies.duplicates,
        thunk_indices,
        plan,
    ))
}

/// The embedding ABI's export list: `main` (the entry trampoline at index 0, if there is an entry)
/// plus every public static method by a `<Type>_<Method>` name (overloads disambiguated by arity then
/// rid), each at its MethodDef row = WASM function index, so a page's JS calls them by name.
#[cfg(feature = "wasm")]
fn method_exports(assembly: &Assembly, has_main: bool) -> Vec<(String, u32)> {
    let mut exports = Vec::new();
    let mut taken: Vec<String> = Vec::new();
    if has_main {
        exports.push(("main".to_string(), 0u32));
        taken.push("main".to_string());
    }
    for type_def in assembly.type_defs() {
        let type_name = type_def.name().map_or("", |n| n.name);
        for method in type_def.methods() {
            if !method.is_static() || method.flags() & 0x7 != 0x6 || method.body().is_none() {
                continue;
            }
            let Some(method_name) = method.name() else {
                continue;
            };
            let mut name = format!("{type_name}_{method_name}");
            if taken.contains(&name) {
                name = match crate::resolver::decodable_params(&method) {
                    Some(params) => format!("{type_name}_{method_name}_{}", params.len()),
                    None => format!("{type_name}_{method_name}_{}", method.rid()),
                };
                if taken.contains(&name) {
                    name = format!("{type_name}_{method_name}_{}", method.rid());
                }
            }
            taken.push(name.clone());
            exports.push((name, method.rid()));
        }
    }
    exports
}

/// A tiny SSA/CFG builder for the hand-synthesized MULTI-block runtime bodies (`Delegate.Combine`, and
/// later `Remove`) -- the single-block `synthesize_runtime_reader` style does not scale to loops/branches.
/// Values are numbered as created; blocks accumulate instructions + a terminator. A value defined in a
/// block is usable in any later block it dominates (verify is define-once/use-anywhere with no dominance
/// test, regalloc is liveness-based), so a value is threaded as a block PARAM only where it MERGES with a
/// different value at a join; elsewhere a dominated block reads it directly.
struct MirBuilder {
    value_types: Vec<MirType>,
    blocks: Vec<BasicBlock>,
    cur: usize,
    n_params: usize,
}

impl MirBuilder {
    fn new(params: &[MirType]) -> (Self, Vec<ValueId>) {
        let ids: Vec<ValueId> = (0..params.len()).map(|i| ValueId(i as u32)).collect();
        let entry = BasicBlock {
            params: ids.clone(),
            insts: Vec::new(),
            terminator: None,
        };
        (
            Self {
                value_types: params.to_vec(),
                blocks: vec![entry],
                cur: 0,
                n_params: params.len(),
            },
            ids,
        )
    }
    /// A fresh value of `ty`.
    fn val(&mut self, ty: MirType) -> ValueId {
        self.value_types.push(ty);
        ValueId((self.value_types.len() - 1) as u32)
    }
    /// A new EMPTY block (no params yet); returns its index. Blocks are created up front so branch targets
    /// resolve, but their PARAMS are created lazily by [`Self::enter`] as blocks are filled in execution
    /// order -- so a param's ValueId follows (not precedes) the values of the earlier blocks that jump to
    /// it, keeping ValueIds in definition order the way the rest of the pipeline expects.
    fn block(&mut self) -> usize {
        self.blocks.push(BasicBlock {
            params: Vec::new(),
            insts: Vec::new(),
            terminator: None,
        });
        self.blocks.len() - 1
    }
    /// Enter block `b` to fill it, creating its parameters NOW (fresh ValueIds, in execution order); a
    /// preceding `jump` supplies their values positionally. Returns the parameter values.
    fn enter(&mut self, b: usize, param_types: &[MirType]) -> Vec<ValueId> {
        let ids: Vec<ValueId> = param_types.iter().map(|t| self.val(*t)).collect();
        self.blocks[b].params = ids.clone();
        self.cur = b;
        ids
    }
    /// Enter a param-less block to fill it.
    fn at(&mut self, b: usize) {
        self.cur = b;
    }
    /// Append a value-defining instruction of result type `ty`; returns its value.
    fn emit(&mut self, ty: MirType, inst: Inst) -> ValueId {
        let v = self.val(ty);
        self.blocks[self.cur].insts.push((v, inst));
        v
    }
    /// Append a side-effecting instruction (`Store`/`ArrayStore`/`CopyBlock`); its result is an ignored i32.
    fn side(&mut self, inst: Inst) {
        let v = self.val(MirType::I32);
        self.blocks[self.cur].insts.push((v, inst));
    }
    fn load_own_static(&mut self, ty: MirType, offset: u32) -> ValueId {
        self.emit(ty, Inst::StaticLoad { owner: StaticOwner::Own, offset })
    }

    fn store_own_static(&mut self, offset: u32, value: ValueId) {
        self.side(Inst::StaticStore { owner: StaticOwner::Own, offset, value });
    }

    /// The address of a word in this function's frame, which says on whose stack the call runs.
    fn frame_address(&mut self) -> ValueId {
        let ty = MirType::ValueType { handle: lamella_ir::TypeHandle(0), size: 4, refs: lamella_ir::RefWords::NONE, align: 4 };
        let base = self.emit(ty, Inst::InitStruct);
        self.emit(MirType::NativeInt, Inst::FieldAddr { base, offset: 0 })
    }

    fn publish_exception(&mut self, tag: ValueId, payload: Option<ValueId>) {
        cil::publish_exception(tag, payload, &mut self.value_types, &mut self.blocks[self.cur].insts);
    }

    /// Saves the caller's exception state across a call made during unwinding.
    /// A successful call restores the pending tag and reference. A failing call
    /// leaves its own exception in flight and transfers control to the failure block.
    fn call_preserving_exception(&mut self, call: Inst, failed: usize) -> ValueId {
        self.with_saved_exception(failed, |mb| mb.emit(MirType::I32, call))
    }

    fn with_saved_exception(&mut self, failed: usize, call: impl FnOnce(&mut Self) -> ValueId) -> ValueId {
        let saved = cil::PassingException::take(
            true, &mut self.value_types, &mut self.blocks[self.cur].insts,
        );
        let result = call(self);
        let exception = self.load_own_static(MirType::I32, cil::G_EXCEPTION_TAG_OFFSET);
        let resume = self.block();
        self.branch(exception, failed, resume);
        self.at(resume);
        saved.put_back(&mut self.value_types, &mut self.blocks[self.cur].insts);
        result
    }

    fn ret(&mut self, v: ValueId) {
        self.blocks[self.cur].terminator = Some(Terminator::Return(Some(v)));
    }
    fn ret_void(&mut self) {
        self.blocks[self.cur].terminator = Some(Terminator::Return(None));
    }
    fn jump(&mut self, target: usize, args: Vec<ValueId>) {
        self.blocks[self.cur].terminator = Some(Terminator::Jump {
            target: BlockId(target as u32),
            args,
        });
    }
    /// A conditional branch. Its targets take NO arguments, which is not a shortcut of this builder
    /// but the backends' rule: both ARM object paths refuse a `Branch` carrying arguments outright
    /// (`ControlFlowUnsupported` -- "merges must go through Jump"). A synthesized body that needs to
    /// hand different values to a join branches to a one-line block of its own that `jump`s with
    /// them; the branching block dominates it, so it reads those values directly.
    fn branch(&mut self, cond: ValueId, if_true: usize, if_false: usize) {
        self.blocks[self.cur].terminator = Some(Terminator::Branch {
            cond,
            if_true: BlockId(if_true as u32),
            true_args: Vec::new(),
            if_false: BlockId(if_false as u32),
            false_args: Vec::new(),
        });
    }
    /// A block that traps if reached -- the answer for a case the body cannot compute rather than
    /// cannot decline (a `void` seam has no way to say "not me").
    fn unreachable(&mut self) {
        self.blocks[self.cur].terminator = Some(Terminator::Unreachable);
    }
    fn finish(self, ret: Option<MirType>) -> Function {
        Function {
            params: self.value_types[..self.n_params].to_vec(),
            ret,
            value_types: self.value_types,
            entry: BlockId(0),
            blocks: self.blocks,
        }
    }
}

/// Taking a method's address does not invoke it. An indirect call must run
/// its initializer on entry (ECMA-335 1st ed I.7.9.5, Class Type Definition).
/// So must a call from native code, to a method that the assembly exports to it.
/// Collect the addresses after lowering so that the order of the methods
/// cannot affect the choice. A direct call already checks the initializer.
fn guard_addressed_statics(
    resolver: &MetadataResolver<'_>,
    funcs: &mut [Function],
    maps: &mut [cil::CilSourceMap],
) {
    let methods = called_unasked(resolver, funcs);
    guard_statics(resolver, funcs, maps, methods);
}

/// The methods that a caller can enter without a call site that names them.
fn called_unasked(
    resolver: &MetadataResolver<'_>,
    funcs: &[Function],
) -> alloc::collections::BTreeSet<u32> {
    funcs
        .iter()
        .flat_map(|f| &f.blocks)
        .flat_map(|block| &block.insts)
        .filter_map(|(_, inst)| match inst {
            Inst::FuncAddr { func } => Some(*func),
            _ => None,
        })
        .chain(resolver.assembly().unmanaged_callers_only().into_keys())
        .collect()
}

/// Has each of the static `methods` run the initializer of its class on entry.
fn guard_statics(
    resolver: &MetadataResolver<'_>,
    funcs: &mut [Function],
    maps: &mut [cil::CilSourceMap],
    methods: impl IntoIterator<Item = u32>,
) {
    for index in methods {
        let Some(init) = resolver.addressed_static_init(index) else { continue };
        let slot = &mut funcs[index as usize];
        let body = core::mem::replace(slot, stub());
        let map = maps.get_mut(index as usize).map(core::mem::take).unwrap_or_default();
        let (guarded, map) = with_entry_initializer((body, map), Some(init));
        *slot = guarded;
        if let Some(dest) = maps.get_mut(index as usize) {
            *dest = map;
        }
    }
}

/// Run the initializer outside the target method's own exception handlers.
/// The caller has already evaluated the arguments and catches any failure.
fn with_entry_initializer(
    lowered: (Function, cil::CilSourceMap),
    init: Option<cil::TypeInitThunk>,
) -> (Function, cil::CilSourceMap) {
    let Some(init) = init else { return lowered };
    let (func, mut map) = lowered;
    let mut mb = MirBuilder {
        value_types: func.value_types,
        blocks: func.blocks,
        cur: 0,
        n_params: func.params.len(),
    };
    let entry = mb.block();
    let failed = mb.block();
    let args = mb.enter(entry, &func.params);
    mb.call_preserving_exception(init.into_call(), failed);
    mb.jump(func.entry.index(), args);
    mb.at(failed);
    if let Some(ty) = func.ret {
        let placeholder = mb.emit(ty, cil::zero_inst(ty));
        mb.ret(placeholder);
    } else {
        mb.ret_void();
    }
    map.rows.resize_with(mb.blocks.len(), Vec::new);
    map.local_changes.resize_with(mb.blocks.len(), Vec::new);
    let func = Function {
        entry: BlockId(entry as u32),
        blocks: mb.blocks,
        value_types: mb.value_types,
        ..func
    };
    (func, map)
}

/// A synthesized MIR body for a delegate type's `Invoke` -- the thunk form of the dispatch a
/// `callvirt` of it already lowers to inline. `params[0]` is the delegate receiver; the rest are
/// `Invoke`'s own signature parameters.
///
/// WHY IT HAS TO EXIST AT ALL, since `callvirt Invoke` never reaches it: `Invoke` is Runtime-
/// implemented (ECMA-335 6th ed II.14.6), so it has no CIL body and the lowering skipped it,
/// leaving the emitted `f<rid>` a
/// four-byte `bx lr` stub. That is invisible while the only reference is a call -- those are
/// intercepted into [`Inst::InvokeDelegate`] at the site. **`ldftn` is not intercepted.** csc (and
/// lcsc, identically -- a delegate type is sealed, so no `ldvirtftn` is needed) lowers
/// `new D(otherDelegate)` to `ldftn D::Invoke; newobj D::.ctor`, which hands the new delegate the
/// STUB as its `_methodPtr`. Calling it then returns whatever was in `r0`, so
/// `delegate-from-delegate` computed `x - x + 2` and exited 2 instead of 42.
///
/// Emitting the real dispatch here makes the address mean what the call already meant. It costs
/// nothing where it is unused: no `callvirt` references the symbol, so a program that never takes
/// `Invoke`'s address dead-strips it exactly as it dead-stripped the stub.
/// The body a delegate's `Invoke` gets, or `None` when this method is not one -- **the decision and
/// the construction together, so a lowering path cannot take one without the other.** Every path
/// that lowers a program asks this rather than restating the rule, because a delegate's `Invoke`
/// carries no CIL and each path decides separately what to do with a body-less method.
///
/// `is_delegate` is passed rather than derived because the question is about the TYPE and the caller
/// holds it: the whole-assembly path asks [`lamella_metadata::TypeDef::is_delegate`] once per
/// `TypeDef` and would otherwise walk an extends chain once per method.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn delegate_invoke_synthesis<'x>(
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
    is_delegate: bool,
    method_name: Option<&str>,
    signature: &Option<lamella_metadata::MethodSig>,
) -> Result<Option<Function>, BuildError> {
    if !is_delegate || method_name != Some("Invoke") {
        return Ok(None);
    }
    let Some(sig) = signature else {
        return Ok(None);
    };
    let mut params = alloc::vec![MirType::ObjectRef];
    for parameter in &sig.parameters {
        params.push(mir_type(parameter, assembly, None, references)?);
    }
    let ret = if sig.return_type == SigType::Void {
        None
    } else {
        Some(mir_type(&sig.return_type, assembly, None, references)?)
    };
    Ok(Some(delegate_invoke_body(&params, ret)))
}

fn delegate_invoke_body(params: &[MirType], ret: Option<MirType>) -> Function {
    let (mut mb, ids) = MirBuilder::new(params);
    let invoke = Inst::InvokeDelegate {
        delegate: ids[0],
        args: ids[1..].to_vec(),
        returns_value: ret.is_some(),
    };
    match ret {
        Some(ty) => {
            let result = mb.emit(ty, invoke);
            mb.ret(result);
        }
        None => {
            mb.side(invoke);
            mb.ret_void();
        }
    }
    mb.finish(ret)
}

/// Makes the function that each [`cil::WITH_NULL_RECEIVER`] address in `funcs` means, behind all of them, and gives the address
/// its index. One function serves every delegate over one method, so two of them with a null target are equal.
fn lay_null_receivers(funcs: &mut Vec<Function>) {
    let first = funcs.len();
    let mut methods: Vec<u32> = Vec::new();
    let insts = funcs
        .iter_mut()
        .flat_map(|func| func.blocks.iter_mut())
        .flat_map(|block| block.insts.iter_mut());
    for (_, inst) in insts {
        if let Inst::FuncAddr { func } = inst
            && *func & cil::WITH_NULL_RECEIVER != 0
        {
            let method = *func & !cil::WITH_NULL_RECEIVER;
            let place = methods.iter().position(|each| *each == method).unwrap_or(methods.len());
            if place == methods.len() {
                methods.push(method);
            }
            *func = (first + place) as u32;
        }
    }
    for method in methods {
        let Some(callee) = funcs.get(method as usize) else { continue };
        let (params, ret) = (callee.params.clone(), callee.ret);
        let [_, rest @ ..] = params.as_slice() else {
            funcs.push(deferred_trap_body());
            continue;
        };
        let (mut mb, own) = MirBuilder::new(rest);
        let null = mb.emit(MirType::ObjectRef, Inst::ConstInt { ty: MirType::ObjectRef, value: 0 });
        let args = core::iter::once(null).chain(own).collect();
        let call = Inst::Call { callee: method, args };
        match ret {
            Some(ty) => {
                let result = mb.emit(ty, call);
                mb.ret(result);
            }
            None => {
                mb.side(call);
                mb.ret_void();
            }
        }
        funcs.push(mb.finish(ret));
    }
}

/// A synthesized MIR body for `[RuntimeProvided] System.Delegate.Combine(a, b)` -- the immutable multicast
/// concatenation the AOT builds over the `{_target@0, _methodPtr@4, _invocationList@8}` delegate layout (the
/// interpreter uses its native rep; both implement the same contract, so parity holds by same-semantics).
/// `Combine(a, null) == a`, `Combine(null, b) == b`; otherwise a NEW `MulticastDelegate` -- cloning a's
/// CONCRETE descriptor via [`Inst::AllocLike`] so the caller's `castclass` to the concrete delegate type
/// still passes -- whose `_invocationList` is the FLATTENED concatenation of a's entries then b's. Each
/// operand contributes its own `_invocationList` (a `Delegate[count][entries]`) when multicast, or itself
/// when single-cast; `Invoke` walks the list and returns the last value (the invoke port is already on
/// every backend).
///
/// GC: with the bump allocator no object moves, so the freshly built list + result are stable. When a
/// precise MOVING collector lands it must trace `Delegate[]` elements (the deferred array-tracing contract);
/// the list is filled BEFORE the result's `AllocLike` safepoint and the result's ref fields are then set
/// with no intervening safepoint, so only that array-element tracing is owed. The `list` is a live root at
/// the `AllocLike` safepoint (used just after) and `a` is the live prototype, so both survive a collection.
///
/// Public so a per-target verifier example (`qemu-riscv-combine`, `wasm-combine`) can lower + run the
/// SAME synthesized body the corlib build substitutes -- proving the target-agnostic MIR end to end.
pub fn delegate_combine_body() -> Function {
    const DELEGATE_SIZE: u32 = 12;
    const INVLIST_OFF: i64 = 8;
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt, objt]);
    let (a, b) = (params[0], params[1]);

    let ret_b = mb.block();
    let chk_b = mb.block();
    let ret_a = mb.block();
    let body = mb.block();
    let na_one = mb.block();
    let na_list = mb.block();
    let nb_head = mb.block();
    let nb_one = mb.block();
    let nb_list = mb.block();
    let alloc = mb.block();
    let copy_a1 = mb.block();
    let copy_am = mb.block();
    let copy_b = mb.block();
    let copy_b1 = mb.block();
    let copy_bm = mb.block();
    let fin = mb.block();

    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };
    let refint = |value| Inst::Convert {
        value,
        kind: ConvKind::RefToInt,
    };
    let add = |lhs, rhs| Inst::Binary {
        op: BinOp::Add,
        lhs,
        rhs,
    };
    let load = |address| Inst::Load {
        address,
        width: 4,
        signed: false,
    };
    let eq = |lhs, rhs| Inst::Compare {
        op: CmpOp::Eq,
        lhs,
        rhs,
    };

    mb.at(0);
    let zero = mb.emit(i32t, c(0));
    let ai = mb.emit(i32t, refint(a));
    let a_null = mb.emit(i32t, eq(ai, zero));
    mb.branch(a_null, ret_b, chk_b);
    mb.at(ret_b);
    mb.ret(b);

    mb.at(chk_b);
    let bi = mb.emit(i32t, refint(b));
    let b_null = mb.emit(i32t, eq(bi, zero));
    mb.branch(b_null, ret_a, body);
    mb.at(ret_a);
    mb.ret(a);

    mb.at(body);
    let off8 = mb.emit(i32t, c(INVLIST_OFF));
    let a8 = mb.emit(i32t, add(ai, off8));
    let la = mb.emit(objt, load(a8));
    let b8 = mb.emit(i32t, add(bi, off8));
    let lb = mb.emit(objt, load(b8));
    let lai = mb.emit(i32t, refint(la));
    let la_null = mb.emit(i32t, eq(lai, zero));
    mb.branch(la_null, na_one, na_list);
    mb.at(na_one);
    let one_a = mb.emit(i32t, c(1));
    mb.jump(nb_head, vec![one_a]);
    mb.at(na_list);
    let la_count = mb.emit(i32t, load(lai));
    mb.jump(nb_head, vec![la_count]);

    let na_in = mb.enter(nb_head, &[i32t])[0];
    let lbi = mb.emit(i32t, refint(lb));
    let lb_null = mb.emit(i32t, eq(lbi, zero));
    mb.branch(lb_null, nb_one, nb_list);
    mb.at(nb_one);
    let one_b = mb.emit(i32t, c(1));
    mb.jump(alloc, vec![na_in, one_b]);
    mb.at(nb_list);
    let lb_count = mb.emit(i32t, load(lbi));
    mb.jump(alloc, vec![na_in, lb_count]);

    let alloc_p = mb.enter(alloc, &[i32t, i32t]);
    let (na, nb) = (alloc_p[0], alloc_p[1]);
    let total = mb.emit(i32t, add(na, nb));
    let list = mb.emit(
        objt,
        Inst::AllocArray {
            handle: lamella_ir::synthetic_array_handle(ELEMENT_KIND_REFERENCE),
            element: None,
            length: total,
            element_size: 4,
            element_kind: ELEMENT_KIND_REFERENCE,
            element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
        },
    );
    let listi = mb.emit(i32t, refint(list));
    let four = mb.emit(i32t, c(4));
    let list_e = mb.emit(i32t, add(listi, four));
    mb.branch(la_null, copy_a1, copy_am);
    mb.at(copy_a1);
    let idx0 = mb.emit(i32t, c(0));
    mb.side(Inst::ArrayStore {
        array: list,
        index: idx0,
        value: a,
        element_size: 4,
    });
    mb.jump(copy_b, vec![]);
    mb.at(copy_am);
    let la_e = mb.emit(i32t, add(lai, four));
    let na_bytes = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: na,
            rhs: four,
        },
    );
    mb.side(Inst::CopyBlock {
        dst: list_e,
        src: la_e,
        size: na_bytes,
    });
    mb.jump(copy_b, vec![]);

    mb.at(copy_b);
    mb.branch(lb_null, copy_b1, copy_bm);
    mb.at(copy_b1);
    mb.side(Inst::ArrayStore {
        array: list,
        index: na,
        value: b,
        element_size: 4,
    });
    mb.jump(fin, vec![]);
    mb.at(copy_bm);
    let na_off = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: na,
            rhs: four,
        },
    );
    let dst_b = mb.emit(i32t, add(list_e, na_off));
    let lb_e = mb.emit(i32t, add(lbi, four));
    let nb_bytes = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: nb,
            rhs: four,
        },
    );
    mb.side(Inst::CopyBlock {
        dst: dst_b,
        src: lb_e,
        size: nb_bytes,
    });
    mb.jump(fin, vec![]);

    mb.at(fin);
    let result = mb.emit(
        objt,
        Inst::AllocLike {
            proto: a,
            payload_size: DELEGATE_SIZE,
        },
    );
    let ri = mb.emit(i32t, refint(result));
    let z = mb.emit(i32t, c(0));
    mb.side(Inst::Store {
        address: ri,
        value: z,
        width: 4,
    });
    let r4 = mb.emit(i32t, add(ri, four));
    mb.side(Inst::Store {
        address: r4,
        value: z,
        width: 4,
    });
    let r8 = mb.emit(i32t, add(ri, off8));
    let listw = mb.emit(i32t, refint(list));
    mb.side(Inst::Store {
        address: r8,
        value: listw,
        width: 4,
    });
    mb.ret(result);

    mb.finish(Some(objt))
}

/// A synthesized MIR body for `[RuntimeProvided] System.Delegate.Remove(source, value)` -- the immutable
/// `a -= b`. Removes the LAST entry of `source`'s invocation list that equals `value` (same `_target@0`
/// AND `_methodPtr@4`), returning: `source` unchanged if `value` is not found; `null` if the list becomes
/// empty; the bare remaining single-cast delegate if one entry is left; else a new `MulticastDelegate`
/// (cloning `source`'s descriptor via [`Inst::AllocLike`]) over the shortened list.
///
/// A MULTICAST `value` (`a -= (b + c)`) removes the LAST contiguous SUBSEQUENCE of `source`'s list that
/// equals `value`'s list -- a nested scan (outer over candidate start positions from the end, inner over
/// the value list; the `multi_val`/`sub_*` blocks), matching .NET's `MulticastDelegate.RemoveImpl`. Not
/// found (or a single-cast source that cannot contain a >=2-entry subsequence) returns `source` unchanged.
///
/// GC: mirrors [`delegate_combine_body`] -- the only safepoints are the new list's `AllocArray` and the
/// result's `AllocLike`; the list is filled between them with no intervening alloc, and the result's ref
/// fields are set before RETURN, so a moving collector need only trace the deferred `Delegate[]` elements.
pub fn delegate_remove_body() -> Function {
    const DELEGATE_SIZE: u32 = 12;
    const INVLIST_OFF: i64 = 8;
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt, objt]);
    let (source, value) = (params[0], params[1]);

    let ret_null = mb.block();
    let ret_source = mb.block();
    let b1 = mb.block();
    let b2 = mb.block();
    let b3 = mb.block();
    let single_src = mb.block();
    let multi_src = mb.block();
    let match_hdr = mb.block();
    let cmp_k = mb.block();
    let matched = mb.block();
    let match_next = mb.block();
    let decide = mb.block();
    let decide1 = mb.block();
    let single_remain = mb.block();
    let rebuild = mb.block();
    let multi_val = mb.block();
    let sub_setup = mb.block();
    let sub_hdr = mb.block();
    let sub_body = mb.block();
    let sub_inner = mb.block();
    let sub_cmp = mb.block();
    let sub_cont = mb.block();
    let sub_next = mb.block();
    let sub_matched = mb.block();
    let sub_decide1 = mb.block();
    let sub_single = mb.block();
    let sub_single_i0 = mb.block();
    let sub_single_pos = mb.block();
    let sub_rebuild = mb.block();

    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };
    let refint = |value| Inst::Convert { value, kind: ConvKind::RefToInt };
    let intref = |value| Inst::Convert { value, kind: ConvKind::IntToRef };
    let add = |lhs, rhs| Inst::Binary { op: BinOp::Add, lhs, rhs };
    let sub = |lhs, rhs| Inst::Binary { op: BinOp::Sub, lhs, rhs };
    let mul = |lhs, rhs| Inst::Binary { op: BinOp::Mul, lhs, rhs };
    let band = |lhs, rhs| Inst::Binary { op: BinOp::And, lhs, rhs };
    let load = |address| Inst::Load { address, width: 4, signed: false };
    let eq = |lhs, rhs| Inst::Compare { op: CmpOp::Eq, lhs, rhs };
    let lt = |lhs, rhs| Inst::Compare { op: CmpOp::SignedLt, lhs, rhs };
    let lt0 = |lhs, zero| Inst::Compare { op: CmpOp::SignedLt, lhs, rhs: zero };

    mb.at(0);
    let zero = mb.emit(i32t, c(0));
    let si = mb.emit(i32t, refint(source));
    let s_null = mb.emit(i32t, eq(si, zero));
    mb.branch(s_null, ret_null, b1);
    mb.at(ret_null);
    let nz = mb.emit(i32t, c(0));
    let nref = mb.emit(objt, intref(nz));
    mb.ret(nref);
    mb.at(ret_source);
    mb.ret(source);

    mb.at(b1);
    let vi = mb.emit(i32t, refint(value));
    let v_null = mb.emit(i32t, eq(vi, zero));
    mb.branch(v_null, ret_source, b2);

    mb.at(b2);
    let off8 = mb.emit(i32t, c(INVLIST_OFF));
    let v8 = mb.emit(i32t, add(vi, off8));
    let vl = mb.emit(objt, load(v8));
    let vli = mb.emit(i32t, refint(vl));
    let vl_zero = mb.emit(i32t, eq(vli, zero));
    mb.branch(vl_zero, b3, multi_val);

    mb.at(b3);
    let four = mb.emit(i32t, c(4));
    let vt = mb.emit(i32t, load(vi));
    let vm4 = mb.emit(i32t, add(vi, four));
    let vm = mb.emit(i32t, load(vm4));
    let s8 = mb.emit(i32t, add(si, off8));
    let sl = mb.emit(objt, load(s8));
    let sli = mb.emit(i32t, refint(sl));
    let sl_null = mb.emit(i32t, eq(sli, zero));
    mb.branch(sl_null, single_src, multi_src);

    mb.at(single_src);
    let st = mb.emit(i32t, load(si));
    let t_eq = mb.emit(i32t, eq(st, vt));
    let sm4 = mb.emit(i32t, add(si, four));
    let sm = mb.emit(i32t, load(sm4));
    let m_eq = mb.emit(i32t, eq(sm, vm));
    let s_match = mb.emit(i32t, band(t_eq, m_eq));
    mb.branch(s_match, ret_null, ret_source);

    mb.at(multi_src);
    let sn = mb.emit(i32t, load(sli));
    let se = mb.emit(i32t, add(sli, four));
    let one = mb.emit(i32t, c(1));
    let kstart = mb.emit(i32t, sub(sn, one));
    mb.jump(match_hdr, vec![kstart]);

    let k = mb.enter(match_hdr, &[i32t])[0];
    let k_neg = mb.emit(i32t, lt0(k, zero));
    mb.branch(k_neg, ret_source, cmp_k);
    mb.at(cmp_k);
    let koff = mb.emit(i32t, mul(k, four));
    let ek_addr = mb.emit(i32t, add(se, koff));
    let e = mb.emit(i32t, load(ek_addr));
    let et = mb.emit(i32t, load(e));
    let te = mb.emit(i32t, eq(et, vt));
    let e4 = mb.emit(i32t, add(e, four));
    let em = mb.emit(i32t, load(e4));
    let me = mb.emit(i32t, eq(em, vm));
    let e_match = mb.emit(i32t, band(te, me));
    mb.branch(e_match, matched, match_next);
    mb.at(matched);
    mb.jump(decide, vec![k]);
    mb.at(match_next);
    let k1 = mb.emit(i32t, sub(k, one));
    mb.jump(match_hdr, vec![k1]);

    let found = mb.enter(decide, &[i32t])[0];
    let new_n = mb.emit(i32t, sub(sn, one));
    let n_zero = mb.emit(i32t, eq(new_n, zero));
    mb.branch(n_zero, ret_null, decide1);
    mb.at(decide1);
    let n_one = mb.emit(i32t, eq(new_n, one));
    mb.branch(n_one, single_remain, rebuild);

    mb.at(single_remain);
    let rem_idx = mb.emit(i32t, sub(one, found));
    let rem_off = mb.emit(i32t, mul(rem_idx, four));
    let rem_addr = mb.emit(i32t, add(se, rem_off));
    let rem_e = mb.emit(i32t, load(rem_addr));
    let rem_ref = mb.emit(objt, intref(rem_e));
    mb.ret(rem_ref);

    mb.at(rebuild);
    let nl = mb.emit(
        objt,
        Inst::AllocArray {
            handle: lamella_ir::synthetic_array_handle(ELEMENT_KIND_REFERENCE),
            element: None,
            length: new_n,
            element_size: 4,
            element_kind: ELEMENT_KIND_REFERENCE,
            element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
        },
    );
    let nli = mb.emit(i32t, refint(nl));
    let ne = mb.emit(i32t, add(nli, four));
    let found4 = mb.emit(i32t, mul(found, four));
    mb.side(Inst::CopyBlock { dst: ne, src: se, size: found4 });
    let fp1 = mb.emit(i32t, add(found, one));
    let fp1_4 = mb.emit(i32t, mul(fp1, four));
    let src2 = mb.emit(i32t, add(se, fp1_4));
    let dst2 = mb.emit(i32t, add(ne, found4));
    let rem_count = mb.emit(i32t, sub(new_n, found));
    let rem_bytes = mb.emit(i32t, mul(rem_count, four));
    mb.side(Inst::CopyBlock { dst: dst2, src: src2, size: rem_bytes });
    let result = mb.emit(
        objt,
        Inst::AllocLike { proto: source, payload_size: DELEGATE_SIZE },
    );
    let ri = mb.emit(i32t, refint(result));
    let rz = mb.emit(i32t, c(0));
    mb.side(Inst::Store { address: ri, value: rz, width: 4 });
    let r4 = mb.emit(i32t, add(ri, four));
    mb.side(Inst::Store { address: r4, value: rz, width: 4 });
    let r8 = mb.emit(i32t, add(ri, off8));
    let listw = mb.emit(i32t, refint(nl));
    mb.side(Inst::Store { address: r8, value: listw, width: 4 });
    mb.ret(result);

    mb.at(multi_val);
    let s8b = mb.emit(i32t, add(si, off8));
    let slb = mb.emit(objt, load(s8b));
    let slib = mb.emit(i32t, refint(slb));
    let sl_null_b = mb.emit(i32t, eq(slib, zero));
    mb.branch(sl_null_b, ret_source, sub_setup);

    mb.at(sub_setup);
    let four2 = mb.emit(i32t, c(4));
    let snb = mb.emit(i32t, load(slib));
    let seb = mb.emit(i32t, add(slib, four2));
    let vnb = mb.emit(i32t, load(vli));
    let veb = mb.emit(i32t, add(vli, four2));
    let istart = mb.emit(i32t, sub(snb, vnb));
    mb.jump(sub_hdr, vec![istart]);

    let i = mb.enter(sub_hdr, &[i32t])[0];
    let i_neg = mb.emit(i32t, lt0(i, zero));
    mb.branch(i_neg, ret_source, sub_body);
    mb.at(sub_body);
    let j0 = mb.emit(i32t, c(0));
    mb.jump(sub_inner, vec![i, j0]);

    let inner = mb.enter(sub_inner, &[i32t, i32t]);
    let (ii, jj) = (inner[0], inner[1]);
    let j_lt = mb.emit(i32t, lt(jj, vnb));
    mb.branch(j_lt, sub_cmp, sub_matched);
    mb.at(sub_cmp);
    let ij = mb.emit(i32t, add(ii, jj));
    let ij4 = mb.emit(i32t, mul(ij, four2));
    let s_ea = mb.emit(i32t, add(seb, ij4));
    let s_e = mb.emit(i32t, load(s_ea));
    let vj4 = mb.emit(i32t, mul(jj, four2));
    let v_ea = mb.emit(i32t, add(veb, vj4));
    let v_e = mb.emit(i32t, load(v_ea));
    let s_t = mb.emit(i32t, load(s_e));
    let v_t = mb.emit(i32t, load(v_e));
    let t_ok = mb.emit(i32t, eq(s_t, v_t));
    let s_ma = mb.emit(i32t, add(s_e, four2));
    let s_m = mb.emit(i32t, load(s_ma));
    let v_ma = mb.emit(i32t, add(v_e, four2));
    let v_m = mb.emit(i32t, load(v_ma));
    let m_ok = mb.emit(i32t, eq(s_m, v_m));
    let both = mb.emit(i32t, band(t_ok, m_ok));
    mb.branch(both, sub_cont, sub_next);
    mb.at(sub_cont);
    let one3 = mb.emit(i32t, c(1));
    let jn = mb.emit(i32t, add(jj, one3));
    mb.jump(sub_inner, vec![ii, jn]);
    mb.at(sub_next);
    let one4 = mb.emit(i32t, c(1));
    let ip = mb.emit(i32t, sub(ii, one4));
    mb.jump(sub_hdr, vec![ip]);

    mb.at(sub_matched);
    let new_nb = mb.emit(i32t, sub(snb, vnb));
    let nb_zero = mb.emit(i32t, eq(new_nb, zero));
    mb.branch(nb_zero, ret_null, sub_decide1);
    mb.at(sub_decide1);
    let one5 = mb.emit(i32t, c(1));
    let nb_one = mb.emit(i32t, eq(new_nb, one5));
    mb.branch(nb_one, sub_single, sub_rebuild);

    mb.at(sub_single);
    let i_is0 = mb.emit(i32t, eq(ii, zero));
    mb.branch(i_is0, sub_single_i0, sub_single_pos);
    mb.at(sub_single_i0);
    let four3 = mb.emit(i32t, c(4));
    let vn4 = mb.emit(i32t, mul(vnb, four3));
    let surv0_a = mb.emit(i32t, add(seb, vn4));
    let surv0 = mb.emit(i32t, load(surv0_a));
    let surv0_ref = mb.emit(objt, intref(surv0));
    mb.ret(surv0_ref);
    mb.at(sub_single_pos);
    let surv1 = mb.emit(i32t, load(seb));
    let surv1_ref = mb.emit(objt, intref(surv1));
    mb.ret(surv1_ref);

    mb.at(sub_rebuild);
    let nlb = mb.emit(
        objt,
        Inst::AllocArray {
            handle: lamella_ir::synthetic_array_handle(ELEMENT_KIND_REFERENCE),
            element: None,
            length: new_nb,
            element_size: 4,
            element_kind: ELEMENT_KIND_REFERENCE,
            element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
        },
    );
    let nlib = mb.emit(i32t, refint(nlb));
    let four4 = mb.emit(i32t, c(4));
    let neb = mb.emit(i32t, add(nlib, four4));
    let i4b = mb.emit(i32t, mul(ii, four4));
    mb.side(Inst::CopyBlock { dst: neb, src: seb, size: i4b });
    let ivn = mb.emit(i32t, add(ii, vnb));
    let ivn4 = mb.emit(i32t, mul(ivn, four4));
    let src2b = mb.emit(i32t, add(seb, ivn4));
    let dst2b = mb.emit(i32t, add(neb, i4b));
    let tail_c = mb.emit(i32t, sub(new_nb, ii));
    let tail_b = mb.emit(i32t, mul(tail_c, four4));
    mb.side(Inst::CopyBlock { dst: dst2b, src: src2b, size: tail_b });
    let result2 = mb.emit(
        objt,
        Inst::AllocLike { proto: source, payload_size: DELEGATE_SIZE },
    );
    let ri2 = mb.emit(i32t, refint(result2));
    let rz2 = mb.emit(i32t, c(0));
    mb.side(Inst::Store { address: ri2, value: rz2, width: 4 });
    let r4b = mb.emit(i32t, add(ri2, four4));
    mb.side(Inst::Store { address: r4b, value: rz2, width: 4 });
    let off8b = mb.emit(i32t, c(INVLIST_OFF));
    let r8b = mb.emit(i32t, add(ri2, off8b));
    let listw2 = mb.emit(i32t, refint(nlb));
    mb.side(Inst::Store { address: r8b, value: listw2, width: 4 });
    mb.ret(result2);

    mb.finish(Some(objt))
}

/// `log2` of each element kind's byte width, packed two bits per kind at bit `2*kind` -- the run-time
/// half of the frozen element-kind code space (`resolver::primitive_element_kind`, mirroring the
/// interpreter's `PrimKind`). A synthesized `System.Array` body reads word 1 of the array's descriptor
/// and needs the STRIDE, and the descriptor carries only the kind; two bits reach every width the code
/// space has (1/2/4/8), so the whole table fits in one immediate and costs a shift and a mask rather
/// than a nine-way branch chain. Built from the width list here rather than written as a literal, so it
/// cannot drift from it.
const ELEMENT_WIDTH_SHIFTS: u32 = {
    let shifts = [2u32, 0, 0, 1, 1, 2, 3, 2, 3];
    let mut table = 0u32;
    let mut kind = 0;
    while kind < shifts.len() {
        table |= shifts[kind] << (2 * kind);
        kind += 1;
    }
    table
};

/// The highest element kind [`ELEMENT_WIDTH_SHIFTS`] describes. Anything above it -- `ELEMENT_KIND_OPAQUE`
/// (a struct element, whose width word 1 deliberately does not carry) or a code from a future format --
/// is not stridable here, and a body that met one must decline rather than guess.
const MAX_STRIDABLE_ELEMENT_KIND: i64 = 8;

#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[derive(Clone, Copy)]
enum ArrayShape {
    Vector,
    AnyRank,
}

/// Reads the element width shift from an array descriptor. A caller that accepts every
/// rank also needs the dimension count to find the first element.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_element_shift(
    mb: &mut MirBuilder,
    array: ValueId,
    decline: usize,
    unstridable_to: usize,
    shape: ArrayShape,
) -> (ValueId, ValueId, ValueId, Option<ValueId>) {
    let i32t = MirType::I32;
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };
    let base = mb.emit(
        i32t,
        Inst::Convert {
            value: array,
            kind: ConvKind::RefToInt,
        },
    );
    let desc = mb.emit(i32t, Inst::LoadTypeDesc { object: array });
    let word0 = mb.emit(
        i32t,
        Inst::Load {
            address: desc,
            width: 4,
            signed: false,
        },
    );
    let rank = match shape {
        ArrayShape::Vector => {
            #[allow(clippy::cast_possible_wrap)]
            let vector_mark = (crate::resolver::ARRAY_DESC_MARK | 1) as i32;
            let expected = mb.emit(i32t, c(i64::from(vector_mark)));
            let is_vector = mb.emit(i32t, Inst::Compare { op: CmpOp::Eq, lhs: word0, rhs: expected });
            let vector = mb.block();
            mb.branch(is_vector, vector, decline);
            mb.at(vector);
            None
        }
        ArrayShape::AnyRank => Some(marked_array_rank(mb, word0, decline)),
    };
    let four = mb.emit(i32t, c(4));
    let kind_slot = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: desc,
            rhs: four,
        },
    );
    let kind = mb.emit(
        i32t,
        Inst::Load {
            address: kind_slot,
            width: 4,
            signed: false,
        },
    );
    let max_kind = mb.emit(i32t, c(MAX_STRIDABLE_ELEMENT_KIND));
    let unstridable = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::UnsignedGt,
            lhs: kind,
            rhs: max_kind,
        },
    );
    let shift_block = mb.block();
    mb.branch(unstridable, unstridable_to, shift_block);

    mb.at(shift_block);
    let table = mb.emit(i32t, c(i64::from(ELEMENT_WIDTH_SHIFTS)));
    let one = mb.emit(i32t, c(1));
    let bit = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Shl,
            lhs: kind,
            rhs: one,
        },
    );
    let field = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::ShrUnsigned,
            lhs: table,
            rhs: bit,
        },
    );
    let three = mb.emit(i32t, c(3));
    let shift = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::And,
            lhs: field,
            rhs: three,
        },
    );
    (base, shift, kind, rank)
}

/// The ELEMENT type's descriptor address, read out of the array descriptor's `element_desc@16` --
/// having already branched to `decline` if the word is ABSENT.
///
/// The word is a REL_DESC: it holds `element_words - desc`, read exactly as `base_ptr@12` is, so the
/// element descriptor is `desc + word`. 0 means ABSENT -- the emitter lays it wherever it has no
/// descriptor that can answer for the element -- and the ratified contract says a consumer must refuse
/// a zero rather than treat it as an address, which is what the branch here is.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_element_descriptor(mb: &mut MirBuilder, desc: ValueId, decline: usize) -> ValueId {
    let i32t = MirType::I32;
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };
    let sixteen = mb.emit(i32t, c(16));
    let element_slot = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: desc,
            rhs: sixteen,
        },
    );
    let element_rel = mb.emit(
        i32t,
        Inst::Load {
            address: element_slot,
            width: 4,
            signed: false,
        },
    );
    let zero = mb.emit(i32t, c(0));
    let named = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Ne,
            lhs: element_rel,
            rhs: zero,
        },
    );
    let named_block = mb.block();
    mb.branch(named, named_block, decline);

    mb.at(named_block);
    mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: desc,
            rhs: element_rel,
        },
    )
}

/// A vector keeps the element descriptor even at length zero. Return the same type
/// object as a type literal, or null if the array has no element descriptor.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_element_type_body(class: Option<TypeHandle>) -> Function {
    let obj = MirType::ObjectRef;
    let (mut mb, args) = MirBuilder::new(&[obj]);
    keep_type_object_class(&mut mb, class);
    let missing = mb.block();
    let array = mb.emit(MirType::I32, Inst::LoadTypeDesc { object: args[0] });
    let descriptor = array_element_descriptor(&mut mb, array, missing);
    let element = mb.emit(obj, Inst::TypeObject { descriptor });
    mb.ret(element);
    mb.at(missing);
    let null = mb.emit(obj, Inst::ConstInt { ty: obj, value: 0 });
    mb.ret(null);
    mb.finish(Some(obj))
}

/// Checks a writable view of an empty reference array. Compare the element descriptor
/// with the requested type. Arrays of the same type can have different descriptors
/// when they were allocated in different assemblies.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_can_write_as_body() -> Function {
    let i32t = MirType::I32;
    let (mut mb, args) = MirBuilder::new(&[MirType::ObjectRef, MirType::ObjectRef]);
    let untracked = mb.block();
    let array = mb.emit(i32t, Inst::LoadTypeDesc { object: args[0] });
    let lhs = array_element_descriptor(&mut mb, array, untracked);
    let rhs = reflected_descriptor(&mut mb, args[1]);
    let same = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs,
            rhs,
        },
    );
    mb.ret(same);

    // As for reference stores, a missing element descriptor cannot establish a mismatch.
    mb.at(untracked);
    let yes = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 1 });
    mb.ret(yes);
    mb.finish(Some(i32t))
}

/// Emits one shared compatibility check for reference stores in this module.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
pub(crate) fn lower_array_store_type_tests(program: &mut Vec<Function>) -> bool {
    let callee = program.len() as u32;
    let mut needed = false;
    for (_, inst) in program.iter_mut().flat_map(|f| &mut f.blocks).flat_map(|b| &mut b.insts) {
        if let Inst::ArrayStoreTypeTest { descriptor, array_descriptor } = inst {
            *inst = Inst::Call { callee, args: alloc::vec![*descriptor, *array_descriptor] };
            needed = true;
        }
    }
    if needed {
        program.push(array_store_type_test());
    }
    needed
}

/// A stelem.ref store casts the value to the array's element type
/// (ECMA-335 1st ed III.4.25, `stelem.<type>` - store an element of an array).
/// Test interface membership and compare nested arrays one rank at a time.
/// Reference elements can vary by assignment compatibility. Value elements
/// can match by reduced type (ECMA-335 5th ed I.8.7.1, Assignment compatibility
/// for signature types). The array cast class records that match. For other
/// structs, compare the type identities.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_store_type_test() -> Function {
    use crate::resolver::{ARRAY_CAST_CLASS_OFFSET, ARRAY_DESC_MARK, ARRAY_DESC_MARK_MASK,
        ELEMENT_KIND_NULLABLE, ELEMENT_KIND_OPAQUE, ELEMENT_KIND_REFERENCE};

    let i32t = MirType::I32;
    let (mut mb, args) = MirBuilder::new(&[i32t, i32t]);
    let constant = |mb: &mut MirBuilder, n: u32| {
        mb.emit(i32t, Inst::ConstInt { ty: i32t, value: i64::from(n) })
    };
    let word = |mb: &mut MirBuilder, descriptor, offset| {
        mb.emit(i32t, Inst::DescriptorWord { descriptor, offset })
    };
    let cmp = |mb: &mut MirBuilder, op, lhs, rhs| mb.emit(i32t, Inst::Compare { op, lhs, rhs });
    let bin = |mb: &mut MirBuilder, op, lhs, rhs| mb.emit(i32t, Inst::Binary { op, lhs, rhs });
    let zero = constant(&mut mb, 0);
    let one = constant(&mut mb, 1);
    let accept = mb.block();
    let reject = mb.block();
    let inspect = mb.block();
    mb.jump(inspect, args);
    mb.at(accept);
    mb.ret(one);
    mb.at(reject);
    mb.ret(zero);

    let pair = mb.enter(inspect, &[i32t, i32t]);
    let (source, container) = (pair[0], pair[1]);
    let implements = mb.emit(i32t, Inst::InterfaceHasArrayElementTag {
        descriptor: source, array_descriptor: container,
    });
    let shape = mb.block();
    mb.branch(implements, accept, shape);

    mb.at(shape);
    let target = array_element_descriptor(&mut mb, container, accept);
    let target_header = word(&mut mb, target, 0);
    let source_header = word(&mut mb, source, 0);
    let mask = constant(&mut mb, ARRAY_DESC_MARK_MASK);
    let array_mark = constant(&mut mb, ARRAY_DESC_MARK);
    let mark = bin(&mut mb, BinOp::And, target_header, mask);
    let array = cmp(&mut mb, CmpOp::Eq, mark, array_mark);
    let same_rank = cmp(&mut mb, CmpOp::Eq, target_header, source_header);
    let compatible_rank = bin(&mut mb, BinOp::And, array, same_rank);
    let kinds = mb.block();
    mb.branch(compatible_rank, kinds, reject);

    mb.at(kinds);
    let target_kind = word(&mut mb, target, 4);
    let source_kind = word(&mut mb, source, 4);
    let reference = constant(&mut mb, ELEMENT_KIND_REFERENCE);
    let target_ref = cmp(&mut mb, CmpOp::Eq, target_kind, reference);
    let source_ref = cmp(&mut mb, CmpOp::Eq, source_kind, reference);
    let same_category = cmp(&mut mb, CmpOp::Eq, target_ref, source_ref);
    let classes = mb.block();
    mb.branch(same_category, classes, reject);

    mb.at(classes);
    let wanted = word(&mut mb, target, ARRAY_CAST_CLASS_OFFSET);
    let actual = word(&mut mb, source, ARRAY_CAST_CLASS_OFFSET);
    let named = cmp(&mut mb, CmpOp::Ne, wanted, zero);
    let same_class = cmp(&mut mb, CmpOp::Eq, wanted, actual);
    let matches = bin(&mut mb, BinOp::And, named, same_class);
    let elements = mb.block();
    mb.branch(matches, accept, elements);

    mb.at(elements);
    // An unmanaged pointer has no object descriptor to follow (ECMA-335
    // 1st ed II.13.4.1, Unmanaged Pointers). If the classes differ or are
    // absent, only the same array type can match.
    let pointers = either_pointer_element(&mut mb, target_kind, source_kind);
    let exact = mb.block();
    let described = mb.block();
    mb.branch(pointers, exact, described);
    mb.at(exact);
    let same_array = cmp(&mut mb, CmpOp::Eq, target, source);
    mb.ret(same_array);

    mb.at(described);
    let target_element = array_element_descriptor(&mut mb, target, accept);
    let references = mb.block();
    let values = mb.block();
    mb.branch(target_ref, references, values);

    mb.at(values);
    let opaque = constant(&mut mb, ELEMENT_KIND_OPAQUE);
    let nullable = constant(&mut mb, ELEMENT_KIND_NULLABLE);
    let target_opaque = cmp(&mut mb, CmpOp::Eq, target_kind, opaque);
    let target_nullable = cmp(&mut mb, CmpOp::Eq, target_kind, nullable);
    let target_struct = bin(&mut mb, BinOp::Or, target_opaque, target_nullable);
    let source_opaque = cmp(&mut mb, CmpOp::Eq, source_kind, opaque);
    let source_nullable = cmp(&mut mb, CmpOp::Eq, source_kind, nullable);
    let source_struct = bin(&mut mb, BinOp::Or, source_opaque, source_nullable);
    let structs = bin(&mut mb, BinOp::And, target_struct, source_struct);
    let identity = mb.block();
    mb.branch(structs, identity, reject);
    mb.at(identity);
    let source_element = array_element_descriptor(&mut mb, source, accept);
    let same_type = cmp(&mut mb, CmpOp::Eq, source_element, target_element);
    mb.ret(same_type);

    mb.at(references);
    // Every reference element is assignable to System.Object, including an interface
    // with no class parent (ECMA-335 6th ed II.22.37). The array's two base edges name
    // System.Array and System.Object.
    let array_offset = word(&mut mb, target, 12);
    let array_base = bin(&mut mb, BinOp::Add, target, array_offset);
    let object_offset = word(&mut mb, array_base, 12);
    let object = bin(&mut mb, BinOp::Add, array_base, object_offset);
    let has_object = cmp(&mut mb, CmpOp::Ne, object_offset, zero);
    let wants_object = cmp(&mut mb, CmpOp::Eq, target_element, object);
    let universal = bin(&mut mb, BinOp::And, has_object, wants_object);
    let hierarchy = mb.block();
    mb.branch(universal, accept, hierarchy);

    mb.at(hierarchy);
    let source_element = array_element_descriptor(&mut mb, source, accept);
    let assignable = mb.emit(i32t, Inst::CastClassScan {
        args: alloc::vec![source_element, target_element],
    });
    let descend = mb.block();
    mb.branch(assignable, accept, descend);
    mb.at(descend);
    mb.jump(inspect, alloc::vec![source_element, target]);
    mb.finish(Some(i32t))
}

#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn is_pointer_element(mb: &mut MirBuilder, kind: ValueId) -> ValueId {
    let ty = MirType::I32;
    let pointer = mb.emit(ty, Inst::ConstInt {
        ty, value: i64::from(crate::resolver::ELEMENT_KIND_POINTER),
    });
    mb.emit(ty, Inst::Compare { op: CmpOp::Eq, lhs: kind, rhs: pointer })
}

#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn either_pointer_element(mb: &mut MirBuilder, left: ValueId, right: ValueId) -> ValueId {
    let lhs = is_pointer_element(mb, left);
    let rhs = is_pointer_element(mb, right);
    mb.emit(MirType::I32, Inst::Binary { op: BinOp::Or, lhs, rhs })
}

/// Reads the payload address and element stride. Primitive, reference and pointer
/// kinds encode their width. A struct uses the payload size from its element descriptor.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_element_width(
    mb: &mut MirBuilder,
    array: ValueId,
    decline: usize,
    shape: ArrayShape,
) -> (ValueId, ValueId, Option<ValueId>) {
    let i32t = MirType::I32;
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };
    let opaque = mb.block();
    let join = mb.block();

    let (base, shift, kind, rank) = array_element_shift(mb, array, decline, opaque, shape);
    let one = mb.emit(i32t, c(1));
    let width = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Shl,
            lhs: one,
            rhs: shift,
        },
    );
    mb.jump(join, alloc::vec![width]);

    mb.at(opaque);
    let pointer = is_pointer_element(mb, kind);
    let raw = mb.block();
    let described = mb.block();
    mb.branch(pointer, raw, described);
    mb.at(raw);
    let word = mb.emit(i32t, c(4));
    mb.jump(join, alloc::vec![word]);

    mb.at(described);
    let desc = mb.emit(i32t, Inst::LoadTypeDesc { object: array });
    let element_desc = array_element_descriptor(mb, desc, decline);
    let payload = mb.emit(
        i32t,
        Inst::Load {
            address: element_desc,
            width: 4,
            signed: false,
        },
    );
    let zero = mb.emit(i32t, c(0));
    let sized = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Ne,
            lhs: payload,
            rhs: zero,
        },
    );
    let opaque_ok = mb.block();
    mb.branch(sized, opaque_ok, decline);
    mb.at(opaque_ok);
    mb.jump(join, alloc::vec![payload]);

    let joined = mb.enter(join, &[i32t]);
    (base, joined[0], rank)
}

/// Each dimension occupies one word at the beginning of the array payload.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_header_bytes(mb: &mut MirBuilder, rank: Option<ValueId>) -> ValueId {
    let ty = MirType::I32;
    let word = mb.emit(ty, Inst::ConstInt { ty, value: 4 });
    match rank {
        Some(rank) => mb.emit(ty, Inst::Binary { op: BinOp::Mul, lhs: rank, rhs: word }),
        None => word,
    }
}

/// Computes a flat element address after the dimension words.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_element_address_by_width(
    mb: &mut MirBuilder,
    base: ValueId,
    index: ValueId,
    width: ValueId,
    header: ValueId,
) -> ValueId {
    let i32t = MirType::I32;
    let offset = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: index,
            rhs: width,
        },
    );
    let data = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: base,
            rhs: header,
        },
    );
    mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: data,
            rhs: offset,
        },
    )
}


/// A synthesized MIR body for `[RuntimeProvided] System.Array.CopyCore(src, srcIndex, dst, dstIndex,
/// length)` -- the bulk element move behind `Array.Copy`, and the reason a copy is one operation instead
/// of one boxed read and one unboxed write per element.
///
/// Arrays with the same descriptor can copy the bytes directly, and so can two arrays
/// of integers, enums or pointers whose elements share a copy class.
/// Returning false sends the caller through the checked element loop for boxing and
/// covariant stores. A pair that has to be converted, or that .NET refuses, has met
/// [`array_conversions::copy`] before.
///
/// OVERLAP is handled rather than declined, because the contract says the range moves "as if through a
/// temporary" and the only source of overlap is one array copied onto itself. `CopyBlock` is a FORWARD
/// byte loop -- a `memcpy` -- so it is correct only when the destination does not start above the source;
/// the other direction gets a descending byte loop here. Disjoint ranges are correct either way, so the
/// single address compare decides without needing to test for overlap.
///
/// No allocation or collection can interrupt the copy. A reference element
/// moves as a pointer, just as it does in a field store. Only a rejected
/// pair of arrays can require allocation of an exception.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn array_copy_core_body() -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt, i32t, objt, i32t, i32t]);
    let (src, src_index, dst, dst_index, length) = (
        params[0], params[1], params[2], params[3], params[4],
    );
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };

    let decline = mb.block();
    let accept = mb.block();
    let paired = mb.block();

    mb.at(0);
    let dst_base = mb.emit(
        i32t,
        Inst::Convert {
            value: dst,
            kind: ConvKind::RefToInt,
        },
    );
    let src_desc = mb.emit(i32t, Inst::LoadTypeDesc { object: src });
    let dst_desc = mb.emit(i32t, Inst::LoadTypeDesc { object: dst });
    let same_type = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: src_desc,
            rhs: dst_desc,
        },
    );
    mb.branch(same_type, accept, paired);

    // Elements of two types that differ only in the sign of an integer, or in the enum that names it, are copied as
    // they are. Such arrays can also be cast to one another (ECMA-335 III.4.3), so a call can reach this with
    // arrays of two types where its arguments have one. The class word tells such types. In an array of an
    // interface the same word is the interface's tag, so both arrays have to hold values.
    mb.at(paired);
    let word = |descriptor, offset| Inst::DescriptorWord { descriptor, offset };
    let zero = mb.emit(i32t, c(i64::from(ELEMENT_KIND_REFERENCE)));
    let holds_values = |mb: &mut MirBuilder, desc| {
        let kind = mb.emit(i32t, word(desc, 4));
        mb.emit(i32t, Inst::Compare { op: CmpOp::Ne, lhs: kind, rhs: zero })
    };
    let src_values = holds_values(&mut mb, src_desc);
    let dst_values = holds_values(&mut mb, dst_desc);
    let values = mb.emit(i32t, Inst::Binary { op: BinOp::And, lhs: src_values, rhs: dst_values });
    let classes = mb.block();
    mb.branch(values, classes, decline);

    mb.at(classes);
    let src_class = mb.emit(i32t, word(src_desc, crate::resolver::ARRAY_CAST_CLASS_OFFSET));
    let dst_class = mb.emit(i32t, word(dst_desc, crate::resolver::ARRAY_CAST_CLASS_OFFSET));
    let known = mb.emit(i32t, Inst::Compare { op: CmpOp::Ne, lhs: src_class, rhs: zero });
    let equal = mb.emit(i32t, Inst::Compare { op: CmpOp::Eq, lhs: src_class, rhs: dst_class });
    let one_class = mb.emit(i32t, Inst::Binary { op: BinOp::And, lhs: known, rhs: equal });
    mb.branch(one_class, accept, decline);

    mb.at(decline);
    let zero = mb.emit(i32t, c(0));
    mb.ret(zero);

    mb.at(accept);
    let (base, width, rank) = array_element_width(&mut mb, src, decline, ArrayShape::AnyRank);
    let header = array_header_bytes(&mut mb, rank);
    let bytes = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: length,
            rhs: width,
        },
    );
    let nothing_to_do = mb.block();
    let move_range = mb.block();
    let zero2 = mb.emit(i32t, c(0));
    let empty = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::SignedLe,
            lhs: bytes,
            rhs: zero2,
        },
    );
    mb.branch(empty, nothing_to_do, move_range);

    mb.at(nothing_to_do);
    let one = mb.emit(i32t, c(1));
    mb.ret(one);

    mb.at(move_range);
    let src_addr = array_element_address_by_width(&mut mb, base, src_index, width, header);
    let dst_addr = array_element_address_by_width(&mut mb, dst_base, dst_index, width, header);
    emit_overlap_safe_move(&mut mb, dst_addr, src_addr, bytes);
    let ok = mb.emit(i32t, c(1));
    mb.ret(ok);

    mb.finish(Some(i32t))
}

/// Emit an overlap-safe byte move of `bytes` from `src_addr` to `dst_addr`, leaving the builder
/// positioned in the block both arms rejoin.
///
/// [`Inst::CopyBlock`] is the CLI's `cpblk` and is NOT defined on overlapping ranges, so a
/// destination that starts INSIDE the source has to be filled from the last byte down or it reads
/// bytes it has already overwritten.
///
/// EXTRACTED RATHER THAN WRITTEN TWICE. `Array.Copy` and `Buffer.BlockCopy` are two spellings of one
/// move -- element-scaled and byte-granular -- and an overlap rule living in one of them is the shape
/// that gains its next correction in the other and not in this one.
fn emit_overlap_safe_move(
    mb: &mut MirBuilder,
    dst_addr: ValueId,
    src_addr: ValueId,
    bytes: ValueId,
) {
    let i32t = MirType::I32;
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };
    let join = mb.block();
    let overlaps_forward = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::UnsignedGt,
            lhs: dst_addr,
            rhs: src_addr,
        },
    );
    let backward = mb.block();
    let forward = mb.block();
    mb.branch(overlaps_forward, backward, forward);

    mb.at(forward);
    mb.side(Inst::CopyBlock {
        dst: dst_addr,
        src: src_addr,
        size: bytes,
    });
    mb.jump(join, alloc::vec![]);

    mb.at(backward);
    let one_b = mb.emit(i32t, c(1));
    let last = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Sub,
            lhs: bytes,
            rhs: one_b,
        },
    );
    let loop_head = mb.block();
    let latch = mb.block();
    mb.jump(loop_head, alloc::vec![last]);

    let index = mb.enter(loop_head, &[i32t])[0];
    let src_at = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: src_addr,
            rhs: index,
        },
    );
    let byte = mb.emit(
        i32t,
        Inst::Load {
            address: src_at,
            width: 1,
            signed: false,
        },
    );
    let dst_at = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: dst_addr,
            rhs: index,
        },
    );
    mb.side(Inst::Store {
        address: dst_at,
        value: byte,
        width: 1,
    });
    let one_l = mb.emit(i32t, c(1));
    let next = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Sub,
            lhs: index,
            rhs: one_l,
        },
    );
    let zero_l = mb.emit(i32t, c(0));
    let more = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::SignedGe,
            lhs: next,
            rhs: zero_l,
        },
    );
    mb.branch(more, latch, join);

    mb.at(latch);
    mb.jump(loop_head, alloc::vec![next]);

    mb.at(join);
}

/// `System.Buffer.ByteLength`'s seam: the element count times the element width, or **-1** when the
/// array's element type is not one `Buffer` measures.
///
/// The -1 is the sentinel corlib's wrapper turns into `ArgumentException`, and it is exactly what
/// [`array_element_shift`]'s decline edge means -- a non-vector, or an element kind with no stride.
/// So the two agree by construction rather than by a second list of accepted types.
///
/// Unsynthesized, this answered its placeholder `-1` for EVERY array, so `Buffer.ByteLength` threw on
/// a plain `int[]` and `Buffer.BlockCopy` -- which validates through it -- could not copy anything.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn buffer_byte_length_body() -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let array = params[0];
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };
    let decline = mb.block();

    mb.at(0);
    let (base, shift, kind, _) =
        array_element_shift(&mut mb, array, decline, decline, ArrayShape::Vector);
    let reference_kind = mb.emit(
        i32t,
        Inst::ConstInt {
            ty: i32t,
            value: i64::from(crate::resolver::ELEMENT_KIND_REFERENCE),
        },
    );
    let is_reference = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: kind,
            rhs: reference_kind,
        },
    );
    let measure = mb.block();
    mb.branch(is_reference, decline, measure);

    mb.at(measure);
    let len = mb.emit(
        i32t,
        Inst::Load {
            address: base,
            width: 4,
            signed: false,
        },
    );
    let bytes = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Shl,
            lhs: len,
            rhs: shift,
        },
    );
    mb.ret(bytes);

    mb.at(decline);
    let not_primitive = mb.emit(i32t, c(-1));
    mb.ret(not_primitive);

    mb.finish(Some(i32t))
}

/// `System.Buffer.BlockCopy`'s seam: `count` BYTES from `src`'s byte image at `src_offset` into
/// `dst`'s at `dst_offset`.
///
/// No element width is consulted and none is needed -- the offsets and the count are already byte
/// quantities, which is the whole difference between this and `Array.Copy`. The wrapper has range-
/// and type-checked everything by the time this runs (it validates through
/// [`buffer_byte_length_body`]), so the only work left is the move, and it is overlap-safe because
/// .NET's is: `Buffer.BlockCopy` within one array is a defined operation.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn buffer_block_copy_body() -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt, i32t, objt, i32t, i32t]);
    let (src, src_offset, dst, dst_offset, count) =
        (params[0], params[1], params[2], params[3], params[4]);

    mb.at(0);
    let data = |mb: &mut MirBuilder, array: ValueId, offset: ValueId| {
        let base = mb.emit(
            i32t,
            Inst::Convert {
                value: array,
                kind: ConvKind::RefToInt,
            },
        );
        let four = mb.emit(
            i32t,
            Inst::ConstInt {
                ty: i32t,
                value: 4,
            },
        );
        let start = mb.emit(
            i32t,
            Inst::Binary {
                op: BinOp::Add,
                lhs: base,
                rhs: four,
            },
        );
        mb.emit(
            i32t,
            Inst::Binary {
                op: BinOp::Add,
                lhs: start,
                rhs: offset,
            },
        )
    };
    let src_addr = data(&mut mb, src, src_offset);
    let dst_addr = data(&mut mb, dst, dst_offset);
    emit_overlap_safe_move(&mut mb, dst_addr, src_addr, count);
    mb.ret_void();

    mb.finish(None)
}

/// Emits the null test a synthesized reader makes before it reads through its receiver: a null one stores
/// `NullReferenceException`'s tag in the in-flight word and returns zero, which is what a throw with no
/// handler leaves -- so the caller's post-call test sees the tag and routes it, in its own `catch` or a
/// caller's. These readers reach their data through a COMPUTED address (`Convert` + `Load`, or the type
/// descriptor), and only a `FieldLoad` through the reference carries the backends' own null test.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn emit_receiver_null_test(mb: &mut MirBuilder, receiver: ValueId) {
    let i32t = MirType::I32;
    let raise = mb.block();
    let ok = mb.block();
    let null = mb.emit(
        MirType::ObjectRef,
        Inst::ConstInt {
            ty: MirType::ObjectRef,
            value: 0,
        },
    );
    let is_null = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: receiver,
            rhs: null,
        },
    );
    mb.branch(is_null, raise, ok);
    mb.at(raise);
    let tag = mb.emit(
        i32t,
        Inst::ConstInt {
            ty: i32t,
            value: i64::from(cil::InlineCheck::NullReference.tag()),
        },
    );
    mb.publish_exception(tag, Some(null));
    let zero = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 0 });
    mb.ret(zero);
    mb.at(ok);
}

/// A synthesized MIR body for `System.String.get_Chars(int)`: the `u16` at `this + 4 + 2*i`, zero-extended.
///
/// A null receiver raises NullReferenceException ahead of that load rather than reading at `4 + 2*i`, which
/// on ARM answers whatever sits in low memory and on RISC-V faults.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
fn string_char_at_body() -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt, i32t]);
    let (text, index) = (params[0], params[1]);
    mb.at(0);
    emit_receiver_null_test(&mut mb, text);
    let base = mb.emit(
        i32t,
        Inst::Convert {
            value: text,
            kind: ConvKind::RefToInt,
        },
    );
    let two = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 2 });
    let offset = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: index,
            rhs: two,
        },
    );
    let header = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 4 });
    let start = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: base,
            rhs: header,
        },
    );
    let at = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: start,
            rhs: offset,
        },
    );
    let unit = mb.emit(
        i32t,
        Inst::Load {
            address: at,
            width: 2,
            signed: false,
        },
    );
    mb.ret(unit);
    mb.finish(Some(i32t))
}

/// Multiplies the dimension lengths of a marked array. An unmarked descriptor uses
/// the first payload word as the element count.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn array_total_length_body() -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let array = params[0];

    let plain = mb.block();

    mb.at(0);
    let word0 = mb.emit(
        i32t,
        Inst::FieldLoad {
            base: array,
            offset: 0,
        },
    );
    let (base, rank) = array_descriptor_rank(&mut mb, array, plain);
    let count = array_dimension_product(&mut mb, base, rank, word0);
    mb.ret(count);
    mb.at(plain);
    mb.ret(word0);
    mb.finish(Some(i32t))
}

#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_dimension_product(
    mb: &mut MirBuilder,
    base: ValueId,
    rank: ValueId,
    first: ValueId,
) -> ValueId {
    let i32t = MirType::I32;
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };
    let plain = mb.block();
    let product = mb.block();
    let join = mb.block();
    let one = mb.emit(i32t, c(1));
    let multi = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::UnsignedGt,
            lhs: rank,
            rhs: one,
        },
    );
    mb.branch(multi, product, plain);

    mb.at(plain);
    mb.jump(join, alloc::vec![first]);

    mb.at(product);
    let four = mb.emit(i32t, c(4));
    let loop_head = mb.block();
    let latch = mb.block();
    let done = mb.block();
    let one_l = mb.emit(i32t, c(1));
    mb.jump(loop_head, alloc::vec![one_l, first]);

    let carried = mb.enter(loop_head, &[i32t, i32t]);
    let (index, acc) = (carried[0], carried[1]);
    let offset = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: index,
            rhs: four,
        },
    );
    let at = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: base,
            rhs: offset,
        },
    );
    let dim = mb.emit(
        i32t,
        Inst::Load {
            address: at,
            width: 4,
            signed: false,
        },
    );
    let next_acc = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: acc,
            rhs: dim,
        },
    );
    let step = mb.emit(i32t, c(1));
    let next_index = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: index,
            rhs: step,
        },
    );
    let more = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::UnsignedLt,
            lhs: next_index,
            rhs: rank,
        },
    );
    mb.branch(more, latch, done);

    mb.at(latch);
    mb.jump(loop_head, alloc::vec![next_index, next_acc]);

    mb.at(done);
    mb.jump(join, alloc::vec![next_acc]);
    mb.enter(join, &[i32t])[0]
}

/// Reads the dimension count from the array descriptor.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn array_rank_body() -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let array = params[0];
    let trap = mb.block();
    mb.at(0);
    emit_receiver_null_test(&mut mb, array);
    let (_, rank) = array_descriptor_rank(&mut mb, array, trap);
    mb.ret(rank);
    mb.at(trap);
    mb.unreachable();
    mb.finish(Some(i32t))
}

/// `Array.GetLength(int)`: the length of the dimension that the caller names, which is a word of the array's header. A dimension that the
/// array does not have raises `IndexOutOfRangeException` (ECMA-335 6th ed IV.5.3, System.Array).
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn array_get_length_body() -> Function {
    let i32t = MirType::I32;
    let (mut mb, params) = MirBuilder::new(&[MirType::ObjectRef, i32t]);
    let (array, dimension) = (params[0], params[1]);
    let trap = mb.block();
    mb.at(0);
    emit_receiver_null_test(&mut mb, array);
    let (base, rank) = array_descriptor_rank(&mut mb, array, trap);
    let has_it = mb.emit(i32t, Inst::Compare { op: CmpOp::UnsignedLt, lhs: dimension, rhs: rank });
    let read = mb.block();
    let missing = mb.block();
    mb.branch(has_it, read, missing);

    mb.at(read);
    let two = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 2 });
    let offset = mb.emit(i32t, Inst::Binary { op: BinOp::Shl, lhs: dimension, rhs: two });
    let address = mb.emit(i32t, Inst::Binary { op: BinOp::Add, lhs: base, rhs: offset });
    let length = mb.emit(i32t, Inst::Load { address, width: 4, signed: false });
    mb.ret(length);

    mb.at(missing);
    raise_from_array_accessor(&mut mb, "IndexOutOfRangeException", ARRAY_DIMENSION_REFUSAL, Some(i32t));

    mb.at(trap);
    mb.unreachable();
    mb.finish(Some(i32t))
}

/// Reads an array's payload address and the rank recorded in its descriptor.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_descriptor_rank(
    mb: &mut MirBuilder,
    array: ValueId,
    trap: usize,
) -> (ValueId, ValueId) {
    let i32t = MirType::I32;
    let base = mb.emit(
        i32t,
        Inst::Convert {
            value: array,
            kind: ConvKind::RefToInt,
        },
    );
    let desc = mb.emit(i32t, Inst::LoadTypeDesc { object: array });
    let word0 = mb.emit(
        i32t,
        Inst::Load {
            address: desc,
            width: 4,
            signed: false,
        },
    );
    (base, marked_array_rank(mb, word0, trap))
}

#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn marked_array_rank(mb: &mut MirBuilder, word0: ValueId, trap: usize) -> ValueId {
    let i32t = MirType::I32;
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };
    #[allow(clippy::cast_possible_wrap)]
    let mask = c(i64::from(crate::resolver::ARRAY_DESC_MARK_MASK as i32));
    #[allow(clippy::cast_possible_wrap)]
    let mark = c(i64::from(crate::resolver::ARRAY_DESC_MARK as i32));
    let mask_v = mb.emit(i32t, mask);
    let marked_bits = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::And,
            lhs: word0,
            rhs: mask_v,
        },
    );
    let mark_v = mb.emit(i32t, mark);
    let is_array = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: marked_bits,
            rhs: mark_v,
        },
    );
    let rank_block = mb.block();
    mb.branch(is_array, rank_block, trap);

    mb.at(rank_block);
    mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Sub,
            lhs: word0,
            rhs: marked_bits,
        },
    )
}

#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn check_flat_array_index(
    mb: &mut MirBuilder,
    base: ValueId,
    rank: Option<ValueId>,
    index: ValueId,
    trap: usize,
) {
    let i32t = MirType::I32;
    let first = mb.emit(i32t, Inst::Load { address: base, width: 4, signed: false });
    let count = match rank {
        Some(rank) => array_dimension_product(mb, base, rank, first),
        None => first,
    };
    let in_range = mb.emit(i32t, Inst::Compare { op: CmpOp::UnsignedLt, lhs: index, rhs: count });
    let valid = mb.block();
    mb.branch(in_range, valid, trap);
    mb.at(valid);
}

/// The message of the `NotSupportedException` an untyped array accessor raises for a `Nullable<T>`
/// element whose descriptor names no `T` to box its value as.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
const NULLABLE_ELEMENT_REFUSAL: &str =
    "Reading or writing an element of a Nullable<T> array as an object is not supported.";

/// The message of the `InvalidCastException` `Array.SetValue` raises for a box its element cannot hold, in
/// .NET's words.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
const ARRAY_STORE_REFUSAL: &str = "Object cannot be stored in an array of this type.";

/// The message of the `ArrayTypeMismatchException` `Array.Copy` raises for a pair of arrays whose
/// elements cannot be copied from one to the other, in .NET's words.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
const ARRAY_PAIR_REFUSAL: &str = "Source array type cannot be assigned to destination array type.";

/// The message of the `IndexOutOfRangeException` `Array.GetLength` raises for a dimension that the array does not have, in .NET's words.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
const ARRAY_DIMENSION_REFUSAL: &str = "Array does not have that many dimensions.";

/// Array accessors, Monitor and decimal overflow supply their own error text. A native
/// image needs a separate exception object for each such failure, even when
/// the caller catches it through a base class.
///
/// Resolve the type when the assembly and its field layout are available.
/// The string constructors of these exceptions only set `Exception._message`.
/// The allocator checks for exhaustion before the field store can run.
fn materialize_seam_exceptions(
    resolver: &MetadataResolver<'_>,
    body: &mut Function,
    decimal: bool,
) -> Result<(), cil::CilError> {
    use cil::{CallResolver, CilError::BadOperand};
    for block in &mut body.blocks {
        let insts = &mut block.insts;
        for i in (0..insts.len()).rev() {
            let Inst::StaticStore {
                owner: StaticOwner::Own, offset: cil::G_EXCEPTION_MESSAGE_OFFSET, value: message,
            } = insts[i].1 else { continue };
            let definition = |id| insts[..i].iter().position(|(v, _)| *v == id);
            let Some(source) = definition(message) else { continue };
            if !decimal && !matches!(insts[source].1, Inst::StringLiteral { .. }) {
                continue;
            }
            // publish_exception writes the tag immediately after the payload.
            let Some((_, Inst::StaticStore {
                owner: StaticOwner::Own, offset: cil::G_EXCEPTION_TAG_OFFSET, value,
            })) = insts.get(i + 1) else { return Err(BadOperand) };
            let Inst::ConstInt { value: tag, .. } = insts[definition(*value).ok_or(BadOperand)?].1
            else { return Err(BadOperand) };
            let (namespace, class) = if decimal {
                // Integer and decimal overflow have the same tag. Set the decimal
                // message here while the operation that failed is still known.
                if i64::from(cil::ImplicitFault::OVERFLOW.tag()) != tag {
                    continue;
                }
                if !matches!(insts[source].1, Inst::ConstInt { ty: MirType::ObjectRef, value: 0 }) {
                    return Err(BadOperand);
                }
                insts[source].1 = Inst::StringLiteral {
                    utf16: "Value was either too large or too small for a Decimal.".encode_utf16().collect(),
                };
                ("System", "OverflowException")
            } else {
                [
                    ("System", "ArgumentException"),
                    ("System", "IndexOutOfRangeException"),
                    ("System", "InvalidCastException"),
                    ("System", "NotSupportedException"),
                    ("System", "ArrayTypeMismatchException"),
                    ("System.Threading", "SynchronizationLockException"),
                ].into_iter().find(|(ns, name)| {
                    i64::from(lamella_metadata::exception_tag_for_name(ns, name)) == tag
                }).ok_or(BadOperand)?
            };
            let ty = resolver.assembly().find_type(namespace, class).ok_or(BadOperand)?;
            let layout = resolver.catch_binding_layout(&lamella_cil::Operand::Token(ty.token())).ok_or(BadOperand)?;
            let offset = resolver.exception_message_offset()
                .filter(|offset| layout.reference_offsets.contains(offset)).ok_or(BadOperand)?;
            let object = ValueId(body.value_types.len() as u32);
            body.value_types.push(MirType::ObjectRef);
            let store = ValueId(body.value_types.len() as u32);
            body.value_types.push(MirType::I32);
            if let Inst::StaticStore { value, .. } = &mut insts[i].1 {
                *value = object;
            }
            insts.splice(i..i, [
                (object, Inst::Alloc {
                    handle: layout.handle, payload_size: layout.size,
                    ref_offsets: layout.reference_offsets.into_boxed_slice(),
                }),
                (store, Inst::FieldStore { base: object, offset, value: message }),
            ]);
        }
    }
    Ok(())
}

/// Returns from the array accessor with an exception pending. Keep the literal
/// and the tag in the same block for [`materialize_seam_exceptions`].
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn raise_from_array_accessor(mb: &mut MirBuilder, name: &str, message: &str, result: Option<MirType>) {
    let i32t = MirType::I32;
    let message = mb.emit(
        MirType::ObjectRef,
        Inst::StringLiteral { utf16: message.encode_utf16().collect() },
    );
    let tag = lamella_metadata::exception_tag_for_name("System", name);
    let tag = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: i64::from(tag) });
    mb.publish_exception(tag, Some(message));
    match result {
        Some(ty) => {
            let none = mb.emit(ty, cil::zero_inst(ty));
            mb.ret(none);
        }
        None => mb.ret_void(),
    }
}

/// The language permits an exception here (ECMA-334 7th ed 23.5.2, Pointer
/// arrays). Like .NET, both accessors reject a pointer element after checking
/// the rank and index, even for a null value.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn reject_pointer_element(mb: &mut MirBuilder, kind: ValueId, result: Option<MirType>) {
    let pointer = is_pointer_element(mb, kind);
    let refuse = mb.block();
    let ordinary = mb.block();
    mb.branch(pointer, refuse, ordinary);
    mb.at(refuse);
    raise_from_array_accessor(mb, "NotSupportedException", "Specified type is not supported", result);
    mb.at(ordinary);
}

/// Branches on the array's element `kind`, read from its descriptor, and answers two blocks, where the
/// builder is not yet placed: the first for a `Nullable<T>` element, the second for every other.
///
/// A `Nullable<T>` element boxes as its value, a `T`, or as a null reference when it has none
/// (ECMA-335 6th ed III.4.1), not as the element itself, so these accessors cannot box or unbox it as
/// the type its `element_desc@16` names.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn branch_on_nullable_element(mb: &mut MirBuilder, kind: ValueId) -> (usize, usize) {
    let i32t = MirType::I32;
    let nullable = mb.emit(
        i32t,
        Inst::ConstInt { ty: i32t, value: i64::from(crate::resolver::ELEMENT_KIND_NULLABLE) },
    );
    let is_nullable = mb.emit(i32t, Inst::Compare { op: CmpOp::Eq, lhs: kind, rhs: nullable });
    let nullable_block = mb.block();
    let element = mb.block();
    mb.branch(is_nullable, nullable_block, element);
    (nullable_block, element)
}

/// The descriptor a box of a `Nullable<T>` element's value carries, `T`'s, which the element's
/// descriptor names in its link word, base_ptr@12 (`TypeMeta::pointee`), read as a REL_DESC as
/// `element_desc@16` is. Where the array names no element, or the element names no `T`, it raises
/// `System.NotSupportedException` and returns (`null` when the accessor returns `result`), so an element
/// whose value cannot be boxed is refused with an exception a caller can catch.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn nullable_value_descriptor(mb: &mut MirBuilder, desc: ValueId, result: Option<MirType>) -> ValueId {
    let i32t = MirType::I32;
    let refuse = mb.block();
    let element_desc = array_element_descriptor(mb, desc, refuse);
    let twelve = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 12 });
    let link_slot = mb.emit(i32t, Inst::Binary { op: BinOp::Add, lhs: element_desc, rhs: twelve });
    let link = mb.emit(i32t, Inst::Load { address: link_slot, width: 4, signed: false });
    let named = mb.block();
    mb.branch(link, named, refuse);

    mb.at(refuse);
    raise_from_array_accessor(mb, "NotSupportedException", NULLABLE_ELEMENT_REFUSAL, result);

    mb.at(named);
    mb.emit(i32t, Inst::Binary { op: BinOp::Add, lhs: element_desc, rhs: link })
}

/// The payload size of `value_desc`, a `Nullable<T>` element's `T`, branching to `trap` unless it is
/// less than the element's `width`: the flag leads the element and the value ends it, so the value
/// sits at `width` less this size, after the flag.
///
/// The build names a `T` only for an element laid that way (`MetadataResolver::nullable_value_box`), so
/// the test cannot fail on a descriptor the build laid. A body that trusted the layout would read or
/// write outside the element if the two ever parted, so it checks rather than trusts, as the value
/// path checks its box's payload against the element's width.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn nullable_value_size(mb: &mut MirBuilder, value_desc: ValueId, width: ValueId, trap: usize) -> ValueId {
    let i32t = MirType::I32;
    let size = mb.emit(i32t, Inst::Load { address: value_desc, width: 4, signed: false });
    let fits = mb.emit(i32t, Inst::Compare { op: CmpOp::UnsignedLt, lhs: size, rhs: width });
    let sized = mb.block();
    mb.branch(fits, sized, trap);
    mb.at(sized);
    size
}

/// Reads a vector element for a public runtime-provided single-index getter.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn array_get_value_body() -> Function {
    array_value_read(ArrayShape::Vector)
}

/// Reads a reference directly or copies a value into a box of its declared element type.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_value_read(shape: ArrayShape) -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt, i32t]);
    let (array, index) = (params[0], params[1]);
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };

    let trap = mb.block();
    mb.at(0);
    let (base, width, rank) = array_element_width(&mut mb, array, trap, shape);
    let header = array_header_bytes(&mut mb, rank);
    check_flat_array_index(&mut mb, base, rank, index, trap);

    let desc = mb.emit(i32t, Inst::LoadTypeDesc { object: array });
    let four = mb.emit(i32t, c(4));
    let kind_slot = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: desc,
            rhs: four,
        },
    );
    let kind = mb.emit(
        i32t,
        Inst::Load {
            address: kind_slot,
            width: 4,
            signed: false,
        },
    );
    reject_pointer_element(&mut mb, kind, Some(objt));
    let reference = mb.emit(i32t, c(i64::from(crate::resolver::ELEMENT_KIND_REFERENCE)));
    let is_reference = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: kind,
            rhs: reference,
        },
    );
    let read_block = mb.block();
    let box_block = mb.block();
    mb.branch(is_reference, read_block, box_block);

    mb.at(read_block);
    let addr = array_element_address_by_width(&mut mb, base, index, width, header);
    let slot = mb.emit(
        i32t,
        Inst::Load {
            address: addr,
            width: 4,
            signed: false,
        },
    );
    let element = mb.emit(
        objt,
        Inst::Convert {
            value: slot,
            kind: ConvKind::IntToRef,
        },
    );
    mb.ret(element);

    mb.at(box_block);
    let (nullable_block, element_block) = branch_on_nullable_element(&mut mb, kind);

    mb.at(nullable_block);
    let value_desc = nullable_value_descriptor(&mut mb, desc, Some(objt));
    let value_size = nullable_value_size(&mut mb, value_desc, width, trap);
    let flag_at = array_element_address_by_width(&mut mb, base, index, width, header);
    let flag = mb.emit(i32t, Inst::Load { address: flag_at, width: 1, signed: false });
    let present = mb.block();
    let absent = mb.block();
    mb.branch(flag, present, absent);

    mb.at(absent);
    let no_value = mb.emit(objt, cil::zero_inst(objt));
    mb.ret(no_value);

    mb.at(present);
    let boxed_value = mb.emit(
        objt,
        Inst::AllocDescribed {
            descriptor: value_desc,
            payload_size: value_size,
        },
    );
    let moved_array = mb.emit(i32t, Inst::Convert { value: array, kind: ConvKind::RefToInt });
    let moved_element = array_element_address_by_width(&mut mb, moved_array, index, width, header);
    let value_offset = mb.emit(i32t, Inst::Binary { op: BinOp::Sub, lhs: width, rhs: value_size });
    let value_at = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: moved_element,
            rhs: value_offset,
        },
    );
    let boxed_at = mb.emit(i32t, Inst::Convert { value: boxed_value, kind: ConvKind::RefToInt });
    mb.side(Inst::CopyBlock {
        dst: boxed_at,
        src: value_at,
        size: value_size,
    });
    mb.ret(boxed_value);

    mb.at(element_block);
    let element_desc = array_element_descriptor(&mut mb, desc, trap);
    let payload = mb.emit(
        i32t,
        Inst::Load {
            address: element_desc,
            width: 4,
            signed: false,
        },
    );
    let agree = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: payload,
            rhs: width,
        },
    );
    let alloc_block = mb.block();
    mb.branch(agree, alloc_block, trap);

    mb.at(alloc_block);
    let boxed = mb.emit(
        objt,
        Inst::AllocDescribed {
            descriptor: element_desc,
            payload_size: payload,
        },
    );
    let moved_base = mb.emit(
        i32t,
        Inst::Convert {
            value: array,
            kind: ConvKind::RefToInt,
        },
    );
    let source = array_element_address_by_width(&mut mb, moved_base, index, width, header);
    let destination = mb.emit(
        i32t,
        Inst::Convert {
            value: boxed,
            kind: ConvKind::RefToInt,
        },
    );
    mb.side(Inst::CopyBlock {
        dst: destination,
        src: source,
        size: payload,
    });
    mb.ret(boxed);

    mb.at(trap);
    mb.unreachable();

    mb.finish(Some(objt))
}

/// Writes a vector element for a public runtime-provided single-index setter.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn array_set_value_body() -> Function {
    array_value_write(ArrayShape::Vector)
}

/// Stores an assignable reference or the payload of an exact value-type box, and the default of a value type for a null.
/// Anything else is refused with InvalidCastException, as `Array.SetValue` refuses it. A number that `SetValue` widens has
/// met [`array_conversions::store`] before.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
fn array_value_write(shape: ArrayShape) -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt, objt, i32t]);
    let (array, value, index) = (params[0], params[1], params[2]);
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };

    let trap = mb.block();
    mb.at(0);
    let (base, width, rank) = array_element_width(&mut mb, array, trap, shape);
    let header = array_header_bytes(&mut mb, rank);
    check_flat_array_index(&mut mb, base, rank, index, trap);

    let desc = mb.emit(i32t, Inst::LoadTypeDesc { object: array });
    let four = mb.emit(i32t, c(4));
    let kind_slot = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: desc,
            rhs: four,
        },
    );
    let kind = mb.emit(
        i32t,
        Inst::Load {
            address: kind_slot,
            width: 4,
            signed: false,
        },
    );
    reject_pointer_element(&mut mb, kind, None);
    let reference = mb.emit(i32t, c(i64::from(crate::resolver::ELEMENT_KIND_REFERENCE)));
    let is_reference = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: kind,
            rhs: reference,
        },
    );
    let reference_block = mb.block();
    let value_block = mb.block();
    let refuse = mb.block();
    mb.branch(is_reference, reference_block, value_block);

    mb.at(reference_block);
    let value_bits = mb.emit(
        i32t,
        Inst::Convert {
            value,
            kind: ConvKind::RefToInt,
        },
    );
    let null = mb.emit(i32t, c(0));
    let is_null = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: value_bits,
            rhs: null,
        },
    );
    let null_block = mb.block();
    let typed_block = mb.block();
    mb.branch(is_null, null_block, typed_block);

    mb.at(null_block);
    let null_addr = array_element_address_by_width(&mut mb, base, index, width, header);
    mb.side(Inst::Store {
        address: null_addr,
        value: value_bits,
        width: 4,
    });
    mb.ret_void();

    mb.at(typed_block);
    let element_desc = array_element_descriptor(&mut mb, desc, trap);
    let value_desc = mb.emit(i32t, Inst::LoadTypeDesc { object: value });
    let assignable = mb.emit(
        i32t,
        Inst::CastClassScan {
            args: alloc::vec![value_desc, element_desc],
        },
    );
    let store_block = mb.block();
    let element_check = mb.block();
    mb.branch(assignable, store_block, element_check);

    mb.at(element_check);
    let compatible = mb.emit(
        i32t,
        Inst::ArrayStoreTypeTest {
            descriptor: value_desc,
            array_descriptor: desc,
        },
    );
    mb.branch(compatible, store_block, refuse);

    mb.at(store_block);
    let addr = array_element_address_by_width(&mut mb, base, index, width, header);
    mb.side(Inst::Store {
        address: addr,
        value: value_bits,
        width: 4,
    });
    mb.ret_void();

    // A null sets an element of any value type to its default, which for a `Nullable<T>` is no value.
    mb.at(value_block);
    let element_at = array_element_address_by_width(&mut mb, base, index, width, header);
    let given = mb.emit(i32t, Inst::Convert { value, kind: ConvKind::RefToInt });
    let clear = mb.emit(i32t, c(0));
    let has_box = mb.emit(i32t, Inst::Compare { op: CmpOp::Ne, lhs: given, rhs: clear });
    let given_block = mb.block();
    let cleared_block = mb.block();
    mb.branch(has_box, given_block, cleared_block);

    mb.at(cleared_block);
    mb.side(Inst::FillBlock {
        dst: element_at,
        value: clear,
        size: width,
    });
    mb.ret_void();

    mb.at(refuse);
    raise_from_array_accessor(&mut mb, "InvalidCastException", ARRAY_STORE_REFUSAL, None);

    mb.at(given_block);
    let given_desc = mb.emit(i32t, Inst::LoadTypeDesc { object: value });
    let (nullable_block, element_block) = branch_on_nullable_element(&mut mb, kind);

    mb.at(nullable_block);
    let value_desc = nullable_value_descriptor(&mut mb, desc, None);
    let exact = mb.emit(i32t, Inst::Compare { op: CmpOp::Eq, lhs: given_desc, rhs: value_desc });
    let take = mb.block();
    mb.branch(exact, take, refuse);

    mb.at(take);
    let value_size = nullable_value_size(&mut mb, value_desc, width, trap);
    let has_value = mb.emit(i32t, c(1));
    mb.side(Inst::Store {
        address: element_at,
        value: has_value,
        width: 1,
    });
    let value_offset = mb.emit(i32t, Inst::Binary { op: BinOp::Sub, lhs: width, rhs: value_size });
    let value_at = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: element_at,
            rhs: value_offset,
        },
    );
    mb.side(Inst::CopyBlock {
        dst: value_at,
        src: given,
        size: value_size,
    });
    mb.ret_void();

    mb.at(element_block);
    let element_desc_p = array_element_descriptor(&mut mb, desc, trap);
    let same_type = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: given_desc,
            rhs: element_desc_p,
        },
    );
    let size_block = mb.block();
    mb.branch(same_type, size_block, refuse);

    mb.at(size_block);
    let payload = mb.emit(
        i32t,
        Inst::Load {
            address: element_desc_p,
            width: 4,
            signed: false,
        },
    );
    let agree = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: payload,
            rhs: width,
        },
    );
    let copy_block = mb.block();
    mb.branch(agree, copy_block, trap);

    mb.at(copy_block);
    mb.side(Inst::CopyBlock {
        dst: element_at,
        src: given,
        size: payload,
    });
    mb.ret_void();

    mb.at(trap);
    mb.unreachable();

    mb.finish(None)
}

/// Copies a vector's length word and elements into an object with the same descriptor.
/// The source reference stays live across allocation so a moving collector can update it.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn array_clone_body() -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let array = params[0];
    let c = |v: i64| Inst::ConstInt { ty: i32t, value: v };

    let trap = mb.block();
    mb.at(0);
    let (base, width, _) = array_element_width(&mut mb, array, trap, ArrayShape::Vector);

    let length = mb.emit(
        i32t,
        Inst::Load {
            address: base,
            width: 4,
            signed: false,
        },
    );
    let bytes = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: length,
            rhs: width,
        },
    );
    let four = mb.emit(i32t, c(4));
    let payload = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Add,
            lhs: bytes,
            rhs: four,
        },
    );
    let desc = mb.emit(i32t, Inst::LoadTypeDesc { object: array });
    let clone = mb.emit(
        objt,
        Inst::AllocDescribed {
            descriptor: desc,
            payload_size: payload,
        },
    );
    let source = mb.emit(
        i32t,
        Inst::Convert {
            value: array,
            kind: ConvKind::RefToInt,
        },
    );
    let destination = mb.emit(
        i32t,
        Inst::Convert {
            value: clone,
            kind: ConvKind::RefToInt,
        },
    );
    mb.side(Inst::CopyBlock {
        dst: destination,
        src: source,
        size: payload,
    });
    mb.ret(clone);

    mb.at(trap);
    mb.unreachable();

    mb.finish(Some(objt))
}

/// A synthesized MIR body for `[RuntimeProvided] System.Object.MemberwiseClone()`: a new object of the
/// receiver's exact runtime type whose instance fields hold the receiver's values, a reference field's
/// value being the reference (ECMA-335 6th ed, IV.5.3, `System.Object`). A struct reaches it boxed, and
/// its copy is a second box of the same value.
///
/// The copy carries the receiver's own descriptor, so it answers `GetType`, casts and dispatch as the
/// receiver does. Its size is that descriptor's payload word, read at run time, so a derived object
/// copied through a base class's method copies every field its own type lays. The payload is copied byte
/// for byte after the allocation, from the receiver's reference as it stands there, since the allocation
/// can move the receiver.
///
/// A null receiver raises NullReferenceException, as .NET does. An array-form receiver, an array or a
/// string, traps: its size is not its descriptor's word 0. The class library calls this member on
/// neither, and C#'s protected access lets a program call it only on objects of its own classes.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn object_memberwise_clone_body() -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt]);
    let this = params[0];
    let check = mb.block();
    let copy = mb.block();
    let trap = mb.block();

    mb.at(0);
    mb.side(Inst::NullCheck { object: this });
    let descriptor = mb.emit(i32t, Inst::LoadTypeDesc { object: this });
    let zero = mb.emit(i32t, Inst::ConstInt { ty: i32t, value: 0 });
    let is_null = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: descriptor,
            rhs: zero,
        },
    );
    mb.branch(is_null, trap, check);

    mb.at(check);
    let payload = mb.emit(
        i32t,
        Inst::Load {
            address: descriptor,
            width: 4,
            signed: false,
        },
    );
    let shift = mb.emit(
        i32t,
        Inst::ConstInt {
            ty: i32t,
            value: 24,
        },
    );
    let high = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::ShrUnsigned,
            lhs: payload,
            rhs: shift,
        },
    );
    let mark = mb.emit(
        i32t,
        Inst::ConstInt {
            ty: i32t,
            value: i64::from(crate::resolver::ARRAY_DESC_MARK >> 24),
        },
    );
    let is_array = mb.emit(
        i32t,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: high,
            rhs: mark,
        },
    );
    mb.branch(is_array, trap, copy);

    mb.at(copy);
    let clone = mb.emit(
        objt,
        Inst::AllocDescribed {
            descriptor,
            payload_size: payload,
        },
    );
    let source = mb.emit(
        i32t,
        Inst::Convert {
            value: this,
            kind: ConvKind::RefToInt,
        },
    );
    let destination = mb.emit(
        i32t,
        Inst::Convert {
            value: clone,
            kind: ConvKind::RefToInt,
        },
    );
    mb.side(Inst::CopyBlock {
        dst: destination,
        src: source,
        size: payload,
    });
    mb.ret(clone);

    mb.at(trap);
    mb.unreachable();

    mb.finish(Some(objt))
}

/// A synthesized MIR body for `[RuntimeProvided] System.Array.ClearCore(array, index, length)` -- zeroing
/// an element range to its element default, which for every kind this descriptor scheme can name is a
/// zeroed byte range (`0` / `0.0` / `false` / `null` are all all-zero bits).
///
/// An element whose width cannot be determined traps before the range is written.
#[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
#[must_use]
pub fn array_clear_core_body() -> Function {
    let i32t = MirType::I32;
    let objt = MirType::ObjectRef;
    let (mut mb, params) = MirBuilder::new(&[objt, i32t, i32t]);
    let (array, index, length) = (params[0], params[1], params[2]);

    let trap = mb.block();
    mb.at(0);
    let (base, width, rank) = array_element_width(&mut mb, array, trap, ArrayShape::AnyRank);
    let header = array_header_bytes(&mut mb, rank);
    let addr = array_element_address_by_width(&mut mb, base, index, width, header);
    let bytes = mb.emit(
        i32t,
        Inst::Binary {
            op: BinOp::Mul,
            lhs: length,
            rhs: width,
        },
    );
    let zero = mb.emit(
        i32t,
        Inst::ConstInt {
            ty: i32t,
            value: 0,
        },
    );
    mb.side(Inst::FillBlock {
        dst: addr,
        value: zero,
        size: bytes,
    });
    mb.ret_void();

    mb.at(trap);
    mb.unreachable();

    mb.finish(None)
}

/// Maps a `[RuntimeProvided]` `System.Net.Dns` / `System.Net.Sockets.Socket` /
/// `System.Net.Security.TlsNative` seam static to the C-ABI extern the AOT links against in
/// `lamella-runtime-support-net`, the no_std staticlib that wraps the same `lamella-net-smoltcp` and
/// `lamella-tls-mbedtls` crates the interpreter binds. Returns `None` for any other method, which
/// keeps its normal lowering. Each extern mirrors its managed method's name, the whole table is
/// checked in one place against the staticlib's export list, and the marshalling
/// ([`runtime_seam_body`]) does not depend on the names.
fn net_seam_import(namespace: &str, type_name: &str, method: Option<&str>) -> Option<&'static str> {
    Some(match (namespace, type_name, method?) {
        ("System.Net", "Dns", "ResolveHost") => "lamella_net_resolve_host",
        ("System.Net.Sockets", "Socket", "ConnectStart") => "lamella_net_connect_start",
        ("System.Net.Sockets", "Socket", "ConnectPoll") => "lamella_thread_connect_poll",
        ("System.Net.Sockets", "Socket", "ListenStart") => "lamella_net_listen_start",
        ("System.Net.Sockets", "Socket", "AcceptPoll") => "lamella_thread_accept_poll",
        ("System.Net.Sockets", "Socket", "SendPoll") => "lamella_thread_send_poll",
        ("System.Net.Sockets", "Socket", "ReceivePoll") => "lamella_thread_recv_poll",
        ("System.Net.Sockets", "Socket", "LocalPort") => "lamella_net_local_port",
        ("System.Net.Sockets", "Socket", "SetRecvTimeout") => "lamella_net_set_recv_timeout",
        ("System.Net.Sockets", "Socket", "UdpMaxDatagram") => "lamella_net_udp_max_datagram",
        ("System.Net.Sockets", "Socket", "UdpBind") => "lamella_net_udp_bind",
        ("System.Net.Sockets", "Socket", "UdpSendTo") => "lamella_thread_udp_send_to",
        ("System.Net.Sockets", "Socket", "UdpReceiveFrom") => "lamella_thread_udp_receive_from",
        ("System.Net.Sockets", "Socket", "CloseSocket") => "lamella_net_close",
        ("System.Net.Security", "TlsNative", "ClientConfig") => "lamella_tls_client_config",
        ("System.Net.Security", "TlsNative", "ClientConfigIdentity") => "lamella_tls_client_config_identity",
        ("System.Net.Security", "TlsNative", "CheckIdentity") => "lamella_tls_check_identity",
        ("System.Net.Security", "TlsNative", "ClientNew") => "lamella_tls_client_new",
        ("System.Net.Security", "TlsNative", "ServerConfig") => "lamella_tls_server_config",
        ("System.Net.Security", "TlsNative", "ServerNew") => "lamella_tls_server_new",
        ("System.Net.Security", "TlsNative", "Process") => "lamella_tls_process",
        ("System.Net.Security", "TlsNative", "WantsWrite") => "lamella_tls_wants_write",
        ("System.Net.Security", "TlsNative", "WriteTls") => "lamella_tls_write_tls",
        ("System.Net.Security", "TlsNative", "ReadTls") => "lamella_tls_read_tls",
        ("System.Net.Security", "TlsNative", "ReadPlain") => "lamella_tls_read_plain",
        ("System.Net.Security", "TlsNative", "WritePlain") => "lamella_tls_write_plain",
        ("System.Net.Security", "TlsNative", "PeerCert") => "lamella_tls_peer_cert",
        ("System.Net.Security", "TlsNative", "PeerAlert") => "lamella_tls_peer_alert",
        ("System.Net.Security", "TlsNative", "SessionFlags") => "lamella_tls_session_flags",
        ("System.Net.Security", "TlsNative", "CloseNotify") => "lamella_tls_close_notify",
        ("System.Net.Security", "TlsNative", "CloseTls") => "lamella_tls_close",
        ("System.Net.Security", "TlsNative", "DefaultStack") => "lamella_tls_default_stack",
        _ => return None,
    })
}

/// Whether a net/TLS seam's `byte[]` buffer is a SLICE `(byte[] buffer, int offset, int count)` -- the
/// Send/Receive/Write/Read family, whose native ABI is `(h, buf*, len)` with the offset folded into `buf*`
/// and `len = count`. The address/config/cert seams pass a WHOLE array instead (`(arr + 4, arr.Length)`),
/// so they fold nothing. Keyed by method name because a byte[]-then-two-ints signature is ambiguous by
/// type alone (`ListenStart(addr, port, backlog)` is a whole array followed by two unrelated scalars).
fn net_seam_folds_buffer(method: Option<&str>) -> bool {
    matches!(
        method,
        Some(
            "SendPoll" | "ReceivePoll" | "UdpSendTo" | "UdpReceiveFrom" | "WriteTls" | "ReadTls" | "ReadPlain" | "WritePlain"
        )
    )
}

/// The C-ABI import for a `System.Threading.Thread` `[RuntimeProvided]` scheduler primitive whose
/// managed arguments pass straight through (YieldThread / JoinThread / SleepThread -> the
/// runtime-support cooperative scheduler). StartThread is deliberately NOT here: its body also passes
/// the compiled `ThreadEntry` helper's address, so it synthesizes via [`thread_start_body`].
fn thread_seam_import(namespace: &str, type_name: &str, method: Option<&str>) -> Option<&'static str> {
    if (namespace, type_name) != ("System.Threading", "Thread") {
        return None;
    }
    Some(match method? {
        "YieldThread" => "lamella_thread_yield",
        "JoinThread" => "lamella_thread_join",
        "SleepThread" => "lamella_thread_sleep",
        "ThreadFinished" => "lamella_thread_finished",
        _ => return None,
    })
}

/// The C-ABI import for a `System.Threading.Monitor` `[RuntimeProvided]` lock intrinsic (threading
/// Tier 3): the runtime-support per-object lock table behind C#'s `lock` statement and the
/// Wait/Pulse condition layer. Each takes the lock OBJECT, which [`runtime_seam_body`] marshals as
/// its raw address (`RefToInt`) -- the table keys on object addresses, so a locked object joins
/// the GC pin/relocate contract alongside `SCHED.entry_args`. A contended `lamella_monitor_enter`
/// BLOCKS its green thread (runnable bit cleared, `NotParked` -- the hand-off wake, invisible to
/// the reactor), so the seam is a park site like the `lamella_thread_*_poll` wrappers.
fn monitor_seam_import(
    namespace: &str,
    type_name: &str,
    method: Option<&str>,
) -> Option<&'static str> {
    if (namespace, type_name) != ("System.Threading", "Monitor") {
        return None;
    }
    Some(match method? {
        "EnterLock" => "lamella_monitor_enter",
        "ExitLock" => "lamella_monitor_exit",
        "TryEnterLock" => "lamella_monitor_try_enter",
        "IsEnteredLock" => "lamella_monitor_is_entered",
        "WaitLock" => "lamella_monitor_wait",
        "PulseLock" => "lamella_monitor_pulse",
        "PulseAllLock" => "lamella_monitor_pulse_all",
        _ => return None,
    })
}

/// Monitor.Exit, Wait, Pulse and PulseAll throw SynchronizationLockException
/// when the calling thread does not own the lock (ECMA-335 1st ed IV.5.2,
/// Base Class Library). Only the owner calls the native operation.
///
/// Exit reports a different message from the other three operations.
/// In a native object, `materialize_seam_exceptions` puts that message
/// in the exception while the operation that failed is still known.
fn monitor_owner_only_body(param_types: &[MirType], import: &str, target: SeamTarget) -> Function {
    let i32t = MirType::I32;
    let (mut b, params) = MirBuilder::new(param_types);
    let owned = b.block();
    let not_owned = b.block();
    let object = b.emit(i32t, Inst::Convert { value: params[0], kind: ConvKind::RefToInt });
    let held = b.emit(
        i32t,
        Inst::PInvoke { import: "lamella_monitor_is_entered".into(), args: vec![object] },
    );
    b.branch(held, owned, not_owned);
    b.at(owned);
    let args = core::iter::once(object).chain(params[1..].iter().copied()).collect();
    b.side(Inst::PInvoke { import: import.into(), args });
    b.ret_void();
    b.at(not_owned);
    let tag = lamella_metadata::exception_tag_for_name("System.Threading", "SynchronizationLockException");
    let tag = b.emit(i32t, Inst::ConstInt { ty: i32t, value: i64::from(tag) });
    let message = (target != SeamTarget::Flat).then(|| {
        let text = if import == "lamella_monitor_exit" {
            "The calling thread does not hold the lock."
        } else {
            "Object synchronization method was called from an unsynchronized block of code."
        };
        b.emit(MirType::ObjectRef, Inst::StringLiteral { utf16: text.encode_utf16().collect() })
    });
    b.publish_exception(tag, message);
    b.ret_void();
    b.finish(None)
}

/// Thread.CurrentThread returns the running object (ECMA-335 IV.5.3).
/// Pass Main and the optional new object as raw addresses. The scheduler
/// cannot collect during this call and keeps the result in its root table.
fn thread_current_body(reset: Option<u32>) -> Function {
    let (mut b, params) = MirBuilder::new(&[MirType::ObjectRef, MirType::ObjectRef]);
    let mut args: Vec<_> = params
        .into_iter()
        .map(|value| b.emit(MirType::I32, Inst::Convert { value, kind: ConvKind::RefToInt }))
        .collect();
    let import = if let Some(func) = reset {
        args.push(b.emit(MirType::I32, Inst::FuncAddr { func }));
        "lamella_thread_current_with_reset"
    } else {
        "lamella_thread_current"
    };
    let raw = b.emit(
        MirType::I32,
        Inst::PInvoke {
            import: import.into(),
            args,
        },
    );
    let thread = b.emit(
        MirType::ObjectRef,
        Inst::Convert { value: raw, kind: ConvKind::IntToRef },
    );
    b.ret(thread);
    b.finish(Some(MirType::ObjectRef))
}

/// Pass the Thread object to its compiled ThreadEntry. In libraries with
/// the two-argument StartThread, ThreadEntry takes the delegate itself.
fn thread_start_body(param_types: &[MirType], entry_func: u32) -> Function {
    let i32t = MirType::I32;
    let (mut b, params) = MirBuilder::new(param_types);
    let entry = b.emit(i32t, Inst::FuncAddr { func: entry_func });
    let argument = b.emit(
        i32t,
        Inst::Convert {
            value: params.get(2).copied().unwrap_or(params[0]),
            kind: ConvKind::RefToInt,
        },
    );
    let id = b.emit(
        i32t,
        Inst::PInvoke {
            import: "lamella_thread_start".into(),
            args: vec![entry, argument, params[1]],
        },
    );
    b.ret(id);
    b.finish(Some(i32t))
}

/// The MethodDef rid of `namespace.type_name::method` in `assembly` -- which IS its function index in
/// the rid-keyed function vec (the resolver's identity mapping), usable as an [`Inst::FuncAddr`]
/// target. `None` when the assembly predates the method (the caller degrades to the placeholder body).
fn find_method_rid(
    assembly: &Assembly,
    namespace: &str,
    type_name: &str,
    method: &str,
) -> Option<u32> {
    for type_def in assembly.type_defs() {
        if type_def.name().map(|n| (n.namespace, n.name)) == Some((namespace, type_name)) {
            for m in type_def.methods() {
                if m.name() == Some(method) {
                    return Some(m.rid());
                }
            }
        }
    }
    None
}

/// The synthesized body for a `Lamella.Hardware.Mmio.Read{8,16,32}(uint address)`: one `width`-byte
/// [`Inst::Load`] at the argument address (the IR's memory-mapped-I/O read primitive), ZERO-EXTENDED
/// to i32 and returned. Compiles to `ldrb`/`ldrh`/`ldr [r0]; bx lr` -- the interpreter's volatile-seam
/// binding and this body realize the same contract, so a driver proven on the interpreter reads the
/// same register at the same WIDTH (the sub-word forms reach an 8/16-bit register at an unaligned
/// address a 32-bit access would fault on an M0+/ARMv6-M part -- SAMD21 pinmux/clock control).
fn mmio_read_body(width: u32) -> Function {
    let i32t = MirType::I32;
    let (mut b, params) = MirBuilder::new(&[i32t]);
    let value = b.emit(
        i32t,
        Inst::Load {
            address: params[0],
            width,
            signed: false,
        },
    );
    b.ret(value);
    b.finish(Some(i32t))
}

/// The synthesized body for a `Lamella.Hardware.Mmio.Write{8,16,32}(uint address, T value)`: one
/// `width`-byte [`Inst::Store`] of the value argument (its low byte/halfword at a sub-word width) at
/// the address argument, then return -- `strb`/`strh`/`str`.
fn mmio_write_body(width: u32) -> Function {
    let i32t = MirType::I32;
    let (mut b, params) = MirBuilder::new(&[i32t, i32t]);
    b.side(Inst::Store {
        address: params[0],
        value: params[1],
        width,
    });
    b.ret_void();
    b.finish(None)
}

/// Returns a constant integer with the managed method's parameter types.
fn constant_i32_body(param_types: &[MirType], value: i64) -> Function {
    let (mut b, _params) = MirBuilder::new(param_types);
    let v = b.emit(
        MirType::I32,
        Inst::ConstInt {
            ty: MirType::I32,
            value,
        },
    );
    b.ret(v);
    b.finish(Some(MirType::I32))
}

/// A synthesized MIR body for a `System.Net` / `System.Net.Security` `[RuntimeProvided]` seam static (the
/// socket + TLS primitives). It MARSHALS the managed arguments to the C-ABI that the linked
/// `lamella-runtime-support-net` exports, calls it, and returns the result. The marshalling mirrors the
/// runtime's C-ABI exactly -- the same shape the interpreter's binding passes:
/// * a BUFFER SLICE (`fold_buffer`: a `byte[] buffer, int offset, int count` triple, as in Send/Receive/
///   Write/Read) crosses as ONE (ptr, len) pair with the offset FOLDED IN: `ptr = &buffer[offset]` (the
///   ObjectRef + 4 + offset) and `len = count`. The offset/count args are consumed, NOT passed separately --
///   the native `send_poll(h, buf*, len)` sends exactly the `[offset, offset+count)` slice.
/// * a WHOLE `byte[]` / `string` (an address, a cert buffer, a hostname) crosses as `(ptr = arr + 4, len =
///   arr.Length)` -- past the 4-byte header, the element/unit count at `arr + 0`.
/// * A scalar (`int`) passes straight through.
/// * The ROOTS of a TLS client's configuration, the first array of `ClientConfig` and `ClientConfigIdentity`,
///   do not cross at all: the class library passes null there, and the native side trusts its own roots.
/// Only the FIRST array of a `fold_buffer` seam is a slice; every seam has at most one such buffer.
///
/// `import` is the extern the object path resolves through the linker: ARM `lower_runtime_calls` and
/// RISC-V `rewrite_pinvoke` rewrite the emitted `PInvoke` to a `CallNative`, and WASM binds it to a
/// `lamella_native` host import. Phase A (single-threaded blocking): the seam is an alloc-free leaf call
/// with no safepoint inside, and the managed busy-poll loop (`while (Poll() == WouldBlock) {}`) re-passes
/// the buffer each call -- so no GC pin is needed until Phase B.
///
/// `param_types` are the managed argument MirTypes (the caller resolves them once through the canonical
/// [`mir_type`]); `parameters` are the same arguments' `SigType`s, which classify the marshalling.
pub fn runtime_seam_body(
    param_types: &[MirType],
    parameters: &[SigType],
    returns_value: bool,
    fold_buffer: bool,
    import: &str,
) -> Function {
    let i32t = MirType::I32;
    let (mut b, params) = MirBuilder::new(param_types);
    let mut native_args: Vec<ValueId> = Vec::new();
    let mut folded = false;
    let mut roots = matches!(import, "lamella_tls_client_config" | "lamella_tls_client_config_identity");
    let mut index = 0;
    while index < parameters.len() {
        let arg = params[index];
        match &parameters[index] {
            // A configuration's roots array, which may be null, is never read or passed: the native
            // side uses its built-in roots. A list whose roots are its third argument has no
            // protocol mask, so the default mask, zero, is passed in its place.
            SigType::SzArray(_) if roots => {
                roots = false;
                if index == 2 {
                    native_args.push(b.emit(i32t, Inst::ConstInt { ty: i32t, value: 0 }));
                }
            }
            SigType::SzArray(_) if fold_buffer && !folded => {
                let offset = params[index + 1];
                let count = params[index + 2];
                let addr = b.emit(i32t, Inst::Convert { value: arg, kind: ConvKind::RefToInt });
                let four = b.emit(i32t, Inst::ConstInt { ty: i32t, value: 4 });
                let base = b.emit(i32t, Inst::Binary { op: BinOp::Add, lhs: addr, rhs: four });
                let ptr = b.emit(i32t, Inst::Binary { op: BinOp::Add, lhs: base, rhs: offset });
                native_args.push(ptr);
                native_args.push(count);
                folded = true;
                index += 3;
                continue;
            }
            SigType::SzArray(_) | SigType::String => {
                let addr = b.emit(i32t, Inst::Convert { value: arg, kind: ConvKind::RefToInt });
                let four = b.emit(i32t, Inst::ConstInt { ty: i32t, value: 4 });
                let ptr = b.emit(i32t, Inst::Binary { op: BinOp::Add, lhs: addr, rhs: four });
                let len = b.emit(i32t, Inst::Load { address: addr, width: 4, signed: false });
                native_args.push(ptr);
                native_args.push(len);
            }
            SigType::Object | SigType::Class(_) => {
                let addr = b.emit(i32t, Inst::Convert { value: arg, kind: ConvKind::RefToInt });
                native_args.push(addr);
            }
            _ => native_args.push(arg),
        }
        index += 1;
    }
    if returns_value {
        let result = b.emit(
            i32t,
            Inst::PInvoke {
                import: import.into(),
                args: native_args,
            },
        );
        b.ret(result);
        b.finish(Some(i32t))
    } else {
        b.side(Inst::PInvoke {
            import: import.into(),
            args: native_args,
        });
        b.ret_void();
        b.finish(None)
    }
}

#[cfg(all(test, feature = "arm32"))]
mod tests {
    use super::*;

    /// `members` in a minimal GNU `ar` archive, as `lamella_elf::read_archive` takes one.
    #[cfg(feature = "linked")]
    pub(super) fn test_archive(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = b"!<arch>\n".to_vec();
        for (name, data) in members {
            let mut header = [b' '; 60];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[name.len()] = b'/';
            let size = data.len().to_string();
            header[48..48 + size.len()].copy_from_slice(size.as_bytes());
            header[58..60].copy_from_slice(&[0x60, 0x0a]);
            out.extend_from_slice(&header);
            out.extend_from_slice(data);
            if data.len() % 2 == 1 {
                out.push(b'\n');
            }
        }
        out
    }

    /// **A DEBUG ELF's ENTRY IS THE IMAGE's ENTRY, ON EVERY PART**: the linked text's address plus the
    /// entry's offset into it, with the Thumb bit, inside the one segment the ELF loads -- on the
    /// RP2350, whose image is loaded in flash, as on a Nordic part, whose image starts at 0.
    #[cfg(feature = "linked")]
    #[test]
    fn a_debug_elfs_entry_is_the_images_entry_on_every_part() {
        for target in ["rp2350", "microbit", "nrf52833", "stm32f746", "stm32f769", "stm32u5a5", "stm32u585", "stm32h747-cm7"] {
            let part = linked_part(target).expect("a linked part");
            let entry_offset = 0x40;
            let image = vec![0xBFu8; (part.text_base() - part.image_base()) as usize + 0x100];
            let elf = debug_executable(part, &image, entry_offset, &[], &[]);
            let e_entry = u32::from_le_bytes([elf[24], elf[25], elf[26], elf[27]]);
            assert_eq!(e_entry, (part.text_base() + entry_offset) | 1, "{target}: e_entry {e_entry:#010x}");
            let loaded = lamella_elf::flat_image(&elf).expect("one loaded segment");
            let inside = loaded.base..loaded.base + loaded.bytes.len() as u32;
            assert!(inside.contains(&(e_entry & !1)), "{target}: {e_entry:#010x} outside {inside:#x?}");
        }
    }

    /// **THE CONSOLE RING IS NAMED WHERE THE LINK PUT IT, WITH THE SIZE ITS ARCHIVE GIVES IT.** The
    /// link records a global outside the text as its address less the text base and keeps no size, so
    /// the address comes back whole and the size is the defining member's `st_size`; a link that
    /// defined no ring names none.
    #[cfg(feature = "linked")]
    #[test]
    fn the_console_ring_is_named_where_the_link_put_it_with_its_archives_size() {
        let text_base = 0x1000_0100;
        let symbols = vec![
            (String::from("Main"), 0x40),
            (String::from(CONSOLE_RING_SYMBOL), 0x2000_8000u32.wrapping_sub(text_base)),
        ];
        let ring = lamella_elf::Symbol {
            name: CONSOLE_RING_SYMBOL,
            value: 0,
            size: 16 + 16384,
            binding: lamella_elf::Binding::Global,
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::Text,
        };
        let member = lamella_elf::write_relocatable_object(lamella_elf::Machine::Arm, &[0u8; 4], &[ring], &[]);
        let archive = test_archive(&[("ring.o", &member)]);
        let named = console_ring(&symbols, &archive, text_base).expect("the archive reads");
        let expected = lamella_elf::NamedObject {
            name: CONSOLE_RING_SYMBOL,
            section: CONSOLE_RING_SECTION,
            address: 0x2000_8000,
            size: 16 + 16384,
        };
        assert_eq!(named, vec![expected]);
        assert_eq!(console_ring(&symbols[..1], &archive, text_base).expect("reads"), Vec::new(), "no ring, none named");
    }

    /// A flat image has no shared factory. Check the two paths that publish
    /// the wrapper tag directly, on the first failure and on a later access.
    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn a_failing_initializer_raises_the_same_wrapper_tag_at_every_later_access() {
        let func = type_init_thunk_body(StaticOwner::Own, 16, 7, None);
        lamella_ir::verify(&func).expect("the thunk is well-formed MIR");

        let tie = i64::from(lamella_metadata::exception_tag_for_name(
            "System",
            "TypeInitializationException",
        ));
        let definition = |value: ValueId| {
            func.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .find_map(|(id, inst)| (*id == value).then_some(inst))
        };
        let const_of = |value| match definition(value)? {
            Inst::ConstInt { value, .. } => Some(*value),
            _ => None,
        };

        // Clearing the tag before the call and restoring the saved tag on success preserve
        // the caller's exception. The other two stores raise the wrapper.
        let raising: Vec<(usize, i64)> = func
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(b, block)| {
                block.insts.iter().find_map(|(_, inst)| match inst {
                    Inst::StaticStore {
                        owner: StaticOwner::Own,
                        offset: cil::G_EXCEPTION_TAG_OFFSET,
                        value,
                    } => match definition(*value).expect("defined exception tag") {
                        Inst::ConstInt { value: 0, .. }
                        | Inst::StaticLoad {
                            owner: StaticOwner::Own,
                            offset: cil::G_EXCEPTION_TAG_OFFSET,
                        } => None,
                        Inst::ConstInt { value, .. } => Some((b, *value)),
                        _ => panic!("unexpected source for the exception tag"),
                    },
                    _ => None,
                })
            })
            .collect();
        assert_eq!(raising.len(), 2, "one raise per failing access, and no more");
        let mut reached = alloc::vec![false; func.blocks.len()];
        let mut worklist = alloc::vec![func.entry.index()];
        while let Some(b) = worklist.pop() {
            if core::mem::replace(&mut reached[b], true) {
                continue;
            }
            match func.blocks[b].terminator.as_ref().expect("terminated") {
                Terminator::Jump { target, .. } => worklist.push(target.index()),
                Terminator::Branch {
                    if_true, if_false, ..
                } | Terminator::Allocation { success: if_true, exhausted: if_false, .. } => {
                    worklist.push(if_true.index());
                    worklist.push(if_false.index());
                }
                Terminator::Return(_) | Terminator::Unreachable => {}
            }
        }
        assert!(
            raising.iter().all(|(b, _)| reached[*b]),
            "both raises are reachable from the entry, not merely present"
        );
        assert_eq!(
            raising[0].1, raising[1].1,
            "'rethrows the SAME exception' is the two raises writing one value"
        );
        assert_eq!(
            raising[0].1, tie,
            "the wrapper the CLI library specification names, not the constructor's own exception"
        );

        let calling: Vec<usize> = func
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, block)| {
                block
                    .insts
                    .iter()
                    .any(|(_, inst)| matches!(inst, Inst::Call { callee: 7, .. }))
            })
            .map(|(b, _)| b)
            .collect();
        assert_eq!(calling.len(), 1, "one call site for the initializer");
        assert!(
            !raising.iter().any(|(b, _)| *b == calling[0]),
            "the call site is not a raising block -- a successful run leaves no tag in flight"
        );

        let mut written: Vec<i64> = func
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|(_, inst)| match inst {
                Inst::StaticStore {
                    owner: StaticOwner::Own,
                    offset: 16,
                    value,
                } => const_of(*value),
                _ => None,
            })
            .collect();
        written.sort_unstable();
        written.dedup();
        assert_eq!(written, alloc::vec![TYPE_INIT_RAN, TYPE_INIT_POISONED]);
        assert!(
            !written.contains(&0),
            "0 is 'not yet run' and is the zeroed region, never a written state"
        );
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn the_element_width_table_gives_every_kind_its_allocation_stride() {
        let shift_of =
            |kind: u32| (ELEMENT_WIDTH_SHIFTS >> (2 * kind)) & 3;
        for (namespace, name, expected) in [
            ("System", "SByte", 1u32),
            ("System", "Byte", 1),
            ("System", "Boolean", 1),
            ("System", "Int16", 2),
            ("System", "UInt16", 2),
            ("System", "Char", 2),
            ("System", "Int32", 4),
            ("System", "UInt32", 4),
            ("System", "Single", 4),
            ("System", "Int64", 8),
            ("System", "UInt64", 8),
            ("System", "Double", 8),
        ] {
            let kind = crate::resolver::primitive_element_kind(namespace, name)
                .unwrap_or_else(|| panic!("{name} is a frozen primitive"));
            assert_eq!(
                1u32 << shift_of(kind),
                expected,
                "{name} (kind {kind}) strides by {expected}"
            );
        }
        assert_eq!(1u32 << shift_of(crate::resolver::ELEMENT_KIND_REFERENCE), 4);
        assert!(
            i64::from(crate::resolver::ELEMENT_KIND_OPAQUE) > MAX_STRIDABLE_ELEMENT_KIND,
            "OPAQUE must fall outside the stridable kinds"
        );
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn pointer_elements_raise_not_supported_on_untyped_reads_and_writes() {
        let expected = "Specified type is not supported".encode_utf16().collect::<Vec<_>>();
        let tag = lamella_metadata::exception_tag_for_name("System", "NotSupportedException");
        for shape in [ArrayShape::Vector, ArrayShape::AnyRank] {
            for body in [array_value_read(shape), array_value_write(shape)] {
                lamella_ir::verify(&body).unwrap();
                let inst = |id| body.blocks.iter().flat_map(|b| &b.insts)
                    .find(|(v, _)| *v == id).map(|(_, i)| i);
                let refused = body.blocks.iter().find_map(|block| {
                    let Terminator::Branch { cond, if_true, .. } = block.terminator.as_ref()? else {
                        return None;
                    };
                    let Inst::Compare { op: CmpOp::Eq, rhs, .. } = inst(*cond)? else {
                        return None;
                    };
                    let target = &body.blocks[if_true.0 as usize];
                    (matches!(inst(*rhs)?, Inst::ConstInt { value: 0xFC, .. })
                        && target.insts.iter().any(|(_, i)|
                            matches!(i, Inst::StringLiteral { utf16 } if **utf16 == expected)))
                        .then_some(target)
                }).expect("a pointer element must raise before boxing or storing");
                assert!(refused.insts.iter().any(|(_, i)| matches!(i,
                    Inst::StaticStore { offset: cil::G_EXCEPTION_TAG_OFFSET, value, .. }
                    if matches!(inst(*value), Some(Inst::ConstInt { value, .. }) if *value == i64::from(tag))
                )));
            }
        }
    }

    #[test]
    fn an_empty_array_checks_its_element_type_without_addressing_an_element() {
        let body = array_can_write_as_body();
        lamella_ir::verify(&body).expect("verify empty array type check");
        assert_eq!(body.params, vec![MirType::ObjectRef, MirType::ObjectRef]);
        assert_eq!(body.ret, Some(MirType::I32));
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(core::slice::from_ref(&body), &["CanWriteAs"], &[])
            .expect("lower empty array type check to ARM");
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(&[body], &["CanWriteAs"], &[], &[])
            .expect("lower empty array type check to RISC-V");
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn the_array_range_cores_verify_and_lower_and_clear_traps_rather_than_lying() {
        let copy = array_copy_core_body();
        lamella_ir::verify(&copy).expect("CopyCore verifies");
        let clear = array_clear_core_body();
        lamella_ir::verify(&clear).expect("ClearCore verifies");
        let rank = array_rank_body();
        lamella_ir::verify(&rank).expect("get_Rank verifies");
        let length = array_total_length_body();
        lamella_ir::verify(&length).expect("get_Length verifies");
        let dimension = array_get_length_body();
        lamella_ir::verify(&dimension).expect("GetLength verifies");
        crate::arm32::lower_object(
            &[copy.clone(), clear.clone(), rank, length, dimension],
            &[
                "Array_CopyCore",
                "Array_ClearCore",
                "Array_get_Rank",
                "Array_get_Length",
                "Array_GetLength",
            ],
            &[],
        )
        .expect("all five lower on the object path");
        assert!(
            copy.blocks
                .iter()
                .all(|b| !matches!(b.terminator, Some(Terminator::Unreachable))),
            "CopyCore answers false instead of trapping"
        );
        assert!(
            clear
                .blocks
                .iter()
                .any(|b| matches!(b.terminator, Some(Terminator::Unreachable))),
            "ClearCore traps on a range it cannot stride"
        );
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn get_value_reads_the_element_kind_and_traps_on_everything_but_a_reference() {
        let body = array_get_value_body();
        lamella_ir::verify(&body).expect("GetValue verifies");
        crate::arm32::lower_object(&[body.clone()], &["Array_GetValue"], &[])
            .expect("GetValue lowers on the object path");
        assert!(
            body.blocks
                .iter()
                .any(|b| matches!(b.terminator, Some(Terminator::Unreachable))),
            "GetValue must trap on an element it cannot answer for"
        );
        let insts: Vec<_> = body.blocks.iter().flat_map(|b| &b.insts).collect();
        let reference = insts
            .iter()
            .find(|(_, i)| {
                matches!(
                    i,
                    Inst::ConstInt { value, .. }
                        if *value == i64::from(crate::resolver::ELEMENT_KIND_REFERENCE)
                )
            })
            .map(|(v, _)| *v)
            .expect("GetValue names ELEMENT_KIND_REFERENCE");
        let kind_test = insts
            .iter()
            .find(|(_, i)| matches!(i, Inst::Compare { rhs, .. } if *rhs == reference))
            .map(|(v, _)| *v)
            .expect("GetValue compares the element kind against REFERENCE");
        assert!(
            body.blocks.iter().any(|b| matches!(
                b.terminator,
                Some(Terminator::Branch { cond, .. }) if cond == kind_test
            )),
            "GetValue must BRANCH on the element-kind test -- an unbranched compare hands an int              back as a reference, which is what dropping this guard does on silicon"
        );

        let described = insts
            .iter()
            .find_map(|(_, i)| match i {
                Inst::AllocDescribed {
                    descriptor,
                    payload_size,
                } => Some((*descriptor, *payload_size)),
                _ => None,
            })
            .expect("GetValue boxes a primitive element with AllocDescribed");
        let payload_is_a_load = insts
            .iter()
            .any(|(v, i)| *v == described.1 && matches!(i, Inst::Load { .. }));
        assert!(
            payload_is_a_load,
            "the boxed size must be READ from the element descriptor, not assumed"
        );
        assert!(
            insts.iter().any(|(_, i)| matches!(
                i,
                Inst::CopyBlock { size, .. } if *size == described.1
            )),
            "the element copy must be the size the box was allocated with"
        );
    }

    #[test]
    fn a_number_is_widened_to_the_types_that_dotnet_widens_it_to() {
        use lamella_metadata::signature::element::{BOOLEAN, CHAR, I1, I2, I4, I8, R4, R8, U1, U2, U4, U8};
        for (from, to) in [
            (BOOLEAN, &[][..]),
            (CHAR, &[U2, I4, U4, I8, U8, R4, R8]),
            (I1, &[I2, I4, I8, R4, R8]),
            (U1, &[CHAR, I2, U2, I4, U4, I8, U8, R4, R8]),
            (I2, &[I4, I8, R4, R8]),
            (U2, &[CHAR, I4, U4, I8, U8, R4, R8]),
            (I4, &[I8, R4, R8]),
            (U4, &[I8, U8, R4, R8]),
            (I8, &[R4, R8]),
            (U8, &[R4, R8]),
            (R4, &[R8]),
            (R8, &[]),
        ] {
            let expected = to.iter().fold(1u16 << from, |set, code| set | 1 << code);
            assert_eq!(array_conversions::destinations(from), expected, "type code {from:#x}");
        }
    }

    #[cfg(all(feature = "arm32", feature = "riscv32"))]
    #[test]
    fn the_conversions_of_an_array_verify_and_lower() {
        let bodies = [array_conversions::copy(), array_conversions::store()];
        for body in &bodies {
            lamella_ir::verify(body).expect("a conversion verifies");
        }
        let names = ["Array_CopyConverted", "ArrayAccess_StoreConverted"];
        crate::arm32::lower_object(&bodies, &names, &[]).expect("both lower for ARM");
        crate::riscv32::lower_object(&bodies, &names, &[], &[]).expect("both lower for RISC-V");
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn set_value_checks_assignability_and_never_stores_on_a_verdict_it_did_not_branch_on() {
        let body = array_set_value_body();
        lamella_ir::verify(&body).expect("SetValue verifies");
        crate::arm32::lower_object(&[body.clone()], &["Array_SetValue"], &[])
            .expect("SetValue lowers on the object path");
        assert!(
            body.blocks
                .iter()
                .any(|b| matches!(b.terminator, Some(Terminator::Unreachable))),
            "SetValue must trap on a store it cannot perform"
        );
        let insts: Vec<_> = body.blocks.iter().flat_map(|b| &b.insts).collect();
        let branched_on = |cond: ValueId| {
            body.blocks.iter().any(|b| matches!(
                b.terminator,
                Some(Terminator::Branch { cond: c, .. }) if c == cond
            ))
        };

        let scan = insts
            .iter()
            .find_map(|(v, i)| match i {
                Inst::CastClassScan { args } => Some((*v, args.clone())),
                _ => None,
            })
            .expect("SetValue checks assignability with a CastClassScan");
        assert!(
            branched_on(scan.0),
            "SetValue must BRANCH on the assignability scan -- an unbranched scan stores a value of \
             any type into a reference array, which is what deleting this guard does on silicon"
        );
        assert!(
            insts
                .iter()
                .any(|(v, i)| *v == scan.1[0] && matches!(i, Inst::LoadTypeDesc { .. })),
            "the scan must start at the VALUE's own descriptor"
        );
        assert!(
            insts
                .iter()
                .any(|(v, i)| *v == scan.1[1] && matches!(i, Inst::Binary { op: BinOp::Add, .. })),
            "the scan must seek the ELEMENT descriptor, not the array's own"
        );

        let value_param = body.params.get(1).map(|_| ValueId(1)).expect("SetValue takes a value");
        let value_bits: Vec<ValueId> = insts
            .iter()
            .filter(|(_, i)| {
                matches!(i, Inst::Convert { value, kind: ConvKind::RefToInt } if *value == value_param)
            })
            .map(|(v, _)| *v)
            .collect();
        assert_eq!(
            value_bits.len(),
            2,
            "each half takes the value's bits exactly once"
        );
        for bits in value_bits {
            let null_test = insts
                .iter()
                .find(|(_, i)| matches!(i, Inst::Compare { lhs, rhs, .. }
                    if *lhs == bits
                        && insts.iter().any(|(v, c)| *v == *rhs
                            && matches!(c, Inst::ConstInt { value: 0, .. }))))
                .map(|(v, _)| *v)
                .expect("each half tests the value against null before reading its descriptor");
            assert!(
                branched_on(null_test),
                "SetValue must BRANCH on the null test -- an unbranched one loads a descriptor from \
                 the word before the heap and scans from whatever it holds"
            );
        }

        let reference = insts
            .iter()
            .find(|(_, i)| {
                matches!(
                    i,
                    Inst::ConstInt { value, .. }
                        if *value == i64::from(crate::resolver::ELEMENT_KIND_REFERENCE)
                )
            })
            .map(|(v, _)| *v)
            .expect("SetValue names ELEMENT_KIND_REFERENCE");
        let kind_test = insts
            .iter()
            .find(|(_, i)| matches!(i, Inst::Compare { rhs, .. } if *rhs == reference))
            .map(|(v, _)| *v)
            .expect("SetValue compares the element kind against REFERENCE");
        assert!(
            branched_on(kind_test),
            "SetValue must BRANCH on the element kind -- without it a boxed int's REFERENCE is stored \
             into an int[] as though it were the integer"
        );

        let copy = insts
            .iter()
            .find_map(|(_, i)| match i {
                Inst::CopyBlock { src, size, .. } => Some((*src, *size)),
                _ => None,
            })
            .expect("SetValue copies a primitive element's payload in");
        assert!(
            insts
                .iter()
                .any(|(v, i)| *v == copy.1 && matches!(i, Inst::Load { .. })),
            "the copied size must be READ from the element descriptor, not assumed -- a constant is \
             how a `char` would silently take four bytes"
        );
        let agreement = insts
            .iter()
            .find(|(_, i)| matches!(i, Inst::Compare { lhs, .. } if *lhs == copy.1))
            .map(|(v, _)| *v)
            .expect("SetValue compares the payload size against the array's stride");
        assert!(
            branched_on(agreement),
            "SetValue must BRANCH on the payload/width agreement"
        );
        let exact = insts
            .iter()
            .find(|(_, i)| matches!(
                i,
                Inst::Compare { op: CmpOp::Eq, lhs, rhs }
                    if insts.iter().any(|(v, d)| *v == *lhs && matches!(d, Inst::LoadTypeDesc { .. }))
                        && insts.iter().any(|(v, d)| *v == *rhs
                            && matches!(d, Inst::Binary { op: BinOp::Add, .. }))
            ))
            .map(|(v, _)| *v)
            .expect("SetValue compares the box's descriptor against the element's");
        assert!(
            branched_on(exact),
            "SetValue must BRANCH on the exact-descriptor test"
        );

        assert!(
            !insts
                .iter()
                .any(|(_, i)| crate::regalloc::is_safepoint(i)),
            "SetValue must not allocate -- a safepoint here would let the array MOVE under the \
             address computed before it"
        );
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn clone_allocates_the_arrays_own_type_at_its_own_size_and_reloads_after_the_safepoint() {
        let body = array_clone_body();
        lamella_ir::verify(&body).expect("Clone verifies");
        crate::arm32::lower_object(&[body.clone()], &["Array_Clone"], &[])
            .expect("Clone lowers on the object path");
        assert!(
            body.blocks
                .iter()
                .any(|b| matches!(b.terminator, Some(Terminator::Unreachable))),
            "Clone must trap on an array it cannot size"
        );
        let insts: Vec<_> = body.blocks.iter().flat_map(|b| &b.insts).collect();

        let (descriptor, payload) = insts
            .iter()
            .find_map(|(_, i)| match i {
                Inst::AllocDescribed {
                    descriptor,
                    payload_size,
                } => Some((*descriptor, *payload_size)),
                _ => None,
            })
            .expect("Clone allocates with AllocDescribed");
        assert!(
            insts
                .iter()
                .any(|(v, i)| *v == descriptor && matches!(i, Inst::LoadTypeDesc { .. })),
            "the clone must be allocated against the SOURCE array's own descriptor"
        );
        assert!(
            insts
                .iter()
                .any(|(v, i)| *v == payload && matches!(i, Inst::Binary { op: BinOp::Add, .. })),
            "the clone's payload size must be computed (4 + length * stride), not assumed"
        );
        assert!(
            insts.iter().any(|(_, i)| matches!(
                i,
                Inst::CopyBlock { size, .. } if *size == payload
            )),
            "the copy must be the size the clone was allocated with"
        );

        let copy_src = insts
            .iter()
            .find_map(|(_, i)| match i {
                Inst::CopyBlock { src, .. } => Some(*src),
                _ => None,
            })
            .expect("Clone copies the payload");
        let alloc_block = body
            .blocks
            .iter()
            .find(|b| {
                b.insts
                    .iter()
                    .any(|(_, i)| matches!(i, Inst::AllocDescribed { .. }))
            })
            .expect("the allocation is in some block");
        let alloc_at = alloc_block
            .insts
            .iter()
            .position(|(_, i)| matches!(i, Inst::AllocDescribed { .. }))
            .expect("the allocation has a position");
        let src_at = alloc_block
            .insts
            .iter()
            .position(|(v, _)| *v == copy_src)
            .expect(
                "the copy's SOURCE must be recomputed in the allocating block -- reusing an address \
                 taken before the allocation reads the array's OLD location after a collection",
            );
        assert!(
            src_at > alloc_at,
            "the source address must be taken AFTER the allocation that can move the array"
        );
    }

    #[test]
    fn memberwise_clone_copies_the_receivers_type_and_size_after_the_safepoint() {
        let body = object_memberwise_clone_body();
        lamella_ir::verify(&body).expect("MemberwiseClone verifies");
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(
            core::slice::from_ref(&body),
            &["Object_MemberwiseClone"],
            &[],
        )
        .expect("arm lowers MemberwiseClone");
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(
            core::slice::from_ref(&body),
            &["Object_MemberwiseClone"],
            &[],
            &[],
        )
        .expect("riscv lowers MemberwiseClone");
        #[cfg(feature = "wasm")]
        crate::wasm::lower(&body).expect("wasm lowers MemberwiseClone");
        let receiver = ValueId(0);
        let insts: Vec<_> = body.blocks.iter().flat_map(|b| &b.insts).collect();

        assert!(
            matches!(insts.first(), Some((_, Inst::NullCheck { object })) if *object == receiver),
            "the receiver's null test must come first"
        );
        assert!(
            body.blocks
                .iter()
                .any(|b| matches!(b.terminator, Some(Terminator::Unreachable))),
            "MemberwiseClone must trap on a receiver it cannot size"
        );

        let (descriptor, payload) = insts
            .iter()
            .find_map(|(_, i)| match i {
                Inst::AllocDescribed {
                    descriptor,
                    payload_size,
                } => Some((*descriptor, *payload_size)),
                _ => None,
            })
            .expect("MemberwiseClone allocates with AllocDescribed");
        assert!(
            insts.iter().any(|(v, i)| *v == descriptor
                && matches!(i, Inst::LoadTypeDesc { object } if *object == receiver)),
            "the copy must be allocated against the receiver's own descriptor"
        );
        assert!(
            insts.iter().any(|(v, i)| *v == payload
                && matches!(i, Inst::Load { address, width: 4, .. } if *address == descriptor)),
            "the copy's size must be the descriptor's payload word, read at run time"
        );
        let (copy_dst, copy_src) = insts
            .iter()
            .find_map(|(_, i)| match i {
                Inst::CopyBlock { dst, src, size } if *size == payload => Some((*dst, *src)),
                _ => None,
            })
            .expect("the copy must be the size the clone was allocated with");

        let alloc_block = body
            .blocks
            .iter()
            .find(|b| {
                b.insts
                    .iter()
                    .any(|(_, i)| matches!(i, Inst::AllocDescribed { .. }))
            })
            .expect("the allocation is in some block");
        let position = |value: ValueId| alloc_block.insts.iter().position(|(v, _)| *v == value);
        let alloc_at = alloc_block
            .insts
            .iter()
            .position(|(_, i)| matches!(i, Inst::AllocDescribed { .. }))
            .expect("the allocation has a position");
        let src_at = position(copy_src).expect(
            "the copy's SOURCE must be taken in the allocating block -- an address taken before the \
             allocation reads the receiver's OLD location after a collection",
        );
        assert!(
            src_at > alloc_at,
            "the source address must be taken AFTER the allocation"
        );
        assert!(
            matches!(
                alloc_block.insts[src_at].1,
                Inst::Convert { value, kind: ConvKind::RefToInt } if value == receiver
            ),
            "the copy must read from the receiver"
        );
        let dst_at =
            position(copy_dst).expect("the copy's destination is taken in the allocating block");
        assert!(dst_at > alloc_at, "the destination is the new object");
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn every_console_overload_is_synthesized_in_write_writeline_pairs() {
        for param in [
            SigType::String,
            SigType::Char,
            SigType::I4,
            SigType::Boolean,
            SigType::I8,
            SigType::U4,
            SigType::U8,
        ] {
            for name in ["Write", "WriteLine"] {
                let f = console_seam_body(Some(name), core::slice::from_ref(&param))
                    .unwrap_or_else(|| panic!("Console.{name}({param:?}) is not synthesized"));
                lamella_ir::verify(&f)
                    .unwrap_or_else(|e| panic!("Console.{name}({param:?}) verify: {e:?}"));
            }
        }
        assert!(
            console_seam_body(Some("Write"), &[SigType::R8]).is_none(),
            "Console.Write(double) is managed, not a synthesized seam"
        );
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn synthesized_string_readers_verify_and_lower() {
        for (type_name, name, params) in [
            ("String", "get_Length", 0usize),
            ("String", "get_Chars", 1usize),
            ("Array", "get_Length", 0usize),
        ] {
            let f = synthesize_runtime_reader("System", type_name, Some(name), params, None)
                .unwrap_or_else(|| panic!("{type_name}.{name} not synthesized"));
            lamella_ir::verify(&f).unwrap_or_else(|e| panic!("{type_name}.{name} verify: {e:?}"));
            crate::arm32::lower(&f).unwrap_or_else(|e| panic!("{type_name}.{name} lower: {e:?}"));
        }
        assert!(
            synthesize_runtime_reader("System", "Array", Some("get_Chars"), 1, None).is_none(),
            "get_Chars synthesizes for String only"
        );
    }

    /// A `System.Decimal` as this backend types it: sixteen bytes, no reference words. The handle is
    /// anonymous because none of the assertions below depend on the layout identity -- what they
    /// depend on is that it is a VALUE TYPE, which is what makes an operand cross as a pointer.
    #[cfg(feature = "arm32")]
    const DECIMAL: MirType = MirType::ValueType {
        handle: TypeHandle(0),
        refs: lamella_ir::RefWords::NONE,
        size: 16,
        align: 4,
    };

    /// The eight seams as their managed signatures type: `(import, parameters, return)`.
    #[cfg(feature = "arm32")]
    fn decimal_seams() -> Vec<(&'static str, Vec<MirType>, MirType)> {
        let binary = || vec![DECIMAL, DECIMAL];
        vec![
            ("lamella_decimal_add", binary(), DECIMAL),
            ("lamella_decimal_subtract", binary(), DECIMAL),
            ("lamella_decimal_multiply", binary(), DECIMAL),
            ("lamella_decimal_divide", binary(), DECIMAL),
            ("lamella_decimal_remainder", binary(), DECIMAL),
            ("lamella_decimal_compare", binary(), MirType::I32),
            ("lamella_decimal_from_double", vec![MirType::F64], DECIMAL),
            ("lamella_decimal_to_double", vec![DECIMAL], MirType::F64),
        ]
    }

    /// The blocks reachable from the entry, which counting blocks cannot say. Taken from
    /// `a_failing_initializer_raises_the_same_wrapper_tag_at_every_later_access`, which pins the
    /// other synthesized raise in this file and needed the same distinction for the same reason.
    #[cfg(feature = "arm32")]
    fn reachable_blocks(func: &Function) -> Vec<bool> {
        let mut reached = alloc::vec![false; func.blocks.len()];
        let mut worklist = alloc::vec![func.entry.index()];
        while let Some(b) = worklist.pop() {
            if core::mem::replace(&mut reached[b], true) {
                continue;
            }
            match func.blocks[b].terminator.as_ref().expect("terminated") {
                Terminator::Jump { target, .. } => worklist.push(target.index()),
                Terminator::Branch {
                    if_true, if_false, ..
                } | Terminator::Allocation { success: if_true, exhausted: if_false, .. } => {
                    worklist.push(if_true.index());
                    worklist.push(if_false.index());
                }
                Terminator::Return(_) | Terminator::Unreachable => {}
            }
        }
        reached
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn a_bit_reinterpretation_is_the_bits_and_not_the_nearest_value() {
        for (from, to) in [
            (MirType::I64, MirType::F64),
            (MirType::F64, MirType::I64),
            (MirType::I32, MirType::F32),
            (MirType::F32, MirType::I32),
        ] {
            let f = bit_reinterpret_body(from, to);
            lamella_ir::verify(&f).unwrap_or_else(|e| panic!("{from:?}->{to:?} verify: {e:?}"));
            crate::arm32::lower_object(&[f.clone()], &["bits"], &[])
                .unwrap_or_else(|e| panic!("{from:?}->{to:?} arm lower: {e:?}"));
            #[cfg(feature = "riscv32")]
            crate::riscv32::lower_object(&[f.clone()], &["bits"], &[], &[])
                .unwrap_or_else(|e| panic!("{from:?}->{to:?} riscv lower: {e:?}"));
            assert!(
                !f.blocks
                    .iter()
                    .flat_map(|b| &b.insts)
                    .any(|(_, i)| matches!(i, Inst::Convert { .. })),
                "{from:?}->{to:?} must reinterpret, never convert"
            );
            let cell = f.blocks[0]
                .insts
                .iter()
                .find_map(|(id, i)| matches!(i, Inst::InitStruct).then_some(*id))
                .expect("a cell is allocated");
            assert_eq!(
                f.value_types[cell.0 as usize],
                MirType::ValueType {
                    handle: TypeHandle(0),
                    refs: lamella_ir::RefWords::NONE,
                    size: to.stack_slot_bytes(),
                    align: 4,
                },
                "{from:?}->{to:?}: the cell is the operands' shared width"
            );
            assert_eq!(
                from.stack_slot_bytes(),
                to.stack_slot_bytes(),
                "{from:?}->{to:?}: a reinterpretation is between types of ONE width"
            );
        }
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn the_eight_decimal_seams_are_named_and_nothing_else_is() {
        let named: Vec<&str> = [
            ("DecAdd", 2usize),
            ("DecSub", 2),
            ("DecMul", 2),
            ("DecDiv", 2),
            ("DecRem", 2),
            ("Compare", 2),
            ("FromDouble", 1),
            ("ToDouble", 1),
        ]
        .into_iter()
        .map(|(name, params)| {
            decimal_seam_import(Some(name), params)
                .unwrap_or_else(|| panic!("{name}/{params} is one of the eight"))
        })
        .collect();
        assert_eq!(named.len(), 8);
        assert_eq!(
            named.iter().collect::<alloc::collections::BTreeSet<_>>().len(),
            8,
            "eight distinct symbols -- two seams sharing one would compute the wrong operation"
        );
        assert!(decimal_seam_import(Some("Compare"), 1).is_none());
        assert!(decimal_seam_import(Some("ToString"), 0).is_none());
        assert!(decimal_seam_import(None, 2).is_none());
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn every_decimal_seam_verifies_and_lowers() {
        for (import, params, ret) in decimal_seams() {
            let f = decimal_seam_body(import, params, ret)
                .unwrap_or_else(|| panic!("{import} not synthesized"));
            lamella_ir::verify(&f).unwrap_or_else(|e| panic!("{import} verify: {e:?}"));
            crate::arm32::lower_object(&[f.clone()], &[import], &[])
                .unwrap_or_else(|e| panic!("{import} arm lower: {e:?}"));
            #[cfg(feature = "riscv32")]
            crate::riscv32::lower_object(&[f], &[import], &[], &[])
                .unwrap_or_else(|e| panic!("{import} riscv lower: {e:?}"));
        }
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn a_decimal_operand_crosses_as_a_pointer_to_the_words_it_already_occupies() {
        for (import, params, ret) in decimal_seams() {
            let value_type_params = params.iter().filter(|t| matches!(t, MirType::ValueType { .. })).count();
            let f = decimal_seam_body(import, params.clone(), ret).expect("synthesized");
            let entry = &f.blocks[f.entry.index()];
            let addresses: Vec<ValueId> = entry
                .insts
                .iter()
                .filter_map(|(id, inst)| match inst {
                    Inst::FieldAddr { base, offset: 0 } => Some((*id, *base)),
                    _ => None,
                })
                .map(|(id, _)| id)
                .collect();
            let call_args = entry
                .insts
                .iter()
                .find_map(|(_, inst)| match inst {
                    Inst::PInvoke { import: name, args } if &**name == import => Some(args.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{import} calls its own seam exactly once"));
            let out_cells = usize::from(import != "lamella_decimal_to_double");
            assert_eq!(
                addresses.len(),
                value_type_params + out_cells,
                "{import}: one address per value-type operand, plus the out pointer"
            );
            for address in &addresses {
                assert!(
                    call_args.contains(address),
                    "{import}: an address was taken and not passed"
                );
            }
            assert_eq!(
                call_args.len(),
                params.len() + out_cells,
                "{import}: one argument per parameter, plus the out pointer"
            );
        }
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn a_decimal_result_is_read_only_on_the_success_edge() {
        for (import, params, ret) in decimal_seams() {
            if import == "lamella_decimal_to_double" {
                continue;
            }
            let f = decimal_seam_body(import, params, ret).expect("synthesized");
            let entry = &f.blocks[f.entry.index()];
            let status = entry
                .insts
                .iter()
                .find_map(|(id, inst)| matches!(inst, Inst::PInvoke { .. }).then_some(*id))
                .expect("the call defines the status");
            let Some(Terminator::Branch {
                cond,
                if_true,
                if_false,
                ..
            }) = entry.terminator.as_ref()
            else {
                panic!("{import}: the entry must BRANCH on the status");
            };
            assert_eq!(*cond, status, "{import}: it branches on the status word itself");
            let ok = &f.blocks[if_false.index()];
            assert!(
                matches!(ok.terminator, Some(Terminator::Return(Some(_)))),
                "{import}: the success edge returns"
            );
            assert!(
                !ok.insts
                    .iter()
                    .any(|(_, inst)| matches!(inst, Inst::StaticStore { offset, .. } if *offset == cil::G_EXCEPTION_TAG_OFFSET)),
                "{import}: the success edge must not raise"
            );
            assert!(
                if_true.index() != if_false.index(),
                "{import}: the fault edge is a different block"
            );
        }
    }

    fn check_exception_pairs(f: &Function, expected_faults: usize, expected_restores: usize) {
        lamella_ir::verify(f).expect("valid exception paths");
        let definition = |id: ValueId| {
            f.blocks.iter().flat_map(|b| &b.insts)
                .find_map(|(v, inst)| (*v == id).then_some(inst))
                .expect("the value has a definition")
        };
        let mut faults = 0;
        let mut restores = 0;
        for block in &f.blocks {
            for (i, (_, inst)) in block.insts.iter().enumerate() {
                let Inst::StaticStore {
                    owner: StaticOwner::Own, offset: cil::G_EXCEPTION_TAG_OFFSET, value: tag,
                } = inst else { continue };
                let source = definition(*tag);
                if matches!(source, Inst::ConstInt { value: 0, .. }) {
                    continue;
                }
                let Some((_, Inst::StaticStore {
                    owner: StaticOwner::Own, offset: cil::G_EXCEPTION_MESSAGE_OFFSET, value: payload,
                })) = block.insts[..i].last() else {
                    panic!("each exception needs its own payload before the tag: {source:?}");
                };
                assert_eq!(f.value_type(*payload), Some(MirType::ObjectRef));
                match source {
                    Inst::ConstInt { .. } => {
                        assert!(matches!(definition(*payload), Inst::ConstInt { value: 0, .. }),
                            "a new fault cannot inherit a message from an earlier throw");
                        faults += 1;
                    }
                    Inst::StaticLoad { offset: cil::G_EXCEPTION_TAG_OFFSET, .. } => {
                        assert!(!matches!(definition(*payload), Inst::ConstInt { .. }),
                            "a successful call must restore the pending exception's own message");
                        restores += 1;
                    }
                    other => panic!("unexpected tag source: {other:?}"),
                }
            }
        }
        assert_eq!((faults, restores), (expected_faults, expected_restores));
    }

    #[test]
    fn exception_pair_for_decimal_faults() {
        for (import, params, ret) in decimal_seams() {
            let body = decimal_seam_body(import, params, ret).unwrap();
            let faults = if import == "lamella_decimal_to_double" { 0 } else { 2 };
            check_exception_pairs(&body, faults, 0);
        }
    }

    #[test]
    fn exception_pair_for_substring_bounds() {
        for arity in [1, 2] {
            let body = synthesize_runtime_reader("System", "String", Some("Substring"), arity, None).unwrap();
            check_exception_pairs(&body, 1, 0);
        }
    }

    #[test]
    fn exception_pair_for_null_receivers() {
        check_exception_pairs(&string_char_at_body(), 1, 0);
        check_exception_pairs(&array_rank_body(), 1, 0);
    }

    #[test]
    fn a_filter_in_the_caller_only_sees_the_wrapped_initialization_failure() {
        use cil::filters::{CHOICE, HEAD, STATE};
        let f = type_init_thunk_body(StaticOwner::Own, 16, 7, Some(("Sample", true)));
        lamella_ir::verify(&f).expect("valid isolated initializer");
        let run = f.blocks.iter().find(|b| {
            b.insts.iter().any(|(_, inst)| matches!(inst, Inst::Call { callee: 7, .. }))
        }).unwrap();
        let call = run.insts.iter().position(|(_, inst)| matches!(inst, Inst::Call { .. })).unwrap();
        let state = run.insts.iter().find_map(|(id, inst)| match inst {
            Inst::PInvoke { import, .. } if &**import == STATE => Some(*id),
            _ => None,
        }).unwrap();
        for slot in [HEAD, CHOICE] {
            let before = &run.insts[..call];
            let saved = before.iter().find_map(|(id, inst)| match inst {
                Inst::FieldLoad { base, offset } if *base == state && *offset == slot => Some(*id),
                _ => None,
            }).unwrap();
            let written = |inst: &Inst| match inst {
                Inst::FieldStore { base, offset, value } if *base == state && *offset == slot => Some(*value),
                _ => None,
            };
            let cleared = before.iter().find_map(|(_, inst)| written(inst)).unwrap();
            assert!(before.iter().any(|(id, inst)| *id == cleared && matches!(inst, Inst::ConstInt { value: 0, .. })));
            assert_eq!(run.insts[call + 1..].iter().find_map(|(_, inst)| written(inst)), Some(saved));
        }
    }

    /// While an initializer runs, the flag of its class tells another thread whose stack it runs on.
    /// It has its final value before the thunk looks at how the call ended.
    #[test]
    fn the_flag_names_the_stack_an_initializer_runs_on_until_it_has_ended() {
        for (owner, isolate) in [(StaticOwner::Own, false), (StaticOwner::Own, true), (StaticOwner::Constructed(3), true)] {
            let func = type_init_thunk_body(owner, 16, 7, Some(("Sample", isolate)));
            lamella_ir::verify(&func).expect("valid native initializer");
            let source = |v: ValueId| func.blocks.iter().flat_map(|b| &b.insts).find_map(|(id, inst)| (*id == v).then_some(inst));
            let run = func.blocks.iter().find(|b| b.insts.iter().any(|(_, i)| matches!(i, Inst::Call { callee: 7, .. }))).unwrap();
            let call = run.insts.iter().position(|(_, i)| matches!(i, Inst::Call { callee: 7, .. })).unwrap();
            let marks = |insts: &[(ValueId, Inst)]| -> Vec<ValueId> {
                insts.iter().filter_map(|(_, i)| match i {
                    Inst::StaticStore { owner: region, offset: 16, value } if *region == owner => Some(*value),
                    _ => None,
                }).collect()
            };
            let [running] = marks(&run.insts[..call])[..] else { panic!("one mark before the call") };
            let Some(Inst::FieldAddr { base, offset: 0 }) = source(running) else { panic!("an address in the frame") };
            assert!(matches!(source(*base), Some(Inst::InitStruct)));
            let [ended] = marks(&run.insts[call..])[..] else { panic!("one mark behind the call") };
            assert!(matches!(source(ended), Some(Inst::ConstInt { value: TYPE_INIT_RAN, .. })));
        }
    }

    #[test]
    fn exception_pair_for_initialization_and_a_later_access() {
        check_exception_pairs(&type_init_thunk_body(StaticOwner::Own, 16, 7, None), 2, 1);
        for owner in [StaticOwner::Own, StaticOwner::Constructed(3)] {
            let func = type_init_thunk_body(owner, 16, 7, Some(("Sample.Box`1", false)));
            lamella_ir::verify(&func).expect("valid native initializer");
            let insts = || func.blocks.iter().flat_map(|b| &b.insts);
            let calls: Vec<_> = insts().filter_map(|(_, inst)| match inst {
                Inst::PInvoke { import, args } if &**import == FAILED_INITIALIZER => Some(args),
                _ => None,
            }).collect();
            let [args] = calls.as_slice() else { panic!("one shared failure path") };
            let source = |v| insts().find_map(|(id, inst)| (*id == v).then_some(inst));
            assert!(matches!(source(args[0]), Some(Inst::StaticAddr { owner: region, offset: 16 }) if *region == owner));
            assert!(matches!(source(args[1]), Some(Inst::StringLiteral { utf16 }) if utf16.iter().copied().eq("Sample.Box`1".encode_utf16())));
        }
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn a_decimal_fault_raises_the_tag_the_matching_catch_computes() {
        let overflow = i64::from(lamella_metadata::exception_tag_for_name(
            "System",
            "OverflowException",
        ));
        let divide_by_zero = i64::from(lamella_metadata::exception_tag_for_name(
            "System",
            "DivideByZeroException",
        ));
        assert_ne!(overflow, divide_by_zero, "two exceptions, two tags");

        for (import, params, ret) in decimal_seams() {
            let f = decimal_seam_body(import, params, ret).expect("synthesized");
            let const_of = |value: ValueId| {
                f.blocks
                    .iter()
                    .flat_map(|b| &b.insts)
                    .find_map(|(id, inst)| match inst {
                        Inst::ConstInt { value: v, .. } if *id == value => Some(*v),
                        _ => None,
                    })
            };
            let reached = reachable_blocks(&f);
            let raising: Vec<i64> = f
                .blocks
                .iter()
                .enumerate()
                .filter(|(b, _)| reached[*b])
                .filter_map(|(_, block)| {
                    block.insts.iter().find_map(|(_, inst)| match inst {
                        Inst::StaticStore {
                            owner: StaticOwner::Own,
                            offset: cil::G_EXCEPTION_TAG_OFFSET,
                            value,
                        } => Some(const_of(*value).expect("the raised tag is a constant")),
                        _ => None,
                    })
                })
                .collect();
            if import == "lamella_decimal_to_double" {
                assert!(raising.is_empty(), "to_double has no fault edge");
                assert_eq!(f.blocks.len(), 1, "and therefore one block");
                continue;
            }
            assert_eq!(
                raising.len(),
                2,
                "{import}: one raise per fault status, and no more"
            );
            assert!(
                raising.contains(&overflow) && raising.contains(&divide_by_zero),
                "{import}: both statuses raise, and each raises its own exception"
            );
            assert!(
                reached.iter().all(|r| *r),
                "{import}: every block is reachable -- a raise nothing branches to is a silent 0"
            );
        }
    }

    /// Both `String.Substring` overloads check their bounds BEFORE the seam, and the fault edge
    /// raises the tag a `catch (ArgumentOutOfRangeException)` computes.
    ///
    /// Deliberately NOT feature-gated, unlike its decimal sibling above: neither
    /// [`synthesize_runtime_reader`] nor [`with_out_of_range_block`] is, and a `cfg`-gated suite runs zero
    /// tests while reporting green.
    ///
    /// WHY THE COUNT MATTERS. A straight-line body with no branch and no comparison hands the seam
    /// `Length - startIndex` unexamined. On "hello" that is 6 units for `Substring(-1)`, a read past
    /// the end of a 5-unit blob, and a count of -1 for `Substring(6)` -- five out-of-range cases that
    /// a differential scores as `no throw`.
    ///
    /// The count is asserted rather than the shape of each comparison, because the failure worth
    /// catching is a check going MISSING -- from a refactor, or from someone reading the four-way
    /// disjunction as three. Asserting which operands each compares would pin the spelling and not
    /// the property.
    #[test]
    fn substring_checks_its_bounds_and_raises_the_tag_the_matching_catch_computes() {
        let out_of_range = i64::from(lamella_metadata::exception_tag_for_name(
            "System",
            "ArgumentOutOfRangeException",
        ));
        for (arity, bounds) in [(1usize, 2usize), (2, 4)] {
            let f = synthesize_runtime_reader("System", "String", Some("Substring"), arity, None)
                .expect("both overloads are synthesized");
            let reached = reachable_blocks(&f);
            assert!(
                reached.iter().all(|r| *r),
                "arity {arity}: every block is reachable -- a fault edge nothing branches to raises nothing"
            );
            let entry = &f.blocks[f.entry.index()];
            assert!(
                matches!(entry.terminator, Some(Terminator::Branch { .. })),
                "arity {arity}: the entry BRANCHES -- a straight-line body hands the seam an unexamined count"
            );
            let compares = entry
                .insts
                .iter()
                .filter(|(_, inst)| matches!(inst, Inst::Compare { .. }))
                .count();
            assert_eq!(
                compares, bounds,
                "arity {arity}: one comparison per bound .NET checks"
            );
            let const_of = |value: ValueId| {
                f.blocks
                    .iter()
                    .flat_map(|b| &b.insts)
                    .find_map(|(id, inst)| match inst {
                        Inst::ConstInt { value: v, .. } if *id == value => Some(*v),
                        _ => None,
                    })
            };
            let raised: Vec<i64> = f
                .blocks
                .iter()
                .flat_map(|b| &b.insts)
                .filter_map(|(_, inst)| match inst {
                    Inst::StaticStore {
                        owner: StaticOwner::Own,
                        offset: cil::G_EXCEPTION_TAG_OFFSET,
                        value,
                    } => Some(const_of(*value).expect("the raised tag is a constant")),
                    _ => None,
                })
                .collect();
            assert_eq!(
                raised,
                alloc::vec![out_of_range],
                "arity {arity}: exactly one raise, and it is ArgumentOutOfRangeException"
            );
        }
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn compare_returns_the_ordering_it_was_handed_through_a_cell() {
        let f = decimal_seam_body("lamella_decimal_compare", vec![DECIMAL, DECIMAL], MirType::I32)
            .expect("synthesized");
        assert_eq!(f.ret, Some(MirType::I32));
        let cell = f.blocks[f.entry.index()]
            .insts
            .iter()
            .find_map(|(id, inst)| matches!(inst, Inst::InitStruct).then_some(*id))
            .expect("an out cell is allocated");
        assert_eq!(
            f.value_types[cell.0 as usize],
            INT_OUT_CELL,
            "the ordering's cell is one int32 wide, not a Decimal's sixteen bytes"
        );
        let ok = f
            .blocks
            .iter()
            .find(|b| {
                b.insts
                    .iter()
                    .any(|(_, i)| matches!(i, Inst::FieldLoad { base, offset: 0 } if *base == cell))
            })
            .expect("the ordering is read back");
        assert!(matches!(ok.terminator, Some(Terminator::Return(Some(_)))));
    }

    #[test]
    fn a_member_name_reads_a_type_object_and_traps_on_anything_else() {
        let system_type = TypeHandle(0x0200_0009);
        let f = synthesize_member_name(system_type);
        lamella_ir::verify(&f).unwrap_or_else(|e| panic!("MemberInfo.get_Name verify: {e:?}"));
        assert_eq!(f.params, vec![MirType::ObjectRef], "an instance getter: `this` alone");
        assert_eq!(f.ret, Some(MirType::ObjectRef), "a String is a reference");
        let entry = &f.blocks[f.entry.0 as usize];
        assert!(
            entry.insts.iter().any(|(_, i)| matches!(i, Inst::LoadTypeDesc { object: ValueId(0) }))
                && entry.insts.iter().any(|(_, i)| matches!(i, Inst::TypeDescAddr { handle } if *handle == system_type)),
            "the receiver's descriptor is compared with System.Type's before anything is read: {entry:?}"
        );
        assert!(
            f.blocks.iter().any(|b| b.terminator == Some(Terminator::Unreachable)),
            "a receiver that is not a Type traps"
        );
        let insts: Vec<&Inst> = f.blocks.iter().flat_map(|b| b.insts.iter().map(|(_, i)| i)).collect();
        assert!(
            insts.iter().any(|i| matches!(i, Inst::TypeName { .. }))
                && insts.iter().any(|i| matches!(i, Inst::Load { width: 2, signed: false, .. }))
                && insts
                    .iter()
                    .any(|i| matches!(i, Inst::PInvoke { import, .. } if &**import == "lamella_string_substring")),
            "the simple name is cut from the descriptor's NAME, unit by unit: {insts:?}"
        );
        for (unit, why) in [
            (b'.', "a namespace separator"),
            (b'+', "a nested type's separator"),
            (b'[', "the start of a constructed type's arguments"),
        ] {
            assert!(
                insts
                    .iter()
                    .any(|i| matches!(i, Inst::ConstInt { value, .. } if *value == i64::from(unit))),
                "the scan stops at {why}"
            );
        }
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(&[f.clone()], &["m"], &[])
            .unwrap_or_else(|e| panic!("MemberInfo.get_Name lower (ARM): {e:?}"));
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(&[f], &["m"], &[], &[])
            .unwrap_or_else(|e| panic!("MemberInfo.get_Name lower (RISC-V): {e:?}"));
    }

    #[test]
    fn the_virtual_seams_whose_placeholder_misleads_trap() {
        assert!(!slot_seam_placeholder_misleads("System.Reflection", "MemberInfo", Some("GetCustomAttributes"), 1));
        assert!(!slot_seam_placeholder_misleads("System.Reflection", "MemberInfo", Some("get_DeclaringType"), 0));
        assert!(!slot_seam_placeholder_misleads("System", "RuntimeType", Some("GetMethods"), 1));
        assert!(!slot_seam_placeholder_misleads("System", "RuntimeType", Some("MethodsNamed"), 2));
        assert!(!slot_seam_placeholder_misleads("System", "RuntimeType", Some("GetFields"), 1));
        assert!(!split_core_placeholder_lies("System", "RuntimeType", Some("FieldsNamed")));
        assert!(!split_core_placeholder_lies("System", "Type", Some("GetAccessorPairs")));
        assert!(split_core_placeholder_lies("System", "Type", Some("GetConstructorCore")));
        assert!(!slot_seam_placeholder_misleads("System", "RuntimeType", Some("get_Assembly"), 0));
        assert!(!slot_seam_placeholder_misleads("System", "RuntimeType", Some("get_Module"), 0));
        assert!(!slot_seam_placeholder_misleads("System", "ValueType", Some("Equals"), 1));
        assert!(!slot_seam_placeholder_misleads("System.Reflection", "MemberInfo", Some("GetCustomAttributes"), 2));
        assert!(!slot_seam_placeholder_misleads("System", "ValueType", Some("GetHashCode"), 0));
        assert!(!slot_seam_placeholder_misleads("System", "Object", Some("Equals"), 1));
        assert!(!slot_seam_placeholder_misleads("System.Reflection", "MemberInfo", Some("get_Name"), 0));
    }

    #[test]
    fn a_pin_change_registration_traps_in_place_of_its_body_and_nothing_beside_it_does() {
        assert!(traps_in_place_of_its_body("Lamella.Hardware", "PinEvents", Some("Register"), 5));
        assert!(!traps_in_place_of_its_body("Lamella.Hardware", "PinEvents", Some("Unregister"), 2));
        assert!(!traps_in_place_of_its_body("Lamella.Hardware", "PinEvents", Some("Dispatch"), 2));
        assert!(!traps_in_place_of_its_body("Lamella.Hardware", "PinEvents", Some("ReportLost"), 0));
        assert!(!traps_in_place_of_its_body("Lamella.Hardware", "PinEvents", Some("Register"), 4));
        assert!(!traps_in_place_of_its_body("Lamella.Hardware", "BusFactory", Some("Register"), 5));
        assert!(!traps_in_place_of_its_body("Lamella.Hardware", "PinEvents", None, 5));
    }

    /// Where a synthesized `Object.GetType` body sends one receiver: `true` when it returns the
    /// `TypeObject` it built, `false` when it reaches the trap. The receiver is modeled by its
    /// descriptor's address, which `LoadTypeDesc` answers, and the descriptor's word 0, which a
    /// `Load` of that address answers; `TypeDescAddr` of `string` answers `string_descriptor`, and of
    /// `class` (the class `Type` objects dispatch as) is recorded as the body keeping that class. A
    /// body that answers must have named `class` before it builds the object. Only the instructions
    /// the body uses are interpreted and any other panics, so a body that grows a step cannot be
    /// judged by a model that skips it.
    fn get_type_answers(
        f: &Function,
        string: Option<TypeHandle>,
        class: Option<TypeHandle>,
        descriptor: u32,
        word0: u32,
        string_descriptor: u32,
    ) -> bool {
        let mut values: alloc::collections::BTreeMap<u32, u32> = alloc::collections::BTreeMap::new();
        let mut answer = None;
        let mut kept_class = false;
        let mut block = f.entry;
        loop {
            let at = &f.blocks[block.0 as usize];
            for (value, inst) in &at.insts {
                let read = |v: &ValueId| values[&v.0];
                let result = match inst {
                    Inst::LoadTypeDesc { .. } => descriptor,
                    Inst::ConstInt { value, .. } => *value as u32,
                    Inst::Compare { op: CmpOp::Eq, lhs, rhs } => u32::from(read(lhs) == read(rhs)),
                    Inst::Load { address, width: 4, .. } => {
                        assert_eq!(read(address), descriptor, "only the receiver's descriptor is read");
                        word0
                    }
                    Inst::Binary { op: BinOp::ShrUnsigned, lhs, rhs } => read(lhs) >> read(rhs),
                    Inst::TypeDescAddr { handle } if Some(*handle) == string => string_descriptor,
                    Inst::TypeDescAddr { handle } => {
                        assert_eq!(Some(*handle), class, "only string's and the Type class's descriptors are named");
                        kept_class = true;
                        0
                    }
                    Inst::TypeObject { .. } => {
                        assert_eq!(
                            kept_class,
                            class.is_some(),
                            "the body keeps the class of the Type object it hands out, before it builds it"
                        );
                        answer = Some(value.0);
                        descriptor
                    }
                    other => panic!("the model does not interpret {other:?}"),
                };
                values.insert(value.0, result);
            }
            match at.terminator.as_ref().expect("every block ends") {
                Terminator::Branch { cond, if_true, if_false, .. } => {
                    block = if values[&cond.0] != 0 { *if_true } else { *if_false };
                }
                Terminator::Jump { target, .. } => block = *target,
                Terminator::Return(returned) => {
                    assert_eq!(returned.map(|v| v.0), answer, "it returns the Type object it built");
                    return true;
                }
                Terminator::Allocation { .. } => panic!("unexpected allocation in type test"),
                Terminator::Unreachable => return false,
            }
        }
    }

    #[test]
    fn get_type_traps_on_an_array_receiver_but_answers_a_string() {
        let string = TypeHandle(0x0200_0003);
        let runtime_type = TypeHandle(0x0200_0009);
        let f = synthesize_object_get_type(Some(string), Some(runtime_type));
        lamella_ir::verify(&f).unwrap_or_else(|e| panic!("Object.GetType verify: {e:?}"));
        let mark = crate::resolver::ARRAY_DESC_MARK;
        let (string_at, class_at, array_at) = (0x8000_1000, 0x8000_2000, 0x8000_3000);
        let class = (class_at, 12);
        let int_array = (array_at, mark | 1);
        let string_receiver = (string_at, mark | 1);
        let answers = |f: &Function, string: Option<TypeHandle>, kept: Option<TypeHandle>, (at, word0): (u32, u32)| {
            get_type_answers(f, string, kept, at, word0, string_at)
        };
        let kept = Some(runtime_type);
        assert!(answers(&f, Some(string), kept, (0, 0)), "a null descriptor answers, as null");
        assert!(answers(&f, Some(string), kept, class), "a class answers its Type");
        assert!(answers(&f, Some(string), kept, string_receiver), "a string answers its Type");
        assert!(!answers(&f, Some(string), kept, int_array), "an int[] traps");
        let bare = synthesize_object_get_type(None, None);
        lamella_ir::verify(&bare).unwrap_or_else(|e| panic!("bare Object.GetType verify: {e:?}"));
        assert!(answers(&bare, None, None, class), "a class answers its Type with no string to match");
        assert!(!answers(&bare, None, None, string_receiver), "a string traps with no string to match");
        assert!(!answers(&bare, None, None, int_array), "an int[] traps with no string to match");
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(&[f.clone()], &["m"], &[])
            .unwrap_or_else(|e| panic!("Object.GetType lower (ARM): {e:?}"));
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(&[f], &["m"], &[], &[])
            .unwrap_or_else(|e| panic!("Object.GetType lower (RISC-V): {e:?}"));
    }

    #[test]
    fn a_member_name_traps_on_a_null_name_and_in_the_utf8_tiers() {
        let f = synthesize_member_name(TypeHandle(0x0200_0009));
        let traps = f.blocks.iter().filter(|b| b.terminator == Some(Terminator::Unreachable)).count();
        assert_eq!(traps, 2, "a receiver that is not a Type traps, and so does a type with no name");
        let emission = member_name_emission(Some(TypeHandle(0x0200_0009)));
        match (crate::resolver::STORAGE_IS_BYTES, emission) {
            (false, SeamEmission::Synthesized(_)) | (true, SeamEmission::Trap(_)) => {}
            (bytes, _) => panic!("Name with STORAGE_IS_BYTES = {bytes} took the wrong emission"),
        }
        assert!(
            matches!(member_name_emission(None), SeamEmission::Trap(_)),
            "with no System.Type to check against, the getter traps"
        );
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn synthesized_math_seams_verify_and_lower() {
        for (name, params, symbol) in [
            ("Abs", &[SigType::R8][..], "lamella_fabs"),
            ("Round", &[SigType::R8][..], "lamella_rint"),
            ("Floor", &[SigType::R8][..], "lamella_math_floor"),
            ("Ceiling", &[SigType::R8][..], "lamella_math_ceiling"),
            ("Truncate", &[SigType::R8][..], "lamella_math_truncate"),
            ("Max", &[SigType::R8, SigType::R8][..], "lamella_math_max"),
            ("Min", &[SigType::R8, SigType::R8][..], "lamella_math_min"),
        ] {
            let f = math_seam_body(Some(name), params)
                .unwrap_or_else(|| panic!("Math.{name} not synthesized"));
            lamella_ir::verify(&f).unwrap_or_else(|e| panic!("Math.{name} verify: {e:?}"));
            assert_eq!(f.params.len(), params.len(), "Math.{name} arity");
            assert_eq!(f.ret, Some(MirType::F64), "Math.{name} returns a double");
            let object =
                crate::arm32::lower_object(&[f], &["m"], &[]).expect("the object path lowers it");
            let parsed = lamella_elf::read_object(&object).expect("the object parses back");
            assert!(
                parsed
                    .symbols
                    .iter()
                    .any(|s| s.name == symbol && !s.defined),
                "Math.{name} must call {symbol} as an undefined extern"
            );
        }

        assert!(
            math_seam_body(Some("Max"), &[SigType::I4, SigType::I4]).is_none(),
            "the integer overloads have managed bodies and must not take the double one's"
        );
        assert!(
            math_seam_body(Some("Abs"), &[SigType::R4]).is_none(),
            "the float overload widens to the double one in managed code"
        );
        assert!(
            math_seam_body(Some("Sqrt"), &[SigType::R8]).is_none(),
            "the transcendental group is not backed here"
        );

        assert!(
            math_seam_body(Some("Sign"), &[SigType::R8]).is_none(),
            "Sign needs a NaN throw the IR cannot express"
        );
    }

    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    #[test]
    fn synthesized_native_int_bridges_verify_and_lower() {
        let bodies = [
            ("FromRawValue", native_int_from_raw_body(), MirType::I64, MirType::NativeInt),
            ("ToRawValue (IntPtr)", native_int_to_raw_body(true), MirType::NativeInt, MirType::I64),
            ("ToRawValue (UIntPtr)", native_int_to_raw_body(false), MirType::NativeInt, MirType::I64),
        ];
        for (name, f, param, ret) in bodies {
            lamella_ir::verify(&f).unwrap_or_else(|e| panic!("{name} verify: {e:?}"));
            assert_eq!(f.params, alloc::vec![param], "{name} takes one {param:?}");
            assert_eq!(f.ret, Some(ret), "{name} returns {ret:?}");
            #[cfg(feature = "arm32")]
            crate::arm32::lower_object(core::slice::from_ref(&f), &["n"], &[])
                .unwrap_or_else(|e| panic!("{name} lowers on ARM32: {e:?}"));
            #[cfg(feature = "riscv32")]
            crate::riscv32::lower_object(core::slice::from_ref(&f), &["n"], &[], &[])
                .unwrap_or_else(|e| panic!("{name} lowers on RV32: {e:?}"));
        }
        let widened = |f: &Function| match f.blocks[0].insts[0].1 {
            Inst::Widen { signed, .. } => signed,
            ref other => panic!("ToRawValue widens, and found {other:?}"),
        };
        assert!(widened(&native_int_to_raw_body(true)), "IntPtr's raw value is sign-extended");
        assert!(!widened(&native_int_to_raw_body(false)), "UIntPtr's raw value is zero-extended");

        let size = native_int_size_body();
        lamella_ir::verify(&size).unwrap_or_else(|e| panic!("Size verify: {e:?}"));
        assert!(size.params.is_empty(), "Size takes no parameter");
        assert_eq!(size.ret, Some(MirType::I32), "Size returns an int");
        let answers: Vec<i64> = size
            .blocks
            .iter()
            .flat_map(|block| &block.insts)
            .filter_map(|(_, inst)| match inst {
                Inst::ConstInt { value, .. } => Some(*value),
                _ => None,
            })
            .collect();
        assert_eq!(answers, alloc::vec![4], "Size answers 4 on a target whose pointers are 32 bits wide");
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(core::slice::from_ref(&size), &["n"], &[])
            .unwrap_or_else(|e| panic!("Size lowers on ARM32: {e:?}"));
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(core::slice::from_ref(&size), &["n"], &[], &[])
            .unwrap_or_else(|e| panic!("Size lowers on RV32: {e:?}"));
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn alloc_like_lowers_on_every_backend() {
        let f = Function {
            params: vec![MirType::ObjectRef],
            ret: Some(MirType::ObjectRef),
            value_types: vec![MirType::ObjectRef, MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![(
                    ValueId(1),
                    Inst::AllocLike {
                        proto: ValueId(0),
                        payload_size: 12,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        lamella_ir::verify(&f).expect("AllocLike verifies");
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(&[f.clone()], &["clone_it"], &[]).expect("arm lowers AllocLike");
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(&[f.clone()], &["clone_it"], &[], &[])
            .expect("riscv lowers AllocLike");
        #[cfg(feature = "wasm")]
        crate::wasm::lower(&f).expect("wasm lowers AllocLike");
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn delegate_combine_body_verifies_and_lowers() {
        let f = delegate_combine_body();
        lamella_ir::verify(&f).expect("Combine body verifies");
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(&[f.clone()], &["combine"], &[]).expect("arm lowers Combine");
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(&[f.clone()], &["combine"], &[], &[])
            .expect("riscv lowers Combine");
        #[cfg(feature = "wasm")]
        crate::wasm::lower(&f).expect("wasm lowers Combine");
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn delegate_copy_retypes_both_single_and_multicast_entries() {
        let f = delegates::copy_entries();
        lamella_ir::verify(&f).expect("delegate copy body verifies");
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(core::slice::from_ref(&f), &["copy"], &[])
            .expect("ARM32 lowers delegate copy");
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(core::slice::from_ref(&f), &["copy"], &[], &[])
            .expect("RISC-V lowers delegate copy");
        #[cfg(feature = "wasm")]
        crate::wasm::lower(&f).expect("wasm lowers delegate copy");
    }

    #[test]
    fn a_delegate_invoke_thunk_dispatches_instead_of_returning() {
        for ret in [Some(MirType::I32), None] {
            let returns = ret.is_some();
            let f = delegate_invoke_body(&[MirType::ObjectRef, MirType::I32], ret);
            lamella_ir::verify(&f).expect("the Invoke thunk verifies");
            let dispatches = f.blocks.iter().flat_map(|b| &b.insts).any(|(_, inst)| {
                matches!(
                    inst,
                    Inst::InvokeDelegate { delegate, args, returns_value }
                        if *delegate == ValueId(0) && args == &[ValueId(1)] && *returns_value == returns
                )
            });
            assert!(
                dispatches,
                "the synthesized Invoke must dispatch through its receiver, not answer a constant"
            );
            #[cfg(feature = "arm32")]
            crate::arm32::lower_object(&[f.clone()], &["invoke"], &[]).expect("arm lowers Invoke");
            #[cfg(feature = "riscv32")]
            crate::riscv32::lower_object(&[f.clone()], &["invoke"], &[], &[])
                .expect("riscv lowers Invoke");
            #[cfg(feature = "wasm")]
            crate::wasm::lower(&f).expect("wasm lowers Invoke");
        }
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn delegate_remove_body_verifies_and_lowers() {
        let f = delegate_remove_body();
        lamella_ir::verify(&f).expect("Remove body verifies");
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(&[f.clone()], &["remove"], &[]).expect("arm lowers Remove");
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(&[f.clone()], &["remove"], &[], &[])
            .expect("riscv lowers Remove");
        #[cfg(feature = "wasm")]
        crate::wasm::lower(&f).expect("wasm lowers Remove");
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn net_seam_bodies_marshal_and_lower() {
        use alloc::boxed::Box;
        let obj = MirType::ObjectRef;
        let i32t = MirType::I32;
        let bytes = || SigType::SzArray(Box::new(SigType::U1));
        let ints = || SigType::SzArray(Box::new(SigType::I4));
        let cases: [(&str, alloc::vec::Vec<MirType>, alloc::vec::Vec<SigType>, bool, bool); 5] = [
            (
                "lamella_net_send_poll",
                vec![i32t, obj, i32t, i32t],
                vec![SigType::I4, bytes(), SigType::I4, SigType::I4],
                true,
                true,
            ),
            (
                "lamella_net_udp_send_to",
                vec![i32t, obj, i32t, i32t, obj, i32t],
                vec![SigType::I4, bytes(), SigType::I4, SigType::I4, bytes(), SigType::I4],
                true,
                true,
            ),
            (
                "lamella_net_udp_receive_from",
                vec![i32t, obj, i32t, i32t, obj, obj],
                vec![SigType::I4, bytes(), SigType::I4, SigType::I4, bytes(), ints()],
                true,
                true,
            ),
            (
                "lamella_tls_client_new",
                vec![i32t, obj],
                vec![SigType::I4, SigType::String],
                true,
                false,
            ),
            ("lamella_net_close", vec![i32t], vec![SigType::I4], false, false),
        ];
        for (label, param_types, parameters, returns_value, fold_buffer) in &cases {
            let label = *label;
            let f = runtime_seam_body(param_types, parameters, *returns_value, *fold_buffer, label);
            lamella_ir::verify(&f).unwrap_or_else(|e| panic!("{label} verify: {e:?}"));
            #[cfg(feature = "arm32")]
            crate::arm32::lower_object(&[f.clone()], &[label], &[])
                .unwrap_or_else(|e| panic!("{label} arm lower: {e:?}"));
            #[cfg(feature = "riscv32")]
            crate::riscv32::lower_object(&[f.clone()], &[label], &[], &[])
                .unwrap_or_else(|e| panic!("{label} riscv lower: {e:?}"));
            #[cfg(feature = "wasm")]
            crate::wasm::lower(&f).unwrap_or_else(|e| panic!("{label} wasm lower: {e:?}"));
        }
    }

    #[test]
    fn net_seam_passes_the_client_protocol_mask_without_reading_null_roots() {
        let i = MirType::I32;
        let roots = SigType::SzArray(alloc::boxed::Box::new(SigType::U1));
        let import = "lamella_tls_client_config";
        for explicit in [true, false] {
            let mut types = vec![i, i];
            let mut signature = vec![SigType::I4, SigType::I4];
            if explicit {
                types.push(i);
                signature.push(SigType::I4);
            }
            types.push(MirType::ObjectRef);
            signature.push(roots.clone());
            let body = runtime_seam_body(&types, &signature, true, false, import);
            lamella_ir::verify(&body).unwrap();
            let entry = &body.blocks[body.entry.index()];
            let mut expected = entry.params[..types.len() - 1].to_vec();
            if !explicit {
                let (id, Inst::ConstInt { value: 0, .. }) = entry.insts[0] else {
                    panic!("a list without the protocol mask must pass the default mask");
                };
                expected.push(id);
            }
            assert!(!entry.insts.iter().any(|(_, op)| matches!(op, Inst::Load { .. })));
            let (_, Inst::PInvoke { args, .. }) = entry.insts.last().unwrap() else {
                panic!("missing configuration call");
            };
            assert_eq!(args, &expected);
            crate::arm32::lower_object(&[body], &["client_config"], &[]).unwrap();
        }
    }

    /// The call that a runtime seam's body makes: the function it names and the arguments it passes, each as the parameter
    /// it comes from, with what is loaded from it or added to it.
    fn seam_call(body: &Function) -> (String, Vec<String>) {
        let entry = &body.blocks[body.entry.index()];
        let told = |value: ValueId| -> String {
            fn tell(entry: &BasicBlock, value: ValueId) -> String {
                if let Some(index) = entry.params.iter().position(|param| *param == value) {
                    return alloc::format!("p{index}");
                }
                match entry.insts.iter().find(|(id, _)| *id == value).map(|(_, inst)| inst) {
                    Some(Inst::Convert { value, .. }) => tell(entry, *value),
                    Some(Inst::ConstInt { value, .. }) => alloc::format!("{value}"),
                    Some(Inst::FuncAddr { func }) => alloc::format!("f{func}"),
                    Some(Inst::Load { address, .. }) => alloc::format!("[{}]", tell(entry, *address)),
                    Some(Inst::Binary { op: BinOp::Add, lhs, rhs }) => {
                        alloc::format!("{}+{}", tell(entry, *lhs), tell(entry, *rhs))
                    }
                    other => panic!("a seam's argument comes from {other:?}"),
                }
            }
            tell(entry, value)
        };
        let mut calls = entry.insts.iter().filter_map(|(_, inst)| match inst {
            Inst::PInvoke { import, args } => Some((String::from(&**import), args.iter().map(|arg| told(*arg)).collect())),
            _ => None,
        });
        let call = calls.next().expect("the seam calls its native function");
        assert!(calls.next().is_none(), "one call");
        call
    }

    /// **A TLS CLIENT's FUNCTIONS ALL REACH THE NATIVE TLS LAYER.** Left out of the table, each answers its placeholder: no
    /// report on the certificate, so the class library takes every chain for unchecked; no word of the peer's refusal; no
    /// orderly close; no client certificate.
    #[test]
    fn a_tls_clients_functions_all_reach_the_native_layer() {
        let tls = |m| net_seam_import("System.Net.Security", "TlsNative", Some(m));
        assert_eq!(tls("SessionFlags"), Some("lamella_tls_session_flags"));
        assert_eq!(tls("PeerAlert"), Some("lamella_tls_peer_alert"));
        assert_eq!(tls("CloseNotify"), Some("lamella_tls_close_notify"));
        assert_eq!(tls("ClientConfigIdentity"), Some("lamella_tls_client_config_identity"));
        assert_eq!(tls("CheckIdentity"), Some("lamella_tls_check_identity"));
        assert_eq!(tls("ServerConfig"), Some("lamella_tls_server_config"));
        assert_eq!(tls("ServerNew"), Some("lamella_tls_server_new"));
    }

    /// The client's certificate chain and its key cross as an address and a length each. The roots before them do not
    /// cross: the class library passes null there, and a length read through null is whatever lies at address 0.
    #[test]
    fn the_client_identity_crosses_whole_and_its_null_roots_do_not() {
        let i32t = MirType::I32;
        let objt = MirType::ObjectRef;
        let bytes = || SigType::SzArray(alloc::boxed::Box::new(SigType::U1));
        let body = runtime_seam_body(
            &[i32t, i32t, i32t, objt, objt, objt],
            &[SigType::I4, SigType::I4, SigType::I4, bytes(), bytes(), bytes()],
            true,
            false,
            "lamella_tls_client_config_identity",
        );
        lamella_ir::verify(&body).expect("the body is well-formed MIR");
        assert_eq!(
            seam_call(&body),
            (
                String::from("lamella_tls_client_config_identity"),
                ["p0", "p1", "p2", "p4+4", "[p4]", "p5+4", "[p5]"].map(String::from).to_vec()
            )
        );
        crate::arm32::lower_object(&[body], &["identity"], &[]).expect("arm lowers it");
    }

    /// **A COMPILED PROGRAM's CLOCK TELLS THE RUNTIME WHAT IT WAS SET TO**, as the interpreter's does: the ticks and
    /// whether the clock is set. A TLS engine checks a certificate's dates by that, and it cannot read the managed clock.
    #[test]
    fn the_managed_clock_tells_the_runtime_when_it_is_set() {
        let body = clock_seam_body(Some("WallClockChanged"), &[SigType::I8, SigType::Boolean])
            .expect("the clock's report has a native half");
        lamella_ir::verify(&body).expect("the body is well-formed MIR");
        assert_eq!(body.ret, None);
        assert_eq!(
            seam_call(&body),
            (String::from("lamella_clock_wall_changed"), ["p0", "p1"].map(String::from).to_vec())
        );
        crate::arm32::lower_object(&[body], &["wall_clock_changed"], &[]).expect("arm lowers it");
        assert!(clock_seam_body(Some("WallClockChanged"), &[SigType::I8]).is_none(), "matched on its whole signature");
    }

    #[test]
    fn net_seam_maps_the_poll_drivers_to_the_parking_wrappers() {
        let socket = |m| net_seam_import("System.Net.Sockets", "Socket", Some(m));
        assert_eq!(socket("ConnectPoll"), Some("lamella_thread_connect_poll"));
        assert_eq!(socket("AcceptPoll"), Some("lamella_thread_accept_poll"));
        assert_eq!(socket("SendPoll"), Some("lamella_thread_send_poll"));
        assert_eq!(socket("ReceivePoll"), Some("lamella_thread_recv_poll"));
        assert_eq!(socket("ConnectStart"), Some("lamella_net_connect_start"));
        assert_eq!(socket("ListenStart"), Some("lamella_net_listen_start"));
        assert_eq!(socket("LocalPort"), Some("lamella_net_local_port"));
        assert_eq!(socket("SetRecvTimeout"), Some("lamella_net_set_recv_timeout"));
        assert_eq!(socket("UdpMaxDatagram"), Some("lamella_net_udp_max_datagram"));
        assert_eq!(socket("CloseSocket"), Some("lamella_net_close"));
    }

    /// A missing timed wait or result must trap. Sleep can yield without
    /// making any claim about the state of another thread.
    #[test]
    fn the_timed_seams_that_lie_are_trapped_and_the_one_that_degrades_is_not() {
        let lies = |t, m| timed_seam_placeholder_lies("System.Threading", t, Some(m));

        assert!(lies("Monitor", "WaitLockTimeout"), "Monitor.Wait(o, ms) waits not at all");
        assert!(lies("Monitor", "WaitTimedOut"), "and reports it was pulsed");
        assert!(lies("Thread", "JoinThreadTimeout"), "Thread.Join(ms) joins nothing");
        assert!(lies("Thread", "JoinTimedOut"), "and reports the thread finished");

        assert!(!lies("Thread", "SleepThread"), "Sleep degrades to a yield, deliberately");
        assert!(!lies("Thread", "JoinThread"));
        assert!(!lies("Thread", "ThreadFinished"));
        assert!(!lies("Monitor", "WaitLock"));
        assert!(!lies("Thread", "SomeFutureMember"));
    }

    /// The `Thread` seam names, pinned because a mismatch here is invisible until a device link.
    ///
    /// The spelling is load-bearing. In `runtime-support` the `_impl` suffix marks the ANCHORED half
    /// of a pair: `anchor_seam_shim!("x")` emits the symbol `x`, which records the safepoint and
    /// tail-calls `x_impl`. A seam that parks is written `..._impl` with a shim beside it; one that
    /// does not park is named directly. `lamella_thread_finished` neither parks nor allocates, so it
    /// has neither.
    ///
    /// The native table handles the timed pair only in a linked image.
    /// `Buffer` refuses a REFERENCE element, and the reason it needs its own check is that the
    /// element SHIFT cannot refuse one.
    ///
    /// This is the case a check of the shift alone gets wrong. `array_element_shift` accepts
    /// anything it can stride, and an `object[]` strides perfectly well -- 4-byte pointers -- so it
    /// comes back with a shift identical to `int[]`'s. Measuring it would make
    /// `Buffer.ByteLength(new object[2])` answer 8 where .NET raises, and `Buffer.BlockCopy` would
    /// then happily reinterpret a live pointer array as bytes.
    #[test]
    fn buffer_refuses_a_reference_element_the_shift_alone_cannot_refuse() {
        assert!(
            i64::from(crate::resolver::ELEMENT_KIND_REFERENCE) <= MAX_STRIDABLE_ELEMENT_KIND,
            "a reference element strides; if that ever stops being true this check is dead code"
        );

        let f = buffer_byte_length_body();
        let consts: alloc::vec::Vec<i64> = f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|(_, inst)| match inst {
                Inst::ConstInt { value, .. } => Some(*value),
                _ => None,
            })
            .collect();
        assert!(
            consts.contains(&i64::from(crate::resolver::ELEMENT_KIND_REFERENCE)),
            "the body compares against the reference kind: {consts:?}"
        );
        assert!(
            consts.contains(&-1),
            "the decline edge answers corlib's -1 sentinel: {consts:?}"
        );
    }

    /// The enum `ToString` symbol's shape, and the discriminator that keeps two assemblies apart.
    ///
    /// The SHAPE is what is pinned, and changing it has to be a deliberate act: the name is baked
    /// into objects a previous build already emitted, so a consumer linking against one of those
    /// resolves the old spelling and a rename breaks it silently.
    #[test]
    fn the_enum_tostring_symbol_is_discriminated_by_its_owner() {
        let corlib = b"one assembly's CIL";
        let other = b"a different assembly's CIL";
        let token = 0x0200_0028u32;

        assert_eq!(
            enum_tostring_symbol("", token),
            "__lamella_enum_tostring_02000028",
            "a PROGRAM object takes no prefix, exactly as its functions are the bare f{{rid}}"
        );
        assert_ne!(
            enum_tostring_symbol(&library_prefix(corlib), token),
            enum_tostring_symbol(&library_prefix(other), token),
            "same row, different owners, different symbols"
        );
        assert_eq!(library_prefix(corlib), library_prefix(corlib));
        assert!(
            enum_tostring_symbol(&library_prefix(corlib), token)
                .ends_with("__lamella_enum_tostring_02000028")
        );
    }

    #[test]
    fn thread_seam_maps_the_scheduler_entry_points_and_leaves_the_timed_pair_unmapped() {
        let thread = |m| thread_seam_import("System.Threading", "Thread", Some(m));
        assert_eq!(thread("YieldThread"), Some("lamella_thread_yield"));
        assert_eq!(thread("JoinThread"), Some("lamella_thread_join"));
        assert_eq!(thread("SleepThread"), Some("lamella_thread_sleep"));
        assert_eq!(thread("ThreadFinished"), Some("lamella_thread_finished"));

        // These two require the linked native scheduler.
        assert_eq!(thread("JoinThreadTimeout"), None);
        assert_eq!(thread("JoinTimedOut"), None);
        assert_eq!(thread("StartThread"), None);
        assert_eq!(
            thread_seam_import("System.Threading", "Monitor", Some("JoinThread")),
            None,
            "only System.Threading.Thread maps"
        );
    }

    #[test]
    fn monitor_seam_maps_the_lock_intrinsics_to_the_lock_table() {
        let monitor = |m| monitor_seam_import("System.Threading", "Monitor", Some(m));
        assert_eq!(monitor("EnterLock"), Some("lamella_monitor_enter"));
        assert_eq!(monitor("ExitLock"), Some("lamella_monitor_exit"));
        assert_eq!(monitor("TryEnterLock"), Some("lamella_monitor_try_enter"));
        assert_eq!(monitor("IsEnteredLock"), Some("lamella_monitor_is_entered"));
        assert_eq!(monitor("WaitLock"), Some("lamella_monitor_wait"));
        assert_eq!(monitor("PulseLock"), Some("lamella_monitor_pulse"));
        assert_eq!(monitor("PulseAllLock"), Some("lamella_monitor_pulse_all"));
        assert_eq!(monitor("Enter"), None, "the managed wrappers lower normally");
        assert_eq!(
            monitor_seam_import("System.Threading", "Thread", Some("EnterLock")),
            None
        );
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn monitor_seam_bodies_marshal_and_lower() {
        let obj = MirType::ObjectRef;
        for (label, returns_value) in [
            ("lamella_monitor_enter", false),
            ("lamella_monitor_exit", false),
            ("lamella_monitor_try_enter", true),
            ("lamella_monitor_is_entered", true),
            ("lamella_monitor_wait", false),
            ("lamella_monitor_pulse", false),
            ("lamella_monitor_pulse_all", false),
        ] {
            let f = runtime_seam_body(
                core::slice::from_ref(&obj),
                &[SigType::Object],
                returns_value,
                false,
                label,
            );
            lamella_ir::verify(&f).unwrap_or_else(|e| panic!("{label} verify: {e:?}"));
            #[cfg(feature = "arm32")]
            crate::arm32::lower_object(&[f.clone()], &[label], &[])
                .unwrap_or_else(|e| panic!("{label} arm lower: {e:?}"));
            #[cfg(feature = "riscv32")]
            crate::riscv32::lower_object(&[f.clone()], &[label], &[], &[])
                .unwrap_or_else(|e| panic!("{label} riscv lower: {e:?}"));
            #[cfg(feature = "wasm")]
            crate::wasm::lower(&f).unwrap_or_else(|e| panic!("{label} wasm lower: {e:?}"));
        }
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn monitor_owner_only_bodies_call_for_the_owner_and_raise_for_anyone_else() {
        let imports = |block: &BasicBlock| -> Vec<String> {
            block
                .insts
                .iter()
                .filter_map(|(_, inst)| match inst {
                    Inst::PInvoke { import, .. } => Some(import.to_string()),
                    _ => None,
                })
                .collect()
        };
        let stores = |block: &BasicBlock| -> Vec<(u32, Option<i64>)> {
            let constant = |value: ValueId| {
                block.insts.iter().find_map(|(id, inst)| match inst {
                    Inst::ConstInt { value: c, .. } if *id == value => Some(*c),
                    _ => None,
                })
            };
            block
                .insts
                .iter()
                .filter_map(|(_, inst)| match inst {
                    Inst::StaticStore { owner: StaticOwner::Own, offset, value } => {
                        Some((*offset, constant(*value)))
                    }
                    _ => None,
                })
                .collect()
        };
        let tag = i64::from(lamella_metadata::exception_tag_for_name(
            "System.Threading",
            "SynchronizationLockException",
        ));
        for import in ["lamella_monitor_exit", "lamella_monitor_wait", "lamella_monitor_pulse", "lamella_monitor_pulse_all"] {
            let f = monitor_owner_only_body(&[MirType::ObjectRef], import, SeamTarget::Flat);
            lamella_ir::verify(&f).unwrap_or_else(|e| panic!("{import} verify: {e:?}"));
            let entry = &f.blocks[f.entry.index()];
            let Some(Terminator::Branch { cond, if_true, if_false, .. }) = &entry.terminator else {
                panic!("{import}: the body branches on the ownership test: {:?}", entry.terminator)
            };
            let asked: Vec<(ValueId, String)> = entry
                .insts
                .iter()
                .filter_map(|(id, inst)| match inst {
                    Inst::PInvoke { import, .. } => Some((*id, import.to_string())),
                    _ => None,
                })
                .collect();
            assert_eq!(
                asked,
                [(*cond, String::from("lamella_monitor_is_entered"))],
                "{import}: the branch reads the table's answer"
            );
            let owner = &f.blocks[if_true.index()];
            assert_eq!(imports(owner), [import], "{import}: the owner's side makes the native call");
            assert!(stores(owner).is_empty(), "{import}: the owner's call raises nothing: {:?}", stores(owner));
            assert!(matches!(owner.terminator, Some(Terminator::Return(None))));
            let other = &f.blocks[if_false.index()];
            assert!(imports(other).is_empty(), "{import}: anyone else's call reaches no native code: {:?}", imports(other));
            assert_eq!(
                stores(other),
                [(cil::G_EXCEPTION_MESSAGE_OFFSET, Some(0)), (cil::G_EXCEPTION_TAG_OFFSET, Some(tag))],
                "{import}: anyone else gets SynchronizationLockException with no earlier message"
            );
            assert!(matches!(other.terminator, Some(Terminator::Return(None))));
            #[cfg(feature = "arm32")]
            crate::arm32::lower_object(&[f.clone()], &[import], &[])
                .unwrap_or_else(|e| panic!("{import} arm lower: {e:?}"));
            #[cfg(feature = "riscv32")]
            crate::riscv32::lower_object(&[f.clone()], &[import], &[], &[])
                .unwrap_or_else(|e| panic!("{import} riscv lower: {e:?}"));
            #[cfg(feature = "wasm")]
            crate::wasm::lower(&f).unwrap_or_else(|e| panic!("{import} wasm lower: {e:?}"));
        }
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn deferred_trap_body_verifies_and_lowers_to_a_trap() {
        let f = deferred_trap_body();
        lamella_ir::verify(&f).expect("deferred trap body verifies");
        assert!(
            matches!(f.blocks[0].terminator, Some(Terminator::Unreachable)),
            "the deferred body is a trap, never a return"
        );
        crate::arm32::lower_object(&[f], &["deferred"], &[]).expect("it lowers on the object path");
    }

    /// `Lamella.Hardware.BoardBuses`' two seams are one call each into the runtime-support archive,
    /// passing the managed arguments through in order, and on each ISA the call leaves the object as
    /// an undefined extern for the link to resolve against the archive. Matched on the signature: a
    /// near miss is not this seam.
    #[test]
    fn board_buses_seams_call_the_archive_s_two_lookups() {
        for (name, params, import) in [
            ("Length", &[SigType::I4, SigType::I4][..], "lamella_board_buses_length"),
            ("Word", &[SigType::I4, SigType::I4, SigType::I4][..], "lamella_board_buses_word"),
        ] {
            let body = board_buses_seam_body(Some(name), params).expect("the lookup is synthesized");
            assert_eq!(body.ret, Some(MirType::I32), "{name} answers one word");
            assert_eq!(body.params, vec![MirType::I32; params.len()], "{name} takes its int arguments");
            match (&body.blocks[0].params[..], &body.blocks[0].insts[..]) {
                (incoming, [(result, Inst::PInvoke { import: called, args })]) => {
                    assert_eq!(&called[..], import);
                    assert_eq!(args, incoming, "{name} passes its arguments through, in order");
                    assert_eq!(
                        body.blocks[0].terminator,
                        Some(Terminator::Return(Some(*result))),
                        "and the archive's answer is {name}'s"
                    );
                }
                other => panic!("expected one call into the archive, got {other:?}"),
            }
            assert!(lamella_ir::verify(&body).is_ok(), "{:?}", lamella_ir::verify(&body));
            let calls_the_archive = |object: &[u8]| {
                lamella_elf::read_object(object)
                    .expect("the object parses back")
                    .symbols
                    .iter()
                    .any(|s| s.name == import && !s.defined)
            };
            #[cfg(feature = "arm32")]
            assert!(calls_the_archive(
                &crate::arm32::lower_object(&[body.clone()], &["lookup"], &[]).expect("ARM lowers it")
            ));
            #[cfg(feature = "riscv32")]
            assert!(calls_the_archive(
                &crate::riscv32::lower_object(&[body.clone()], &["lookup"], &[], &[])
                    .expect("RISC-V lowers it")
            ));
            let _ = calls_the_archive;
        }
        for (name, params) in [
            ("Length", &[SigType::I4][..]),
            ("Length", &[SigType::I4, SigType::I8][..]),
            ("Word", &[SigType::I4, SigType::I4][..]),
            ("Count", &[SigType::I4, SigType::I4][..]),
        ] {
            assert!(board_buses_seam_body(Some(name), params).is_none(), "{name}{params:?} is not this seam");
        }
    }

    /// The table a board names is laid as the STRONG global `lamella_board_buses`, its words
    /// little-endian and word-aligned in read-only data merged with the code, where the archive's
    /// lookups find each bus; and a table that fails the bake's check is refused by name rather than
    /// laid.
    #[cfg(feature = "linked")]
    #[test]
    fn a_board_s_bus_table_is_laid_strong_and_word_aligned_or_refused() {
        let table: &[u32] = &[
            0x5355_424C, 1, 10, 3, 1, 0, 2, 0x2380_0000, 0, 2, 0, 8, 0x4009_0000, 0x250, 0x4002_8024,
            0x4003_8014, 0x4002_802C, 0x4003_8018, 3, 150_000_000, 3, 0, 12, 0x4008_0000, 0x4_0240, 0x4002_8084, 0x4003_8044, 0x4002_8094, 0x4003_804C,
            0x4002_809C, 0x4003_8050, 1, 12_000_000, 1, 17,
        ];
        let object = board_buses_object(table).expect("a checked table is laid");
        let symbol = object
            .symbols
            .iter()
            .find(|s| s.name == BOARD_BUSES_SYMBOL)
            .expect("the table's symbol");
        assert!(symbol.defined, "laid here, not left to the archive");
        assert_eq!(
            symbol.binding,
            lamella_elf::Binding::Global,
            "strong, so it wins over the archive's weak default"
        );
        assert_eq!(symbol.size as usize, table.len() * 4, "sized to the whole table");
        assert_eq!(symbol.value % 4, 0, "word-aligned");
        assert!(object.text_align >= 4, "and the merged data keeps that alignment");
        let laid: Vec<u32> = object.text[symbol.value as usize..][..table.len() * 4]
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        assert_eq!(laid, table, "the words, little-endian, as given");
        let read = |index: usize| laid.get(index).copied();
        assert_eq!(lamella_board_buses::length(read, 2, 0), 8, "I2C0's eight words");
        assert_eq!(lamella_board_buses::word(read, 3, 0, 11), 17, "SPI0's select is GP17");
        assert_eq!(lamella_board_buses::length(read, 2, 1), 0, "the board has no I2C1");
        match board_buses_object(&[0x5355_424C, 2, 10, 0]) {
            Err(error @ BuildError::BoardBusTable(_)) => {
                let said = alloc::format!("{error}");
                assert!(said.contains("bus table"), "the refusal names the table: {said}");
            }
            other => panic!("a table of another layout version must be refused, got {other:?}"),
        }
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn mmio_seam_bodies_are_inline_memory_ops() {
        for width in [1u32, 2, 4] {
            let read = mmio_read_body(width);
            let load_width = read.blocks.iter().flat_map(|b| &b.insts).find_map(|(_, i)| match i {
                Inst::Load { width: w, .. } => Some(*w),
                _ => None,
            });
            assert_eq!(load_width, Some(width), "Read{} loads exactly {width} bytes", width * 8);
            assert!(
                read.blocks.iter().flat_map(|b| &b.insts).all(|(_, i)| matches!(
                    i,
                    Inst::Load { .. } | Inst::ConstInt { .. }
                )),
                "the read must lower to a bare Load, not a call"
            );
            let write = mmio_write_body(width);
            let store_width = write.blocks.iter().flat_map(|b| &b.insts).find_map(|(_, i)| match i {
                Inst::Store { width: w, .. } => Some(*w),
                _ => None,
            });
            assert_eq!(store_width, Some(width), "Write{} stores exactly {width} bytes", width * 8);
            assert!(
                write.blocks.iter().flat_map(|b| &b.insts).all(|(_, i)| matches!(
                    i,
                    Inst::Store { .. } | Inst::ConstInt { .. }
                )),
                "the write must lower to a bare Store, not a call"
            );
            for (label, f) in [("mmio_read", read), ("mmio_write", write)] {
                lamella_ir::verify(&f).unwrap_or_else(|e| panic!("{label}{width} verify: {e:?}"));
                #[cfg(feature = "arm32")]
                crate::arm32::lower_object(&[f.clone()], &[label], &[])
                    .unwrap_or_else(|e| panic!("{label}{width} arm lower: {e:?}"));
                #[cfg(feature = "riscv32")]
                crate::riscv32::lower_object(&[f.clone()], &[label], &[], &[])
                    .unwrap_or_else(|e| panic!("{label}{width} riscv lower: {e:?}"));
                #[cfg(feature = "wasm")]
                crate::wasm::lower(&f).unwrap_or_else(|e| panic!("{label}{width} wasm lower: {e:?}"));
            }
        }
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    #[test]
    fn thread_seam_bodies_marshal_and_lower() {
        // A stand-in ThreadEntry at index 1 gives the function address a real target.
        let obj = MirType::ObjectRef;
        let i32t = MirType::I32;
        let entry_stub = || Function {
            params: vec![MirType::ObjectRef],
            ret: None,
            value_types: vec![MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: Vec::new(),
                terminator: Some(Terminator::Return(None)),
            }],
        };
        let current = thread_current_body(None);
        lamella_ir::verify(&current).expect("GetCurrentThread body verifies");
        assert_eq!(current.ret, Some(obj));
        assert_eq!(current.params, [obj, obj]);
        assert_eq!(seam_call(&current), ("lamella_thread_current".into(), vec!["p0".into(), "p1".into()]));
        let reset = thread_current_body(Some(1));
        lamella_ir::verify(&reset).expect("the reset function is a code address");
        assert_eq!(
            seam_call(&reset),
            ("lamella_thread_current_with_reset".into(), vec!["p0".into(), "p1".into(), "f1".into()])
        );
        let legacy = thread_start_body(&[obj, i32t], 1);
        let start = thread_start_body(&[obj, i32t, obj], 1);
        for (body, index) in [(&legacy, 0), (&start, 2)] {
            lamella_ir::verify(body).expect("StartThread body verifies");
            let entry = &body.blocks[body.entry.index()];
            assert!(entry.insts.iter().any(|(_, inst)| matches!(
                inst, Inst::Convert { value, kind: ConvKind::RefToInt } if *value == entry.params[index]
            )));
        }
        #[cfg(feature = "arm32")]
        crate::arm32::lower_object(
            &[start.clone(), entry_stub()],
            &["start_thread", "thread_entry"],
            &[],
        )
        .expect("arm lowers StartThread");
        #[cfg(feature = "riscv32")]
        crate::riscv32::lower_object(
            &[start.clone(), entry_stub()],
            &["start_thread", "thread_entry"],
            &[],
            &[],
        )
        .expect("riscv lowers StartThread");
        #[cfg(feature = "wasm")]
        crate::wasm::lower_module(&[start.clone(), entry_stub()])
            .expect("wasm lowers StartThread");
        for (label, param_types, parameters) in [
            ("lamella_thread_yield", alloc::vec::Vec::new(), alloc::vec::Vec::new()),
            ("lamella_thread_join", vec![i32t], vec![SigType::I4]),
            ("lamella_thread_sleep", vec![i32t], vec![SigType::I4]),
        ] {
            let f = runtime_seam_body(&param_types, &parameters, false, false, label);
            lamella_ir::verify(&f).unwrap_or_else(|e| panic!("{label} verify: {e:?}"));
            #[cfg(feature = "arm32")]
            crate::arm32::lower_object(&[f.clone()], &[label], &[])
                .unwrap_or_else(|e| panic!("{label} arm lower: {e:?}"));
            #[cfg(feature = "riscv32")]
            crate::riscv32::lower_object(&[f.clone()], &[label], &[], &[])
                .unwrap_or_else(|e| panic!("{label} riscv lower: {e:?}"));
            #[cfg(feature = "wasm")]
            crate::wasm::lower(&f).unwrap_or_else(|e| panic!("{label} wasm lower: {e:?}"));
        }
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn synthesized_console_writers_verify_and_lower() {
        let bodies = [
            console_body(
                Some(MirType::ObjectRef),
                true,
                Some("lamella_console_write"),
                true,
            ),
            console_body(
                Some(MirType::I32),
                false,
                Some("lamella_console_write_i32"),
                true,
            ),
            console_body(
                Some(MirType::I64),
                false,
                Some("lamella_console_write_i64"),
                true,
            ),
            console_body(
                Some(MirType::I32),
                false,
                Some("lamella_console_write_char"),
                false,
            ),
            console_body(None, false, None, true),
        ];
        for f in bodies {
            lamella_ir::verify(&f).expect("a synthesized console body verifies");
            crate::arm32::lower_object(&[f], &["c"], &[])
                .expect("a synthesized console body lowers");
        }
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn synthesized_substring_and_char_tostring_verify_and_lower() {
        let bodies = [
            synthesize_runtime_reader("System", "String", Some("Substring"), 1, None).unwrap(),
            synthesize_runtime_reader("System", "String", Some("Substring"), 2, None).unwrap(),
            char_to_string_body(),
        ];
        for f in bodies {
            lamella_ir::verify(&f).expect("a synthesized string body verifies");
            crate::arm32::lower_object(&[f], &["s"], &[]).expect("it lowers on the object path");
        }
    }

    /// The host guard that `debug_assert!` could not be: an IMAGE reaching a string-allocating seam
    /// without a nameable `System.String` is refused at build time, naming the seam.
    ///
    /// **THIS IS THE ONLY PLACE THE GUARD CAN REFUSE THE BUILD, WHICH IS WHY IT IS TESTED HERE.** The
    /// archive is built `--release` with `panic = "abort"`, so a debug assertion inside it compiles
    /// out, and any other assertion can only stop a device that is already running the program. On
    /// the host there is an exit code.
    ///
    /// The two arms are the whole point: WITH a descriptor table this is an image and the build is
    /// refused; WITHOUT one it is a bare object lowering that has no type world, nothing can dispatch
    /// on a string it makes, and the guard must stay out of the way -- which is exactly what the two
    /// seam-lowering tests beside this one do.
    #[cfg(feature = "arm32")]
    #[test]
    fn an_image_reaching_a_string_seam_without_a_string_descriptor_is_refused() {
        let body = char_to_string_body();
        lamella_ir::verify(&body).expect("the synthesized body verifies");

        crate::arm32::lower_object(&[body.clone()], &["c"], &[])
            .expect("a bare object lowering has no type world and is not guarded");

        let described = [crate::resolver::TypeMeta {
            handle: lamella_ir::TypeHandle(0x0200_0001),
            type_tag: 0,
            vtable: alloc::vec::Vec::new(),
            itable: alloc::vec::Vec::new(),
            base: None,
            words: None,
            pointee: None,
            reflection_kind: 0,
            exported: false,
            finalizer_slot: None,
            laid_by_owner: false,
            full_name: None,
        }];
        let refused = crate::arm32::lower_object_vtables(&[body], &["c"], &[], &described);
        match refused {
            Err(crate::arm32::LowerError::StringSeamWithoutDescriptor { seam }) => {
                assert_eq!(
                    seam, "lamella_char_to_string",
                    "the refusal names the seam that forced the descriptor, not a condition"
                );
            }
            other => panic!(
                "an image reaching a string seam with no `System.String` must be REFUSED on the \
                 host -- the device cannot report it: {other:?}"
            ),
        }
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn synthesized_single_to_string_verifies_and_lowers() {
        let f = single_to_string_body();
        lamella_ir::verify(&f).expect("Single.ToString body verifies");
        let obj =
            lamella_elf::read_object(&crate::arm32::lower_object(&[f], &["sts"], &[]).unwrap())
                .unwrap();
        assert!(
            obj.symbols
                .iter()
                .any(|s| s.name == "lamella_single_to_string" && !s.defined),
            "the formatter is an undefined extern the link resolves against runtime-support"
        );
        assert!(
            !obj.symbols
                .iter()
                .any(|s| s.name == "lamella_double_to_string"),
            "a float must not reach the double's formatter"
        );
    }

    #[cfg(feature = "arm32")]
    #[test]
    fn synthesized_double_to_string_verifies_and_lowers() {
        let f = double_to_string_body();
        lamella_ir::verify(&f).expect("Double.ToString body verifies");
        let obj =
            lamella_elf::read_object(&crate::arm32::lower_object(&[f], &["dts"], &[]).unwrap())
                .unwrap();
        assert!(
            obj.symbols
                .iter()
                .any(|s| s.name == "lamella_double_to_string" && !s.defined),
            "the formatter is an undefined extern the link resolves against runtime-support"
        );
    }

    #[test]
    fn rejects_an_unknown_target() {
        assert!(matches!(
            build(b"any bytes", "no-such-chip", BuildKind::Release),
            Err(BuildError::UnsupportedTarget)
        ));
    }

    #[test]
    fn reports_malformed_cil_for_a_chip_target() {
        assert!(matches!(
            build(b"not a managed assembly", "microbit", BuildKind::Release),
            Err(BuildError::Parse)
        ));
    }

    /// A one-block Python function that returns its argument: no allocation, no `PyIntrinsic`, no
    /// float -- the shape the flat path is FOR, and the shape that has been on nRF51 silicon.
    fn py_identity() -> Function {
        Function {
            params: vec![MirType::PyValue],
            ret: Some(MirType::PyValue),
            value_types: vec![MirType::PyValue],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        }
    }

    /// EVERY chip the guard admits must reach an arm that produces an image. The guard and the
    /// boot-image match are two lists that could drift apart silently -- a chip accepted by the
    /// guard and unhandled by the match would fall to `UnsupportedTarget` AFTER lowering, reporting
    /// "unsupported" about a target that is supported. Walking the constant is what makes the two
    /// one list rather than two that happen to agree today.
    #[test]
    fn build_py_reaches_every_cortex_m_target_the_guard_admits() {
        for target in CORTEX_M_TARGETS {
            let image = build_py(&[py_identity()], target)
                .unwrap_or_else(|e| panic!("{target} must produce an image, got {e:?}"));
            assert!(
                image.len() > 8,
                "{target}: an image is more than a bare vector table"
            );
        }
    }

    /// AN RP2350 LINKED IMAGE IS WHERE THE BOOTROM LOOKS, AND ITS HEAP TAKES THE RAM THE STATICS AND
    /// THE STACK LEAVE: the vector table and the IMAGE_DEF block at the bottom of XIP flash, the
    /// startup after them, the text at `0x1000_0100`, a heap from the statics the link reported up to
    /// the stack's floor, and a stack that descends from below the verdict mailbox.
    #[cfg(feature = "linked")]
    #[test]
    fn an_rp2350_linked_image_gives_its_heap_the_ram_between_the_statics_and_the_stack() {
        let text = [0xAAu8; 8];
        let word = |image: &[u8], at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
        let literals = |image: &[u8]| -> Vec<u32> { (0x54..0x100).step_by(4).map(|at| word(image, at)).collect() };

        let image = rp2350_linked_image(4, &text, RP2350_STATICS_BASE, None, None, None);
        assert_eq!(
            word(&image, 0),
            0x2007_F000,
            "the stack starts at the verdict mailbox's base, so it descends below the mailbox"
        );
        assert_eq!(word(&image, 4), 0x1000_0055, "reset enters the startup, in Thumb");
        let hard_fault = word(&image, 12);
        assert!(
            hard_fault > 0x1000_0055 && hard_fault < 0x1000_0100 && hard_fault & 1 == 1,
            "HardFault reaches the recording handler inside the startup, not a bare spin"
        );
        for (i, expected) in [0xffff_ded3u32, 0x1021_0142, 0x0000_01ff, 0x0000_0000, 0xab12_3579].iter().enumerate() {
            assert_eq!(word(&image, 64 + 4 * i), *expected, "IMAGE_DEF word {i}");
        }
        assert_eq!(&image[0x100..0x100 + text.len()], &text, "the text begins at 0x1000_0100");
        assert!(
            image[0x54..0x100].windows(4).any(|op| op == [0x80, 0xF3, 0x0A, 0x88]),
            "the startup gives the core the main stack's limit: msr MSPLIM, r0"
        );
        let pool = literals(&image);
        assert!(
            pool.contains(&0x2001_0000),
            "no statics leave the heap at the window's base"
        );
        assert!(
            pool.contains(&0x2006_F000),
            "the heap ends at the stack's floor, 64 KiB below the mailbox, and the startup clears \
             through it"
        );
        assert!(!pool.contains(&0x2002_0000), "the heap does not end 64 KiB above its start");
        assert!(pool.contains(&0x1000_0105), "the entry is the text base plus its offset, in Thumb");
        assert!(pool.contains(&0x2000_0000), "a fault is recorded where a Nordic image records one");

        let raised = literals(&rp2350_linked_image(4, &text, 0x2001_2345, None, None, None));
        assert!(raised.contains(&0x2001_2348), "the heap starts above the statics' end");
        assert!(raised.contains(&0x2006_F000), "and still ends at the stack's floor");
    }

    /// THE RP2350 STATICS WINDOW IS SIZED BY WHAT THE LINK PUTS IN IT: it starts above every band the
    /// runtime archive keeps at a fixed address and reaches the stack's floor, so an archive whose
    /// own state is tens of kilobytes -- a TLS build's is -- links where a fixed 4 KiB window would
    /// refuse it, and only statics that would reach the stack are refused.
    #[cfg(feature = "linked")]
    #[test]
    fn the_rp2350_statics_window_runs_from_above_the_archives_bands_to_the_stack_floor() {
        let (base, capacity) = LinkedPart::Rp2350.statics_window();
        assert_eq!(
            base, 0x2001_0000,
            "above the archive's thread stacks, which end by 0x2000_F800"
        );
        let workers = LinkedPart::Rp2350.workers();
        assert_eq!((workers.base, workers.bytes, workers.end()), (0x2000_3800, 16384, 0x2000_F800));
        assert!(workers.end() <= base);
        assert_eq!(
            base + capacity,
            RP2350_STACK_FLOOR,
            "and up to the stack's floor"
        );
        assert!(
            capacity > 58_869,
            "a TLS build's 58,869 B of archive state fits, with room left"
        );
    }

    /// EACH NORDIC PART's RAM PLAN, PINNED AS NUMBERS. Spelled out rather than imported, so this is
    /// an answer key: where each part's main stack starts and how far down it may grow, where the
    /// link lays the statics and how far the window reaches, and the heap an image with
    /// a kilobyte of statics gets. Every band keeps clear of the fault record, the allocator's seed
    /// words and the archive's worker stacks at `0x2000_2000..0x2000_2C00`, and stays in the part's
    /// RAM: 128 KiB on the nRF52833, 16 KiB on the nRF51822.
    #[cfg(feature = "linked")]
    #[test]
    fn each_nordic_part_lays_its_stack_statics_and_heap_in_its_own_ram() {
        let rows = [
            ("nrf52833", 0x2002_0000u32, 0x2000_4C00u32, 0x2000_2C00u32, (0x2000_4C00u32, 0x1_B400u32), (0x2000_50A0u32, 0x2002_0000u32)),
            ("microbit", 0x2000_4000, 0x2000_4000, 0x2000_2C00, (0x2000_0200, 0x1E00), (0x2000_06A0, 0x2000_2000)),
        ];
        for (target, ram_end, sp, floor, window, heap) in rows {
            let Ok(LinkedPart::Nordic(ram)) = linked_part(target) else {
                panic!("{target} has a Nordic row")
            };
            assert_eq!((ram.initial_sp, ram.stack_floor), (sp, floor), "{target}: the main stack");
            assert_eq!(LinkedPart::Nordic(ram).statics_window(), window, "{target}: the statics window");
            let got = nordic_heap(ram, window.0 + 1_180);
            assert_eq!((got.base, got.end), heap, "{target}: the heap above a kilobyte of statics");
            assert!(sp <= ram_end && ram.heap_end <= ram_end, "{target}: inside its RAM");
            let (workers_base, workers_top) = (0x2000_2000, 0x2000_2C00);
            assert_eq!(floor, workers_top, "{target}: the main stack sits on the worker stacks");
            let statics = window.0..window.0 + window.1;
            for (name, band) in [("the stack", floor..sp), ("the worker stacks", workers_base..workers_top), ("the seed words", 0x2000_0000..0x2000_0200)] {
                assert!(band.end <= statics.start || statics.end <= band.start, "{target}: the statics and the heap clear {name}");
            }
        }
        assert!(nordic_heap(NRF52833_RAM, 0x2000_4C00 + 4_096).bytes() > 106_000);
        assert!(nordic_heap(NRF51822_RAM, 0x2000_0200 + 1_180).bytes() > 6_400);
    }

    #[cfg(feature = "linked")]
    #[test]
    fn worker_stack_size_changes_at_the_two_ram_boundaries() {
        use worker_stacks::{MAX_THREADS, WorkerStacks, VIRT_SCHEDULER, VIRT_WORKERS};
        assert_eq!(MAX_THREADS, 4);
        for (ram, bytes) in [(32767, 1024), (32768, 4096), (262143, 4096), (262144, 16384)] {
            let stacks = WorkerStacks::new(8192, ram);
            assert_eq!((stacks.bytes, stacks.end()), (bytes, 8192 + 3 * bytes));
        }
        assert_eq!(VIRT_WORKERS.bytes, 16384);
        assert!(VIRT_WORKERS.base >= VIRT_SCHEDULER + 4096);
        assert!(VIRT_WORKERS.end() <= 0x8050_0000);
    }

    #[cfg(feature = "linked")]
    #[test]
    fn only_a_live_thread_start_expands_the_worker_band() {
        use lamella_elf::{Binding, Machine, Relocation, Symbol, SymbolSection, SymbolType};
        let start = Symbol {
            name: "lamella_thread_start",
            value: 0,
            size: 0,
            binding: Binding::Global,
            kind: SymbolType::NoType,
            section: SymbolSection::Undefined,
        };
        let call = Relocation { symbol: 0, offset: 0, kind: lamella_elf::arm::R_ARM_THM_CALL, addend: 0 };
        let program = |calls: &[Relocation]| {
            let bytes = lamella_elf::write_relocatable_object(Machine::Arm, &[0; 4], &[start], calls);
            lamella_elf::read_object(&bytes).unwrap()
        };
        let idle = [program(&[])];
        let threaded = [program(&[call])];
        for (target, bytes, base, main) in [
            ("microbit", 1024, 0x2000_0200, 5120),
            ("nrf52833", 4096, 0x2000_7000, 8192),
            ("stm32h747-cm7", 4096, 0x2000_5000, 16384),
            ("stm32f746", 16384, 0x2000_E000, 16384),
            ("stm32f769", 16384, 0x2000_E000, 16384),
            ("stm32u585", 16384, 0x2000_E000, 16384),
            ("stm32u5a5", 16384, 0x2000_E000, 16384),
            ("rp2350", 16384, 0x2001_0000, 65536),
        ] {
            let part = linked_part(target).unwrap();
            assert_eq!(part.for_program(&idle).statics_window(), part.statics_window(), "{target}");
            let live = part.for_program(&threaded);
            let workers = live.workers();
            assert_eq!((workers.bytes, live.statics_window().0), (bytes, base), "{target}");
            match live {
                LinkedPart::Nordic(ram) => {
                    assert_eq!(ram.stack_floor, workers.end());
                    assert_eq!(ram.initial_sp - ram.stack_floor, main);
                    assert!(ram.heap_end <= workers.base || ram.statics_base >= ram.initial_sp);
                }
                LinkedPart::Stm32(ram) => {
                    assert_eq!(ram.ram_top - ram.stack_floor(), main);
                    assert_eq!(ram.statics_base, workers.end());
                    assert_eq!(base + live.statics_window().1, ram.stack_floor());
                }
                LinkedPart::Rp2350 => {
                    assert_eq!(RP2350_LINKED_SP_TOP - RP2350_STACK_FLOOR, main);
                    assert!(base >= workers.end());
                }
            }
        }
    }

    /// THE HEAP A LINKED NORDIC IMAGE CHOSE READS BACK FROM THE IMAGE, from the two words the startup
    /// keeps before the text, and the startup seeds the collector's cursor words from exactly those
    /// two -- so a host that prints the heap prints what the board will use. The longest startup, with
    /// a board's hook and the console ring's calls, keeps them in the same place. A flat image seeds
    /// no heap and reads back none, and so does an image read for the wrong part.
    #[cfg(feature = "linked")]
    #[test]
    fn a_linked_nordic_image_says_which_heap_its_startup_seeds() {
        let text = [0xAAu8; 8];
        for (target, ram) in [("nrf52833", NRF52833_RAM), ("microbit", NRF51822_RAM)] {
            let statics_end = ram.statics_base + 1_180;
            let ring = console_hooks(0x0000_1000, ram.statics_base);
            for (case, board_init, console) in [("", None, None), (" with a hook and a ring", Some(0x0000_0201), Some(ring))] {
                let image = nordic_linked_image(ram, 4, &text, Some(statics_end), board_init, console);
                let heap = linked_heap(&image, target).expect("a linked image names its heap");
                assert_eq!(heap, nordic_heap(ram, statics_end), "{target}{case}: the heap the plan gives");
                let word = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
                assert_eq!((word(0xF8), word(0xFC)), (heap.base, heap.end), "{target}{case}: the two words before the text");
                assert_eq!(&image[0x100..0x108], &text, "{target}{case}: and the text follows them");
                let other = if target == "microbit" { "nrf52833" } else { "microbit" };
                assert_eq!(linked_heap(&image, other), None, "{target}{case}: read as the other part, it names none");
            }
            let flat = cortex_m_boot_image(target, &text, 1).expect("the flat image builds");
            assert_eq!(linked_heap(&flat, target), None, "{target}: a flat image seeds no heap");
        }
    }

    /// A LINKED STARTUP CALLS THE BOARD'S STARTUP HOOK ONLY WHEN THE LINK KEPT ONE, AFTER THE CLEAR
    /// AND BEFORE THE ENTRY, on both parts. With no hook it makes the one call it always made, and on
    /// the RP2350 the boot magic is stamped before the hook runs.
    #[cfg(feature = "linked")]
    #[test]
    fn a_linked_startup_calls_the_board_hook_after_the_clear_and_before_the_entry() {
        let half = |image: &[u8], at: usize| u16::from_le_bytes([image[at], image[at + 1]]);
        let word = |image: &[u8], at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
        let walk = |image: &[u8], start: usize| {
            let (mut loads, mut calls, mut clear) = (Vec::new(), Vec::new(), None);
            let mut at = start;
            while half(image, at) != 0xE7FE {
                let op = half(image, at);
                if op & 0xF800 == 0x4800 {
                    let literal = ((at + 4) & !3) + usize::from(op & 0xFF) * 4;
                    loads.push((at, word(image, literal)));
                }
                if op == 0x4291 {
                    clear.get_or_insert(at);
                }
                if op == 0x4780 {
                    let &(load_at, target) = loads.last().expect("a call loads its target first");
                    assert_eq!(load_at, at - 2, "the target is loaded just before the call");
                    assert_eq!(half(image, load_at) & 0x0700, 0, "into r0, which the call takes");
                    calls.push((at, target));
                }
                at += 2;
            }
            (loads, calls, clear.expect("the startup clears RAM"))
        };
        let targets = |calls: &[(usize, u32)]| calls.iter().map(|&(_, target)| target).collect::<Vec<_>>();
        let text = [0xAAu8; 8];
        const RP2350_STUB: usize = 16 * 4 + 5 * 4;
        let rp2350 = |hook| rp2350_linked_image(4, &text, 0x2000_2468, hook, None, None);
        let nordic = |hook| nordic_linked_image(NRF51822_RAM, 4, &text, Some(0x2000_1000), hook, None);
        for (part, plain, hooked, start, entry, hook) in [
            ("rp2350", rp2350(None), rp2350(Some(0x1000_0201)), RP2350_STUB, 0x1000_0105, 0x1000_0201),
            (
                "nordic",
                nordic(None),
                nordic(Some(0x0000_0201)),
                NORDIC_STUB_BASE as usize,
                (NORDIC_TEXT_BASE + 4) | 1,
                0x0000_0201,
            ),
        ] {
            let (_, calls, _) = walk(&plain, start);
            assert_eq!(targets(&calls), [entry], "{part}: with no hook the startup calls the entry alone");
            let (_, calls, clear) = walk(&hooked, start);
            assert_eq!(targets(&calls), [hook, entry], "{part}: the hook, then the entry");
            assert!(clear < calls[0].0, "{part}: the hook runs after the clear");
        }
        let (loads, calls, _) = walk(&rp2350(Some(0x1000_0201)), RP2350_STUB);
        let (stamp, _) = *loads
            .iter()
            .find(|&&(_, value)| value == RP2350_BOOT_MAGIC)
            .expect("the RP2350 startup stamps the boot magic");
        assert!(stamp < calls[0].0, "the boot magic is stamped before the hook runs");
    }

    /// One instruction of a startup, decoded for the console-ring tests: the forms those startups use.
    #[cfg(feature = "linked")]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum StartupOp {
        /// `ldr rt, [pc, #imm]`, with the literal it loads.
        Load { rt: u8, value: u32 },
        /// `blx rm`, with the address the last literal load into `rm` gave it.
        Call { target: u32 },
        /// `bx rm`, with the address the last literal load into `rm` gave it; it ends the walk.
        Jump { target: u32 },
        /// `movs rd, #imm`.
        MovImm { rd: u8, imm: u8 },
        /// `ldr rt, [rn, #offset]`.
        LoadWord { rt: u8, rn: u8, offset: u16 },
        /// `str rt, [rn, #offset]`.
        Store { rt: u8, rn: u8, offset: u16 },
        /// `dmb sy`.
        Barrier,
        /// `b .`, which ends the walk.
        Park,
        /// Anything else.
        Other(u16),
    }

    /// Decodes `image` from `at` to the first `b .` or `bx`, inclusive.
    #[cfg(feature = "linked")]
    fn decode_startup(image: &[u8], at: usize) -> Vec<StartupOp> {
        let half = |at: usize| u16::from_le_bytes([image[at], image[at + 1]]);
        let word = |at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
        let (mut ops, mut loaded, mut at) = (Vec::new(), [0u32; 16], at);
        loop {
            let op = half(at);
            let decoded = if op & 0xF800 == 0x4800 {
                let value = word(((at + 4) & !3) + usize::from(op & 0xFF) * 4);
                let rt = ((op >> 8) & 7) as u8;
                loaded[usize::from(rt)] = value;
                StartupOp::Load { rt, value }
            } else if op & 0xFF87 == 0x4780 {
                StartupOp::Call { target: loaded[usize::from((op >> 3) & 0xF)] }
            } else if op & 0xFF87 == 0x4700 {
                StartupOp::Jump { target: loaded[usize::from((op >> 3) & 0xF)] }
            } else if op & 0xF800 == 0x2000 {
                StartupOp::MovImm { rd: ((op >> 8) & 7) as u8, imm: (op & 0xFF) as u8 }
            } else if op & 0xF000 == 0x6000 {
                let (rt, rn, offset) = ((op & 7) as u8, ((op >> 3) & 7) as u8, ((op >> 6) & 0x1F) * 4);
                if op & 0x0800 == 0 {
                    StartupOp::Store { rt, rn, offset }
                } else {
                    StartupOp::LoadWord { rt, rn, offset }
                }
            } else if op == 0xF3BF && half(at + 2) == 0x8F5F {
                at += 2;
                StartupOp::Barrier
            } else if op == 0xE7FE {
                StartupOp::Park
            } else {
                StartupOp::Other(op)
            };
            ops.push(decoded);
            at += 2;
            if matches!(decoded, StartupOp::Park | StartupOp::Jump { .. }) {
                return ops;
            }
        }
    }

    /// The calls of a decoded startup, in order.
    #[cfg(feature = "linked")]
    fn startup_calls(ops: &[StartupOp]) -> Vec<u32> {
        ops.iter()
            .filter_map(|op| match op {
                StartupOp::Call { target } => Some(*target),
                _ => None,
            })
            .collect()
    }

    /// The console hooks the console-ring tests link against: arm, finish, the ring and the in-flight
    /// exception word at made-up addresses on `part`.
    #[cfg(feature = "linked")]
    fn console_hooks(code: u32, ram: u32) -> ConsoleHooks {
        ConsoleHooks {
            arm: code + 0x201,
            finish: code + 0x301,
            ring: ram + 0x800,
            exception_word: Some(ram),
            }
    }

    /// What a fault handler ends with when the image keeps a console ring: the exit code 2, a barrier,
    /// then the aborted magic, stored into the ring at `ring`, and the park.
    #[cfg(feature = "linked")]
    fn fault_ring_end(ring: u32) -> [StartupOp; 7] {
        [
            StartupOp::Load { rt: 1, value: ring },
            StartupOp::MovImm { rd: 0, imm: 2 },
            StartupOp::Store { rt: 0, rn: 1, offset: 12 },
            StartupOp::Barrier,
            StartupOp::Load { rt: 0, value: lamella_console_ring::ABORTED },
            StartupOp::Store { rt: 0, rn: 1, offset: 0 },
            StartupOp::Park,
        ]
    }

    /// A NORDIC STARTUP WITH A CONSOLE RING ARMS IT AFTER THE CLEAR AND BEFORE THE BOARD's HOOK, AND
    /// ENDS IT ONCE THE ENTRY RETURNS: the finish hook takes the entry's result in R0 and the
    /// in-flight exception word's value in R1, so an exception nothing caught reads as aborted. A
    /// `void` entry hands it 0. And a fault ends the ring as aborted with code 2.
    #[cfg(feature = "linked")]
    #[test]
    fn a_nordic_startup_with_a_console_ring_arms_it_first_and_ends_it_after_the_entry() {
        let text = [0xAAu8; 8];
        let entry = (NORDIC_TEXT_BASE + 4) | 1;
        let console = console_hooks(0x0000_1000, 0x2000_1000);
        let image = nordic_linked_image(NRF51822_RAM, 4, &text, Some(0x2000_1900), Some(0x0000_0201), Some(console));
        let ops = decode_startup(&image, NORDIC_STUB_BASE as usize);
        assert_eq!(
            startup_calls(&ops),
            [console.arm, 0x0000_0201, entry, console.finish],
            "the arm hook, the board's hook, the entry, then the finish hook"
        );
        let clear = ops
            .iter()
            .position(|op| *op == StartupOp::Other(0x4291))
            .expect("the startup clears RAM");
        let arm = ops.iter().position(|op| *op == StartupOp::Call { target: console.arm }).unwrap();
        assert!(clear < arm, "the ring is armed after the clear, which would unarm it");
        let after_entry = ops.iter().position(|op| *op == StartupOp::Call { target: entry }).unwrap() + 1;
        assert_eq!(
            ops[after_entry..],
            [
                StartupOp::Load { rt: 1, value: 0x2000_1000 },
                StartupOp::LoadWord { rt: 1, rn: 1, offset: 0 },
                StartupOp::Load { rt: 2, value: console.finish },
                StartupOp::Call { target: console.finish },
                StartupOp::Park,
            ],
            "R0 is the entry's result, R1 the in-flight exception word's value, then the park"
        );
        let fault = (u32::from_le_bytes(image[12..16].try_into().unwrap()) & !1) as usize;
        let handler = decode_startup(&image, fault);
        assert_eq!(handler[handler.len() - 7..], fault_ring_end(console.ring), "a fault ends the ring");

        let without_exception = ConsoleHooks { exception_word: None, ..console_hooks(0x0000_1000, 0x2000_1000) };
        let image = nordic_linked_image(NRF51822_RAM, 4, &text, Some(0x2000_1900), None, Some(without_exception));
        let ops = decode_startup(&image, NORDIC_STUB_BASE as usize);
        let after_entry = ops.iter().position(|op| *op == StartupOp::Call { target: entry }).unwrap() + 1;
        assert_eq!(
            ops[after_entry],
            StartupOp::MovImm { rd: 1, imm: 0 },
            "the process status stays in R0 when the link has no exception word"
        );
    }

    /// AN RP2350 STARTUP WITH A CONSOLE RING ARMS IT BEFORE THE BOARD's HOOK AND HANDS ITS ENDING TO A
    /// TAIL laid on the first word after the text and the copy routine: the tail ends the ring, stamps
    /// the mailbox with the code the ring recorded, and parks, and the fault vectors reach the tail's
    /// fault handler, which records the fault and ends the ring as aborted. The startup fits its
    /// fixed space with a board's hook and a data run beside the ring.
    #[cfg(feature = "linked")]
    #[test]
    fn an_rp2350_startup_with_a_console_ring_hands_its_ending_to_a_tail_after_the_text() {
        const RP2350_STUB: usize = 16 * 4 + 5 * 4;
        let text = [0xAAu8; 10];
        let run = DataRun {
            load: RP2350_CODE_BASE + 4,
            start: 0x2001_2340,
            end: 0x2001_2354,
        };
        let console = console_hooks(RP2350_CODE_BASE, 0x2001_0000);
        let image = rp2350_linked_image(4, &text, 0x2001_2340, Some(0x1000_0201), Some(run), Some(console));
        let copy = RP2350_CODE_BASE + 12;
        let tail = (copy + rp2350_data_copy_routine(run).len() as u32).next_multiple_of(4);
        let entry = (RP2350_CODE_BASE + 4) | 1;
        let ops = decode_startup(&image, RP2350_STUB);
        assert_eq!(
            startup_calls(&ops),
            [copy | 1, console.arm, 0x1000_0201, entry],
            "the copy, the arm hook, the board's hook, then the entry"
        );
        assert_eq!(ops.last(), Some(&StartupOp::Jump { target: tail | 1 }), "then the jump to the tail");

        let at = |address: u32| (address - RP2350_CODE_REGION) as usize;
        let ending = decode_startup(&image, at(tail));
        assert_eq!(
            ending,
            [
                StartupOp::Load { rt: 1, value: 0x2001_0000 },
                StartupOp::LoadWord { rt: 1, rn: 1, offset: 0 },
                StartupOp::Load { rt: 2, value: console.finish },
                StartupOp::Call { target: console.finish },
                StartupOp::Load { rt: 1, value: RP2350_RESULT_ADDR + 4 },
                StartupOp::Store { rt: 0, rn: 1, offset: 0 },
                StartupOp::Load { rt: 0, value: RP2350_DONE_MAGIC },
                StartupOp::Load { rt: 1, value: RP2350_RESULT_ADDR },
                StartupOp::Store { rt: 0, rn: 1, offset: 0 },
                StartupOp::Park,
            ],
            "the tail ends the ring, then stamps the code it recorded and the done magic, then parks"
        );

        let fault_vector = u32::from_le_bytes(image[12..16].try_into().unwrap()) & !1;
        let jump = decode_startup(&image, at(fault_vector));
        let StartupOp::Jump { target: fault_tail } = jump[jump.len() - 1] else {
            panic!("the startup's fault entry jumps to the tail's handler: {jump:?}")
        };
        assert_eq!(jump.len(), 2, "with nothing between the vector and the jump: {jump:?}");
        assert!(fault_tail > tail, "the fault handler is in the tail");
        let handler = decode_startup(&image, at(fault_tail & !1));
        assert_eq!(
            handler[..15],
            [
                StartupOp::Load { rt: 1, value: NORDIC_FAULT_RECORD },
                StartupOp::Other(0xF3EF),
                StartupOp::Other(0x820A),
                StartupOp::Other(0x466B),
                StartupOp::Other(0x4293),
                StartupOp::Other(0xD003),
                StartupOp::Other(0x9806),
                StartupOp::Store { rt: 0, rn: 1, offset: 0 },
                StartupOp::Other(0x9805),
                StartupOp::Store { rt: 0, rn: 1, offset: 4 },
                StartupOp::Load { rt: 2, value: SCB_CFSR },
                StartupOp::LoadWord { rt: 0, rn: 2, offset: 0 },
                StartupOp::Store { rt: 0, rn: 1, offset: 12 },
                StartupOp::Load { rt: 0, value: NORDIC_FAULT_MAGIC },
                StartupOp::Store { rt: 0, rn: 1, offset: 8 },
            ],
            "the handler records the stacked PC and LR where there is a frame, the fault status, then the magic"
        );
        assert_eq!(handler[15..], fault_ring_end(console.ring), "and then ends the ring");
    }

    /// A LINK THAT KEPT NO CONSOLE RING GETS THE STARTUP IT ALWAYS GOT, BYTE FOR BYTE, on every linked
    /// part and on the flat Nordic path that shares the fault handler.
    #[cfg(feature = "linked")]
    #[test]
    fn without_a_console_ring_every_startup_is_the_bytes_it_always_was() {
        let fnv1a64 = |bytes: &[u8]| {
            bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, &byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
            })
        };
        let text8 = [0xAAu8; 8];
        let text10 = [0xAAu8; 10];
        let run = DataRun {
            load: RP2350_CODE_BASE + 4,
            start: 0x2001_2340,
            end: 0x2001_2354,
        };
        for (name, image, expected) in [
            (
                "rp2350, no board",
                rp2350_linked_image(4, &text8, 0x2000_2468, None, None, None),
                (308, 0x4743_0728_5fd1_d470),
            ),
            (
                "rp2350, a board's hook and a data run",
                rp2350_linked_image(4, &text10, 0x2001_2340, Some(0x1000_0201), Some(run), None),
                (352, 0x2ce4_a8fe_abf2_3392),
            ),
            (
                "nordic, no board",
                nordic_linked_image(NRF51822_RAM, 4, &text8, Some(0x2000_1000), None, None),
                (264, 0xfeb9_0918_a9ee_2b87),
            ),
            (
                "nordic, a board's hook",
                nordic_linked_image(NRF51822_RAM, 4, &text8, Some(0x2000_1000), Some(0x0000_0201), None),
                (264, 0x69bc_dcc9_3b29_fe0d),
            ),
            ("nordic, flat", nordic_flat_image(0x2000_4000, &text8, 16), (264, 0x0e66_396f_920b_bf4c)),
        ] {
            assert_eq!((image.len(), fnv1a64(&image)), expected, "{name}");
        }
    }

    /// The console ring's hooks are found in the link only when it kept all three, the ring at the
    /// address the link laid it in RAM, and the in-flight exception word beside them when the link
    /// laid one.
    #[cfg(feature = "linked")]
    #[test]
    fn a_links_console_hooks_are_found_only_when_it_kept_the_ring_and_both_hooks() {
        let text_base = RP2350_CODE_BASE;
        let ram = |address: u32| address.wrapping_sub(text_base);
        let link = |symbols: &[(&str, u32)]| lamella_linker::LinkedImage {
            text: Vec::new(),
            entry_offset: 0,
            symbols: symbols.iter().map(|&(name, offset)| (String::from(name), offset)).collect(),
            debug_sections: Vec::new(),
        };
        let full = link(&[
            (CONSOLE_ARM_SYMBOL, 0x40),
            (CONSOLE_FINISH_SYMBOL, 0x80),
            (lamella_console_ring::SYMBOL, ram(0x2001_5000)),
            (lamella_elf::EH_TAG_SYMBOL, ram(0x2001_0000)),
        ]);
        assert_eq!(
            linked_console(&full, text_base),
            Some(ConsoleHooks {
                arm: (text_base + 0x40) | 1,
                finish: (text_base + 0x80) | 1,
                ring: 0x2001_5000,
                exception_word: Some(0x2001_0000),
            })
        );
        let no_word = link(&[
            (CONSOLE_ARM_SYMBOL, 0x40),
            (CONSOLE_FINISH_SYMBOL, 0x80),
            (lamella_console_ring::SYMBOL, ram(0x2001_5000)),
        ]);
        assert_eq!(linked_console(&no_word, text_base).map(|hooks| hooks.exception_word), Some(None));
        let no_ring = link(&[(CONSOLE_ARM_SYMBOL, 0x40), (CONSOLE_FINISH_SYMBOL, 0x80)]);
        assert_eq!(linked_console(&no_ring, text_base), None, "no ring, no console");
    }

    /// A program whose link kept the network's run function is entered through it: the entry becomes a
    /// jump to the function, on a word after the text, with the program's own entry in R0 and the
    /// network's memory in R1 and R2. The jump keeps the return address, so the function returns to the
    /// startup. A link without the function has no such entry.
    ///
    /// **A program that can speak TLS is entered through the function that starts the TLS engine too**, with
    /// the memory that the engine's state and its stack need besides. Its link kept both functions, because
    /// the one that a session refers to calls into the network's, so the TLS one has to win.
    #[cfg(feature = "linked")]
    #[test]
    fn the_entry_goes_through_the_run_function_that_the_link_kept() {
        let text = [0xAAu8; 14];
        let link = |symbols: &[(&str, u32)]| lamella_linker::LinkedImage {
            text: text.to_vec(),
            entry_offset: 4,
            symbols: symbols.iter().map(|&(name, offset)| (String::from(name), offset)).collect(),
            debug_sections: Vec::new(),
        };
        let part = LinkedPart::Rp2350;
        let entry = (LINKED_ENTRY_SYMBOL, 4);
        assert_eq!(network_run(part, &link(&[entry])).expect("builds"), None);

        let network = ("lamella_run_with_network", 8);
        let tls = ("lamella_run_with_tls", 12);
        for (symbols, run, bytes) in [
            (vec![entry, network], 8, 64 * 1024),
            (vec![entry, network, tls], 12, 192 * 1024),
            (vec![entry, tls, network], 12, 192 * 1024),
        ] {
            let mut linked = link(&symbols);
            let found = network_run(part, &linked).expect("builds").expect("the program uses the network");
            let function = (RP2350_CODE_BASE + run) | 1;
            assert_eq!(found, NetworkRun { function, memory: RP2350_STATICS_BASE, bytes }, "{symbols:?}");
            install_network_run(&mut linked, RP2350_CODE_BASE, found);
            assert_eq!(linked.entry_offset, 16, "on the first word after the text");
            assert_eq!(linked.text[..14], text);
            assert_eq!(
                decode_startup(&linked.text, 16),
                [
                    StartupOp::Load { rt: 0, value: (RP2350_CODE_BASE + 4) | 1 },
                    StartupOp::Load { rt: 1, value: RP2350_STATICS_BASE },
                    StartupOp::Load { rt: 2, value: bytes },
                    StartupOp::Load { rt: 3, value: function },
                    StartupOp::Jump { target: function },
                ]
            );
        }
    }

    /// The network's memory lies above everything the link laid in RAM, on 16 bytes, and the heap above it. A link
    /// without the network's run function has none, so its heap starts where it always did. A part that has no room
    /// for it is refused before an image is built.
    #[cfg(feature = "linked")]
    #[test]
    fn the_networks_memory_lies_between_the_statics_and_the_heap_and_only_where_there_is_room() {
        let memory_of = |part: LinkedPart, symbols: &[(&str, u32)]| {
            let linked = lamella_linker::LinkedImage {
                text: vec![0; 16],
                entry_offset: 0,
                symbols: symbols
                    .iter()
                    .map(|&(name, at)| (String::from(name), at.wrapping_sub(part.text_base())))
                    .collect(),
                debug_sections: Vec::new(),
            };
            network_run(part, &linked).map(|run| run.map(|run| run.memory)).map_err(|error| match error {
                BuildError::NetworkMemory { needed, room } => (needed, room),
                other => panic!("{other}"),
            })
        };
        let part = LinkedPart::Rp2350;
        let run = (NETWORK_RUN_SYMBOL, RP2350_CODE_BASE + 8);
        let statics_end = (lamella_elf::STATICS_END_SYMBOL, RP2350_STATICS_BASE + 0x104);
        assert_eq!(memory_of(part, &[statics_end]), Ok(None), "no network");
        assert_eq!(memory_of(part, &[run, statics_end]), Ok(Some(RP2350_STATICS_BASE + 0x110)), "above the statics");
        assert_eq!(memory_of(part, &[run]), Ok(Some(RP2350_STATICS_BASE)), "no statics at all");
        let data = [
            (lamella_elf::DATA_LOAD_SYMBOL, RP2350_CODE_BASE + 0x40),
            (lamella_elf::DATA_START_SYMBOL, RP2350_STATICS_BASE + 0x104),
            (lamella_elf::DATA_END_SYMBOL, RP2350_STATICS_BASE + 0x1F4),
        ];
        let with_data: Vec<(&str, u32)> = [run, statics_end].into_iter().chain(data).collect();
        assert_eq!(
            memory_of(part, &with_data),
            Ok(Some(RP2350_STATICS_BASE + 0x200)),
            "above the initialized data, which lies above the statics"
        );

        let last = RP2350_STACK_FLOOR - NETWORK_MEMORY_BYTES;
        let full = |end: u32| memory_of(part, &[run, (lamella_elf::STATICS_END_SYMBOL, end)]);
        assert_eq!(full(last), Ok(Some(last)), "the last place that has room");
        assert_eq!(full(last + 4), Err((NETWORK_MEMORY_BYTES, NETWORK_MEMORY_BYTES - 16)), "one word further");
        for &(target, ram) in NORDIC_LINKED_PARTS {
            let room = ram.heap_end - ram.statics_base;
            let want = match room < NETWORK_MEMORY_BYTES {
                true => Err((NETWORK_MEMORY_BYTES, room)),
                false => Ok(Some(ram.statics_base)),
            };
            assert_eq!(memory_of(LinkedPart::Nordic(ram), &[(NETWORK_RUN_SYMBOL, 0x200)]), want, "{target}");
        }
    }

    /// The linked tier names its parts once: `rp2350` builds wide Thumb-2 at `0x1000_0100`, a Nordic
    /// part narrow at its own base, and a target with no row is refused before anything is built.
    #[cfg(feature = "linked")]
    #[test]
    fn the_linked_tier_knows_the_rp2350_and_refuses_a_part_it_has_no_row_for() {
        let rp2350 = linked_part("rp2350").expect("the RP2350 has a row");
        assert!(rp2350.wide());
        assert_eq!((rp2350.text_base(), rp2350.image_base()), (0x1000_0100, 0x1000_0000));
        let microbit = linked_part("microbit").expect("the micro:bit has a row");
        assert!(!microbit.wide());
        assert_eq!(microbit, LinkedPart::Nordic(NRF51822_RAM));
        assert!(matches!(linked_part("rp2040"), Err(BuildError::UnsupportedTarget)));
    }

    /// EACH STM32 ROW LAYS ITS STATICS, ITS HEAP AND ITS STACK IN ITS OWN BAND: the statics from above
    /// the archive's fixed bands, the heap from their end to 16 KiB below the band's top, and the stack
    /// from the top. Each row is narrow, and boots from its flash at `0x0800_0000`.
    #[cfg(feature = "linked")]
    #[test]
    fn each_stm32_row_lays_its_statics_heap_and_stack_in_its_own_band() {
        let rows = [
            ("stm32f746", 0x2005_0000u32),
            ("stm32f769", 0x2008_0000),
            ("stm32u5a5", 0x2027_0000),
            ("stm32u585", 0x200C_0000),
            ("stm32h747-cm7", 0x2002_0000),
        ];
        for (target, top) in rows {
            let part = linked_part(target).expect("an STM32 row");
            let LinkedPart::Stm32(row) = part else { panic!("{target} is an STM32 row") };
            assert!(!part.wide(), "{target}: narrow");
            assert_eq!((part.image_base(), part.text_base()), (0x0800_0000, 0x0800_0100), "{target}: the flash");
            assert_eq!(row.ram_top, top, "{target}: the band's top");
            let (base, capacity) = part.statics_window();
            assert_eq!(base, 0x2000_2C00, "{target}: the statics start above the worker stacks");
            assert_eq!(base + capacity, top - 0x4000, "{target}: and may reach the stack's floor");
            let (heap_base, heap_end) = row.heap(base + 1_180);
            assert_eq!(heap_base, (base + 1_180).next_multiple_of(8), "{target}: the heap starts where the statics end");
            assert_eq!(heap_end, top - 0x4000, "{target}: and ends at the stack's floor");
            assert!(heap_end - heap_base > 90_000, "{target}: the heap is the band's, not a fixed slice of it");
        }
    }

    /// AN STM32 IMAGE BOOTS FROM ITS FLASH: the stack's top and the reset vector into the startup at
    /// `0x0800_0040`, every fault vector into the handler, and the text at `0x0800_0100`. The startup
    /// clears to the statics' end, seeds the heap from there to the stack's floor and calls the entry;
    /// with a board's hook and a console ring it arms the ring, calls the hook, enters, and ends the
    /// ring, and a fault ends the ring too.
    #[cfg(feature = "linked")]
    #[test]
    fn an_stm32_image_boots_from_its_flash_and_seeds_a_heap_to_the_stack_floor() {
        let text = [0xAAu8; 8];
        let word = |image: &[u8], at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
        let entry = (0x0800_0100 + 4) | 1;
        let image = stm32_linked_image(STM32F769, 4, &text, 0x2000_3000, None, None);
        assert_eq!(word(&image, 0), 0x2008_0000, "the stack starts at the band's top");
        assert_eq!(word(&image, 4), 0x0800_0041, "reset enters the startup, in Thumb");
        let handler = word(&image, 8);
        assert!((0x0800_0041..0x0800_0100).contains(&handler) && handler & 1 == 1, "a fault vector {handler:#x}");
        for at in (8..0x40).step_by(4) {
            assert_eq!(word(&image, at), handler, "every fault vector reaches the handler (word {})", at / 4);
        }
        assert_eq!(&image[0x100..0x108], &text, "the text follows at 0x100");
        let ops = decode_startup(&image, 0x40);
        assert_eq!(startup_calls(&ops), [entry], "with no hook and no ring the startup calls the entry alone");
        let loads: Vec<u32> = ops
            .iter()
            .filter_map(|op| match op {
                StartupOp::Load { value, .. } => Some(*value),
                _ => None,
            })
            .collect();
        for (value, what) in [
            (NORDIC_FAULT_RECORD, "the fault record it clears"),
            (NORDIC_HEAP_PTR, "the band it clears from, and the cursor"),
            (0x2000_3000, "the statics' end it clears to, and the heap's base"),
            (0x2007_C000, "the heap's end, the stack's floor"),
        ] {
            assert!(loads.contains(&value), "the startup loads {what}, {value:#x}: {loads:x?}");
        }

        let console = console_hooks(0x0800_1000, 0x2000_2C00);
        let image = stm32_linked_image(STM32F769, 4, &text, 0x2000_3000, Some(0x0800_0201), Some(console));
        let ops = decode_startup(&image, 0x40);
        assert_eq!(
            startup_calls(&ops),
            [console.arm, 0x0800_0201, entry, console.finish],
            "the arm hook, the board's hook, the entry, then the finish hook"
        );
        let fault = (word(&image, 12) & !1) as usize - 0x0800_0000;
        let handler = decode_startup(&image, fault);
        assert_eq!(handler[handler.len() - 7..], fault_ring_end(console.ring), "a fault ends the ring");
    }

    /// AN STM32 IMAGE MOVED FOR QEMU IS THE ROW's IMAGE BUT FOR WHAT THE MOVE NAMES: with only the
    /// stack's top moved, it differs from the row's in the vector table's first word and the heap's
    /// end, and in nothing else. A move the plan has no room for, and a target with no STM32 row, are
    /// refused before anything is built.
    #[cfg(feature = "linked")]
    #[test]
    fn an_stm32_image_moved_for_qemu_differs_only_in_what_the_move_names() {
        let text = [0xAAu8; 8];
        let row = stm32_linked_image(STM32F769, 4, &text, 0x2000_3000, None, None);
        let moved_part = Stm32Part { flash_base: STM32_FLASH_BASE, ram_top: 0x2002_0000, statics_base: STM32_STATICS_BASE };
        let moved = stm32_linked_image(moved_part, 4, &text, 0x2000_3000, None, None);
        assert_eq!(row.len(), moved.len());
        let differing: Vec<usize> = (0..row.len()).step_by(4).filter(|&at| row[at..at + 4] != moved[at..at + 4]).collect();
        assert_eq!(differing.len(), 2, "two words differ: {differing:x?}");
        assert_eq!(differing[0], 0, "the stack's top");
        assert_eq!(
            u32::from_le_bytes(moved[differing[1]..differing[1] + 4].try_into().unwrap()),
            0x2002_0000 - 0x4000,
            "and the heap's end, at the moved stack's floor"
        );
        let refused = |target, top| build_linked_cortex_m_moved(&[], &[], &[], &[], target, 0, top, BuildKind::Release);
        assert!(matches!(refused("stm32f769", 0x2000_4000), Err(BuildError::UnsupportedTarget)), "no room above the bands");
        assert!(matches!(refused("microbit", 0x2002_0000), Err(BuildError::UnsupportedTarget)), "not an STM32 row");
    }

    /// The Python front end and the CIL front end get the SAME boot image, because there is only one
    /// that builds it. Checked on the Nordic shape, whose stack top is spelled out from the parts
    /// rather than imported from the implementation ([`CORTEX_M_TARGETS`]'s two Nordic entries are
    /// the nRF51's 16 KiB and the nRF52833's 128 KiB at `0x2000_0000`), so this is an answer key
    /// rather than a mirror.
    ///
    /// It pins the STARTUP too, because the Python path reaches the exception tag as surely as the
    /// CIL one does: a `raise` writes that word and an `except` reads it. A front end that laid the
    /// table itself and skipped the startup would build a program that runs until its first call.
    #[test]
    fn build_py_lays_the_same_nordic_boot_image_the_cil_path_does() {
        for (target, sp) in [("microbit", 0x2000_4000u32), ("nrf52833", 0x2002_0000)] {
            let image = build_py(&[py_identity()], target).expect("builds");
            assert_eq!(
                &image[0..4],
                &sp.to_le_bytes(),
                "{target}: word 0 is the initial stack pointer"
            );
            // Indexed by WORD, because a vector table is a table of words and every number below
            // is a slot rather than a byte offset.
            let word = |slot: usize| {
                let at = slot * 4;
                u32::from_le_bytes([image[at], image[at + 1], image[at + 2], image[at + 3]])
            };
            // The numbers are spelled out rather than imported, so this is an answer key: reset
            // enters the startup at 0x40, every fault vector reaches the handler above it, and the
            // module begins at 0x100.
            assert_eq!(word(1), 0x41, "{target}: reset enters the startup at 0x40, Thumb bit set");
            let fault = word(2);
            assert_eq!(fault & 1, 1, "{target}: the fault vector sets the Thumb bit");
            assert!(
                (0x40..0x100).contains(&(fault & !1)),
                "{target}: the fault handler lives in the stub region, not in the program"
            );
            for slot in 2..16 {
                assert_eq!(
                    word(slot),
                    fault,
                    "{target}: vector {slot} reaches the handler rather than the module's bytes"
                );
            }
            // The startup's literals, in the order it emits them: the region to clear, then the
            // fault record, the magic, and the entry. The Python path's region is the reserved word.
            // The stub region is words 0x10..0x40 -- bytes 0x40 to 0x100.
            let at = (0x10..0x40)
                .find(|slot| word(*slot) == arm32::STATIC_FIELD_BASE)
                .expect("the startup names the static base");
            assert_eq!(
                word(at + 1),
                arm32::STATIC_FIELD_BASE + 4,
                "{target}: the startup clears the one reserved word the tag lives in"
            );
            assert!(image.len() > 0x100, "{target}: the module follows the stub region");
        }
    }

    /// `build_py` REACHES the Python backend rather than falling through: a `PyIntrinsic` with no
    /// `PySupport` address must report `CallUnsupported` FROM THE LOWERING, not `UnsupportedTarget`.
    /// An unwired entry point never lowers at all, so only a real arm can produce this error --
    /// the same separation `build_routes_ch32v003_to_the_rv32ec_backend` makes with `Parse`.
    ///
    /// It also pins the flat path's limit as a REFUSAL rather than a silent miscompile: the
    /// addresses `PySupport` carries cannot be resolved without a linker, and the backend says so.
    #[test]
    fn build_py_refuses_a_dynamic_op_the_flat_path_cannot_resolve() {
        let dynamic = Function {
            params: vec![MirType::PyValue],
            ret: Some(MirType::PyValue),
            value_types: vec![MirType::PyValue, MirType::PyValue],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![(
                    ValueId(1),
                    Inst::PyIntrinsic {
                        op: lamella_ir::PyOp::Getattr { name: 5 },
                        args: vec![ValueId(0)],
                        cache: 0,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        assert!(matches!(
            build_py(&[dynamic], "microbit"),
            Err(BuildError::LowerArm(arm32::LowerError::CallUnsupported))
        ));
    }

    /// The PUBLIC refusal. `"ch32v003"` is a real target of this crate's OTHER backend, so it is the
    /// case that would actually be tried: a RISC-V chip must not reach an ARM lowering.
    ///
    /// **THIS ASSERTION ALONE CANNOT SAY WHICH MECHANISM REFUSED.** Two stand in the way -- the
    /// up-front guard and [`cortex_m_boot_image`]'s own arm -- and both answer `UnsupportedTarget`,
    /// so deleting the guard leaves this test green. The next one is the control that separates them.
    #[test]
    fn build_py_refuses_a_chip_outside_the_supported_list() {
        assert!(matches!(
            build_py(&[py_identity()], "ch32v003"),
            Err(BuildError::UnsupportedTarget)
        ));
    }

    /// The guard refuses BEFORE lowering, which is the only thing it contributes that the boot-image
    /// arm does not -- and it is invisible to a return value unless the lowering would ALSO fail.
    /// So: an unsupported chip AND a function the lowering cannot compile. Guarded, the answer is
    /// `UnsupportedTarget`; unguarded, lowering runs first and answers `LowerArm(CallUnsupported)`,
    /// reporting a dynamic-op problem about a build whose real problem is the chip.
    ///
    /// The assertion above cannot do this job: it scores both candidates identically, so it stays
    /// green with the guard deleted. A control has to tell the two apart to be evidence about either.
    #[test]
    fn build_py_checks_the_chip_before_it_spends_the_lowering() {
        let dynamic = Function {
            params: vec![MirType::PyValue],
            ret: Some(MirType::PyValue),
            value_types: vec![MirType::PyValue, MirType::PyValue],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![(
                    ValueId(1),
                    Inst::PyIntrinsic {
                        op: lamella_ir::PyOp::Getattr { name: 5 },
                        args: vec![ValueId(0)],
                        cache: 0,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        assert!(
            matches!(
                build_py(&[dynamic], "ch32v003"),
                Err(BuildError::UnsupportedTarget)
            ),
            "the chip is reported, not the dynamic op the lowering would have tripped on"
        );
    }

    /// [`cortex_m_boot_image`]'s own refusal, which the public entry points can never reach because
    /// they filter first. It is tested directly rather than left to inspection: the arm is what keeps
    /// the function TOTAL, and without it an unlisted chip would fall through to the Nordic arm and
    /// silently receive a micro:bit vector table. A single guarded caller hides that; a second caller
    /// does not, and there is one.
    #[test]
    fn the_boot_image_builder_refuses_a_chip_rather_than_defaulting_to_nordic() {
        assert!(matches!(
            cortex_m_boot_image("ch32v003", &[0x70, 0x47], 1),
            Err(BuildError::UnsupportedTarget)
        ));
    }

    /// `build()` REACHES the RV32EC backend for `"ch32v003"`. Malformed CIL landing on `Parse`
    /// rather than `UnsupportedTarget` is what separates "the target string is wired" from "the
    /// string fell through to the catch-all": an unwired target never gets as far as reading the
    /// assembly, so `Parse` can only be reported by an arm that exists.
    #[test]
    #[cfg(feature = "riscv32")]
    fn build_routes_ch32v003_to_the_rv32ec_backend() {
        assert!(matches!(
            build(b"not a managed assembly", "ch32v003", BuildKind::Release),
            Err(BuildError::Parse)
        ));
    }

    /// The reset stub is PREPENDED and sets `sp` before anything opens a frame -- the CH32V003
    /// resets into flash `0x0000_0000` with no hardware SP init, so code placed first would run
    /// managed code on a garbage stack.
    ///
    /// The stack top is spelled out from the CH32V003RM here (2 KB SRAM at `0x2000_0000`) instead
    /// of importing [`CH32V003_SRAM_TOP`]: a test that imports the value it is checking agrees with
    /// the implementation by construction and cannot report a wrong constant.
    #[test]
    #[cfg(feature = "riscv32")]
    fn the_ch32v003_boot_stub_precedes_the_code_and_sets_sp() {
        use lamella_asm_riscv32::{Encoder, Reg};
        let code = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let image = ch32v003_boot_image(&code);

        assert!(image.len() > code.len(), "a stub is prepended to the code");
        assert_eq!(
            &image[image.len() - code.len()..],
            &code,
            "the lowered code follows the stub verbatim, so function 0 is what the stub calls"
        );

        let mut expect = Encoder::new();
        expect.li(Reg::SP, 0x2000_0800u32 as i32);
        let sp_init = expect.finish().expect("li sp assembles").bytes;
        assert_eq!(
            &image[..sp_init.len()],
            &sp_init[..],
            "the image opens by loading the top of the CH32V003's 2 KB SRAM into sp"
        );
    }

    #[test]
    fn startup_runs_cctors_before_main() {
        let f = startup(None, &[5, 7], None, 3, EntryArgument::None, None);
        let callees = |g: &Function| -> Vec<u32> {
            g.blocks[0]
                .insts
                .iter()
                .filter_map(|(_, inst)| match inst {
                    Inst::Call { callee, .. } => Some(*callee),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(callees(&f), vec![5, 7, 3], "each .cctor, then Main");
        assert!(matches!(
            f.blocks[0].terminator,
            Some(Terminator::Return(Some(_)))
        ));
        assert_eq!(
            startup(None, &[], None, 3, EntryArgument::None, None).blocks[0]
                .insts
                .len(),
            1
        );
        assert_eq!(
            callees(&startup(Some(9), &[5, 7], None, 3, EntryArgument::None, None)),
            vec![9, 5, 7, 3],
            "init hook, then .cctors, then Main"
        );
        assert!(lamella_ir::verify(&f).is_ok());
    }

    #[test]
    fn the_startup_enters_main_only_behind_its_class_initializer() {
        let f = startup(None, &[5], Some(cil::TypeInitThunk::Local(8)), 3, EntryArgument::None, None);
        assert!(lamella_ir::verify(&f).is_ok());
        let callees = |block: BlockId| -> Vec<u32> {
            let insts = &f.blocks[block.index()].insts;
            insts.iter().filter_map(|(_, inst)| if let Inst::Call { callee, .. } = inst { Some(*callee) } else { None }).collect()
        };
        assert_eq!(callees(f.entry), [5, 8]);
        let Some(Terminator::Branch { cond, if_true, if_false, .. }) = &f.blocks[f.entry.index()].terminator else {
            panic!("the startup asks whether the initializer threw");
        };
        let asked = f.blocks[f.entry.index()].insts.last().expect("the entry block has instructions");
        assert!(matches!(asked, (value, Inst::StaticLoad { offset: cil::G_EXCEPTION_TAG_OFFSET, .. }) if value == cond));
        assert_eq!(callees(*if_true), [], "Main does not run after an initializer that threw");
        assert_eq!(callees(*if_false), [3]);
        for block in [if_true, if_false] {
            assert!(matches!(f.blocks[block.index()].terminator, Some(Terminator::Return(Some(_)))));
        }
    }

    #[test]
    fn startup_chains_reference_cctors_before_the_programs() {
        let refs = vec![
            alloc::string::String::from("Ldeadbeef.f12"),
            alloc::string::String::from("Ldeadbeef.f31"),
        ];
        let f = startup_with_references(Some(9), &refs, &[5, 7], None, 3, EntryArgument::None, None);
        let order: Vec<alloc::string::String> = f.blocks[0]
            .insts
            .iter()
            .map(|(_, inst)| match inst {
                Inst::Call { callee, .. } => alloc::format!("f{callee}"),
                Inst::PInvoke { import, .. } => alloc::string::String::from(&**import),
                other => panic!("unexpected startup inst {other:?}"),
            })
            .collect();
        assert_eq!(
            order,
            vec!["f9", "Ldeadbeef.f12", "Ldeadbeef.f31", "f5", "f7", "f3"],
            "init hook, reference .cctors, program .cctors, then Main"
        );
        assert!(matches!(
            f.blocks[0].terminator,
            Some(Terminator::Return(Some(v))) if v.0 as usize == f.blocks[0].insts.len() - 1
        ));
        assert!(lamella_ir::verify(&f).is_ok());
    }

    #[test]
    fn startup_gives_the_entry_the_argument_it_declares() {
        let entry_call = |f: &Function| -> Vec<ValueId> {
            match f.blocks[0].insts.last() {
                Some((_, Inst::Call { callee: 3, args })) => args.clone(),
                other => panic!("the startup does not end by calling the entry: {other:?}"),
            }
        };

        let none = startup(None, &[5], None, 3, EntryArgument::None, None);
        assert!(entry_call(&none).is_empty());
        assert_eq!(none.blocks[0].insts.len(), 2);

        let null = startup(None, &[5], None, 3, EntryArgument::Null, None);
        assert_eq!(entry_call(&null), vec![ValueId(2)]);
        assert!(matches!(
            null.blocks[0].insts[1].1,
            Inst::ConstInt {
                ty: MirType::I32,
                value: 0
            }
        ));
        assert!(matches!(
            null.blocks[0].insts[2].1,
            Inst::Convert {
                value: ValueId(1),
                kind: ConvKind::IntToRef
            }
        ));
        assert_eq!(null.value_types[2], MirType::ObjectRef);

        let string = TypeHandle(0x0300_0001);
        let element = cil::ArrayElement {
            component: None,
            handle: lamella_ir::array_handle(string),
            element: Some(string),
            element_size: 4,
            element_kind: ELEMENT_KIND_REFERENCE,
            element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
        };
        let array = startup(None, &[5], None, 3, EntryArgument::Array { element, count: 0 }, None);
        assert_eq!(entry_call(&array), vec![ValueId(2)]);
        assert!(matches!(
            array.blocks[0].insts[1].1,
            Inst::ConstInt {
                ty: MirType::I32,
                value: 0
            }
        ));
        match &array.blocks[0].insts[2].1 {
            Inst::AllocArray {
                handle,
                element,
                length,
                element_size,
                element_kind,
                element_cast_class,
            } => {
                assert_eq!(*handle, lamella_ir::array_handle(string));
                assert_eq!(*element, Some(string));
                assert_eq!(*length, ValueId(1));
                assert_eq!(*element_size, 4);
                assert_eq!(*element_kind, ELEMENT_KIND_REFERENCE);
                assert_eq!(*element_cast_class, crate::resolver::ARRAY_CAST_CLASS_NONE);
            }
            other => panic!("the argument is not a new array: {other:?}"),
        }
        assert_eq!(array.value_types[2], MirType::ObjectRef);

        for f in [&none, &null, &array] {
            assert_eq!(f.value_types.len(), f.blocks[0].insts.len());
            assert!(lamella_ir::verify(f).is_ok());
        }
    }

    /// THE DEFECT, STATED: a second body for one MethodDef row REPLACES the first rather than
    /// colliding, because `funcs` is indexed by rid. The assertion that matters is the middle one
    /// -- the surviving body is the SECOND, which is exactly the silent-overwrite behavior; the
    /// change is that the collision is now recorded instead of leaving no trace at all.
    #[test]
    fn a_second_body_for_one_rid_overwrites_and_is_recorded() {
        let body = |value: i64| Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let mut slots = BodySlots::new(4);
        slots.write(1, body(21));
        slots.write(2, body(7));
        assert!(
            slots.duplicates.is_empty(),
            "distinct rids are not a collision"
        );

        slots.write(1, body(99));
        assert_eq!(slots.duplicates, vec![1], "the second write to rid 1 is recorded");
        assert!(
            matches!(
                slots.funcs[1].blocks[0].insts[0].1,
                Inst::ConstInt { value: 99, .. }
            ),
            "the second body still wins; only its silence is gone"
        );
        assert!(
            matches!(
                slots.funcs[2].blocks[0].insts[0].1,
                Inst::ConstInt { value: 7, .. }
            ),
            "an untouched slot is unaffected"
        );
    }

    /// The recorded collision becomes a refusal, and it names the row. A build that tolerated it
    /// would ship an image built around whichever body won, with no diagnostic anywhere.
    #[test]
    fn a_recorded_duplicate_refuses_the_build() {
        assert!(refuse_duplicate_bodies(&[]).is_ok());
        assert!(matches!(
            refuse_duplicate_bodies(&[7, 9]),
            Err(BuildError::DuplicateMethodBody { rid: 7, total: 2 })
        ));
    }



    #[test]
    fn the_clock_seam_is_a_call_to_the_archive_and_not_a_constant() {
        let body = clock_seam_body(Some("MonotonicMilliseconds"), &[])
            .expect("the seam is synthesized");
        assert_eq!(body.ret, Some(MirType::I64), "the managed member returns `long`");
        assert!(body.params.is_empty(), "and takes no arguments");
        match &body.blocks[0].insts[..] {
            [(_, Inst::PInvoke { import, args })] => {
                assert_eq!(&import[..], "lamella_clock_now_ms");
                assert!(args.is_empty());
            }
            other => panic!("expected one call and nothing else, got {other:?}"),
        }
    }

    #[test]
    fn no_other_clock_member_is_synthesized() {
        for name in ["SetTicks", "IsSet", "NowTicks", "SourceCode"] {
            assert!(
                clock_seam_body(Some(name), &[]).is_none(),
                "{name} is managed, not a seam"
            );
        }
        assert!(clock_seam_body(Some("MonotonicMilliseconds"), &[SigType::I8]).is_none());
    }

    /// `Environment.TickCount` reads the clock's counter and keeps its low 32 bits, as .NET's wraps.
    ///
    /// The same entry point the managed clock's monotonic seam calls, so the getter and every
    /// duration measured through `Lamella.Runtime.Clock` read one counter; then a truncation, which
    /// is the wrap .NET specifies and the interpreter's answer (`now_millis() as i32`). The type's
    /// other built seam is `ProcessorCount`, which answers 1 as the interpreter does;
    /// `GetEnvironmentVariable` keeps its intended default.
    #[test]
    fn tick_count_is_the_clock_counter_s_low_32_bits() {
        let body = environment_seam_body(Some("get_TickCount"), &[]).expect("the getter is synthesized");
        assert_eq!(body.ret, Some(MirType::I32), "TickCount is an `int`");
        assert!(body.params.is_empty(), "and the getter is static, taking nothing");
        match &body.blocks[0].insts[..] {
            [(now, Inst::PInvoke { import, args }), (ticks, Inst::Truncate { value })] => {
                assert_eq!(&import[..], "lamella_clock_now_ms");
                assert!(args.is_empty());
                assert_eq!(body.value_types[now.index()], MirType::I64, "the counter is 64-bit");
                assert_eq!(value, now, "the truncation takes the counter");
                assert_eq!(
                    body.blocks[0].terminator,
                    Some(Terminator::Return(Some(*ticks))),
                    "and its low 32 bits are the answer"
                );
            }
            other => panic!("expected the clock call and a truncation, got {other:?}"),
        }
        assert!(lamella_ir::verify(&body).is_ok(), "{:?}", lamella_ir::verify(&body));
        let calls_the_clock = |object: &[u8]| {
            lamella_elf::read_object(object)
                .expect("the object parses back")
                .symbols
                .iter()
                .any(|s| s.name == "lamella_clock_now_ms" && !s.defined)
        };
        #[cfg(feature = "arm32")]
        assert!(calls_the_clock(
            &crate::arm32::lower_object(&[body.clone()], &["tick_count"], &[]).expect("ARM lowers it")
        ));
        #[cfg(feature = "riscv32")]
        assert!(calls_the_clock(
            &crate::riscv32::lower_object(&[body.clone()], &["tick_count"], &[], &[]).expect("RISC-V lowers it")
        ));
        let _ = calls_the_clock;
        for (name, params) in [
            ("get_TickCount", &[SigType::I4][..]),
            ("get_ProcessorCount", &[SigType::I4][..]),
            ("GetEnvironmentVariable", &[SigType::String][..]),
        ] {
            assert!(environment_seam_body(Some(name), params).is_none(), "{name}{params:?} is not this seam");
        }
        let count = environment_seam_body(Some("get_ProcessorCount"), &[]).expect("ProcessorCount is built");
        assert_eq!(count.ret, Some(MirType::I32), "ProcessorCount is an `int`");
        assert!(count.params.is_empty(), "and its getter is static, taking nothing");
        match &count.blocks[0].insts[..] {
            [(one, Inst::ConstInt { ty: MirType::I32, value: 1 })] => assert_eq!(
                count.blocks[0].terminator,
                Some(Terminator::Return(Some(*one))),
                "one core, as the interpreter answers"
            ),
            other => panic!("expected the constant 1, got {other:?}"),
        }
        assert!(lamella_ir::verify(&count).is_ok(), "{:?}", lamella_ir::verify(&count));
    }

    /// A BUILD REFUSAL NAMES THE THING, NOT THE VARIANT.
    ///
    /// The case that prompted this: a user compiling a program was handed `LowerArm(CallUnsupported)`
    /// -- two enum names and nothing to act on. These assert the PROPERTY rather than the wording, so
    /// the sentences stay editable: each message must contain the identifier the caller would search
    /// for, and must not be the bare `Debug` form.
    #[cfg(feature = "arm32")]
    #[test]
    fn a_lowering_refusal_says_what_could_not_be_lowered_rather_than_naming_a_variant() {
        let rendered =
            alloc::format!("{}", BuildError::LowerArm(crate::arm32::LowerError::CallUnsupported));
        assert!(
            rendered.contains("ARM32"),
            "the message must name the backend that gave up: {rendered}"
        );
        assert!(
            rendered.contains("module lowering"),
            "this refusal means the wrong entry point was called, and the message has to say so \
             rather than leaving a reader to think their program is unsupported: {rendered}"
        );
        assert_ne!(
            rendered,
            alloc::format!("{:?}", BuildError::LowerArm(crate::arm32::LowerError::CallUnsupported)),
            "Display must not fall back to Debug"
        );
        assert!(
            !rendered.contains("CallUnsupported"),
            "the variant name is what reached the user, so it must not survive: {rendered}"
        );
    }

    /// The refusal `lead 364` built names the LIBRARY; this holds it to naming BOTH lists, because
    /// the useful question is which reference is missing from the set that WAS supplied.
    #[test]
    fn a_missing_reference_names_the_library_and_what_was_supplied_instead() {
        let rendered = alloc::format!(
            "{}",
            BuildError::UnresolvedAssemblyReference {
                missing: alloc::vec![alloc::string::String::from("Math2")],
                supplied: alloc::vec![alloc::string::String::from("mscorlib")],
            }
        );
        assert!(rendered.contains("Math2"), "the missing library: {rendered}");
        assert!(rendered.contains("mscorlib"), "what was supplied: {rendered}");
    }

    /// An EMPTY supplied list must read as a fact, not as a truncated sentence.
    #[test]
    fn a_build_given_no_libraries_at_all_says_none_rather_than_trailing_off() {
        let rendered = alloc::format!(
            "{}",
            BuildError::UnresolvedAssemblyReference {
                missing: alloc::vec![alloc::string::String::from("Math2")],
                supplied: alloc::vec![],
            }
        );
        assert!(
            rendered.contains("none"),
            "'and was given' followed by silence reads as a cut-off message: {rendered}"
        );
    }

    /// ONE occurrence must not read as "the first of 1", and several must say how many.
    #[test]
    fn a_count_of_one_adds_nothing_and_a_count_of_several_says_how_many() {
        let one = alloc::format!(
            "{}",
            BuildError::DuplicateMethodBody { rid: 7, total: 1 }
        );
        assert!(one.contains("method 7"), "{one}");
        assert!(!one.contains("first of"), "one occurrence is not the first of anything: {one}");

        let several = alloc::format!(
            "{}",
            BuildError::DuplicateMethodBody { rid: 7, total: 4 }
        );
        assert!(several.contains("first of 4"), "{several}");
    }

    /// NO MESSAGE CARRIES A RUN OF SPACES.
    ///
    /// **This is not tidiness.** A wrapped message is written with a trailing `\` so the literal
    /// keeps the source's shape, and that continuation is what strips the next line's indentation.
    /// Without the backslash the indentation is baked into the sentence a user reads -- and every
    /// `contains` assertion about that message still passes, so nothing else here would catch it.
    #[test]
    fn no_build_refusal_renders_a_run_of_spaces() {
        let name = || alloc::string::String::from("Ns.Type::Method");
        #[cfg_attr(not(feature = "linked"), allow(unused_mut))]
        let mut messages = alloc::vec![
            alloc::format!("{}", BuildError::Parse),
            alloc::format!("{}", BuildError::UnmetDemand(name())),
            alloc::format!("{}", BuildError::UnsupportedTarget),
            alloc::format!(
                "{}",
                BuildError::UnresolvedAssemblyReference {
                    missing: alloc::vec![name()],
                    supplied: alloc::vec![name()],
                }
            ),
            alloc::format!(
                "{}",
                BuildError::SilentSeamCallEdge { caller: name(), seam: name(), total: 3 }
            ),
            alloc::format!(
                "{}",
                BuildError::StubbedLibraryMethod {
                    method: name(),
                    reason: name(),
                    total: 1,
                }
            ),
            alloc::format!(
                "{}",
                BuildError::PlaceholderLibraryMethod {
                    method: name(),
                    reason: name(),
                    total: 2,
                }
            ),
            alloc::format!("{}", BuildError::DuplicateMethodBody { rid: 3, total: 5 }),
            alloc::format!(
                "{}",
                BuildError::ValueTypeInstantiationSlot { instantiation: name() }
            ),
            alloc::format!(
                "{}",
                BuildError::UndispatchableInstantiation { instantiation: name() }
            ),
            alloc::format!(
                "{}",
                BuildError::UnlaidInstantiationField {
                    instantiation: name(),
                    field: name(),
                    field_type: name(),
                }
            ),
            alloc::format!(
                "{}",
                BuildError::UnkeyableInterfaceInstantiation {
                    instantiation: name(),
                    interface: name(),
                    argument: name(),
                }
            ),
            alloc::format!(
                "{}",
                BuildError::ValueTypeTraceMap { type_name: name(), size: 9000 }
            ),
        ];
        #[cfg(feature = "linked")]
        messages.push(alloc::format!(
            "{}",
            BuildError::UnlowerableMethodReached {
                method: name(),
                reason: name(),
                total: 2,
            }
        ));
        assert_renders_as_one_sentence(&messages);
    }

    /// Asserts the property every refusal in this crate has to have, in ONE place.
    ///
    /// A wrapped Rust string literal that loses its trailing `\\` keeps the newline AND the source
    /// indentation, so the message arrives with a run of spaces in the middle of a sentence. The
    /// defect is invisible to the assertions people actually write: `contains("could not lower")`
    /// passes on a message with eighteen spaces in it, because `contains` is blind to everything
    /// the message ALSO contains.
    ///
    /// Extracted rather than copied a fourth time. The lists below are per backend and this is not,
    /// so a backend added later brings a list and inherits the check instead of inheriting nothing.
    fn assert_renders_as_one_sentence(messages: &[alloc::string::String]) {
        for message in messages {
            assert!(
                !message.contains("  "),
                "a refusal reached a reader with its source indentation in it: {message}"
            );
            assert!(!message.is_empty(), "every refusal must say something");
        }
    }

    /// The same property for the ARM32 lowering's own messages, which is where the defect was.
    #[cfg(feature = "arm32")]
    #[test]
    fn no_arm32_lowering_refusal_renders_a_run_of_spaces() {
        use crate::arm32::LowerError;
        let messages = alloc::vec![
            alloc::format!("{}", LowerError::ControlFlowUnsupported),
            alloc::format!("{}", LowerError::TooManyValues),
            alloc::format!("{}", LowerError::NonIntegerValue),
            alloc::format!("{}", LowerError::CodeTooLarge { site: None }),
            alloc::format!("{}", LowerError::CallUnsupported),
            alloc::format!(
                "{}",
                LowerError::StringSeamWithoutDescriptor {
                    seam: alloc::string::String::from("lamella_string_new"),
                }
            ),
            alloc::format!(
                "{}",
                LowerError::BigStructResultUnsupported { call: "calli" }
            ),
            alloc::format!(
                "{}",
                LowerError::UnencodableStringUnit { unit: 0xD800, index: 2 }
            ),
        ];
        assert_renders_as_one_sentence(&messages);
    }

    /// The RISC-V lowering's messages.
    #[cfg(feature = "riscv32")]
    #[test]
    fn no_riscv32_lowering_refusal_renders_a_run_of_spaces() {
        use crate::riscv32::LowerError;
        let messages = alloc::vec![
            alloc::format!("{}", LowerError::Unsupported),
            alloc::format!("{}", LowerError::TooManyValues),
            alloc::format!("{}", LowerError::ControlFlowUnsupported),
            alloc::format!(
                "{}",
                LowerError::CodeTooLarge { at: 64, offset: 8192, limit: 4096 }
            ),
            alloc::format!(
                "{}",
                LowerError::StringSeamWithoutDescriptor {
                    seam: alloc::string::String::from("lamella_string_new"),
                }
            ),
            alloc::format!(
                "{}",
                LowerError::BigStructResultUnsupported { call: "callvirt" }
            ),
            alloc::format!(
                "{}",
                LowerError::UnencodableStringUnit { unit: 0xD800, index: 2 }
            ),
            alloc::format!(
                "{}",
                LowerError::ImmediateOutOfRange { at: 12, imm: 2048 }
            ),
        ];
        assert_renders_as_one_sentence(&messages);
    }

    /// The WASM lowering's messages, on the same terms.
    #[cfg(feature = "wasm")]
    #[test]
    fn no_wasm_lowering_refusal_renders_a_run_of_spaces() {
        use crate::wasm::LowerError;
        let messages = alloc::vec![
            alloc::format!("{}", LowerError::Unsupported),
            alloc::format!("{}", LowerError::ControlFlowUnsupported),
            alloc::format!(
                "{}",
                LowerError::UnencodableStringUnit { unit: 0xDC00, index: 0 }
            ),
            alloc::format!(
                "{}",
                LowerError::StaticOutsideRegion { end: 1212, region: 1208 }
            ),
        ];
        assert_renders_as_one_sentence(&messages);
    }

    /// THE RP2350 STARTUP COPIES A LINK'S DATA RUN AFTER THE CLEAR AND BEFORE THE BOARD'S HOOK, which
    /// is what lets the hook run code the run holds -- the PSRAM bring-up's nucleus, which runs from
    /// RAM. The copy is a call to a routine laid on the first word after the text, and the heap starts
    /// above the run.
    #[cfg(feature = "linked")]
    #[test]
    fn the_rp2350_startup_copies_the_data_run_after_the_clear_and_before_the_hook() {
        let half = |image: &[u8], at: usize| u16::from_le_bytes([image[at], image[at + 1]]);
        let word =
            |image: &[u8], at: usize| u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
        let calls_and_clear = |image: &[u8]| {
            let (mut calls, mut clear, mut last) = (Vec::new(), None, 0u32);
            let mut at = 16 * 4 + 5 * 4;
            while half(image, at) != 0xE7FE {
                let op = half(image, at);
                if op & 0xFF00 == 0x4800 {
                    last = word(image, ((at + 4) & !3) + usize::from(op & 0xFF) * 4);
                }
                if op == 0x4291 {
                    clear.get_or_insert(at);
                }
                if op == 0x4780 {
                    calls.push((at, last));
                }
                at += 2;
            }
            (calls, clear.expect("the startup clears RAM"))
        };
        let text = [0xAAu8; 10];
        let run = DataRun {
            load: RP2350_CODE_BASE + 4,
            start: 0x2001_2340,
            end: 0x2001_2354,
        };
        let image = rp2350_linked_image(4, &text, 0x2001_2340, Some(0x1000_0201), Some(run), None);
        let routine = RP2350_CODE_BASE + 12;
        let (calls, clear) = calls_and_clear(&image);
        let targets: Vec<u32> = calls.iter().map(|&(_, target)| target).collect();
        assert_eq!(
            targets,
            [routine | 1, 0x1000_0201, 0x1000_0105],
            "the copy, then the hook, then the entry"
        );
        assert!(clear < calls[0].0, "the copy follows the clear");
        let laid = (routine - RP2350_CODE_REGION) as usize;
        let copy = rp2350_data_copy_routine(run);
        assert_eq!(&image[laid..laid + copy.len()], copy.as_slice());
        assert_eq!(&image[laid + copy.len()..], rp2350_fault_tail().0.as_slice(), "then the fault handler");
        assert!(
            image[0x100 + 10..laid].iter().all(|&b| b == 0),
            "padded to the word"
        );
        let pool: Vec<u32> = (0x54..0x100)
            .step_by(4)
            .map(|at| word(&image, at))
            .collect();
        assert!(
            pool.contains(&0x2001_2358),
            "the heap starts above the run, on 8 bytes"
        );
        let plain = rp2350_linked_image(4, &text, 0x2001_2340, Some(0x1000_0201), None, None);
        let (calls, _) = calls_and_clear(&plain);
        assert_eq!(calls.len(), 2);
        assert_eq!(plain.len(), 0x100 + text.len().next_multiple_of(4) + rp2350_fault_tail().0.len());
    }

    /// THE COPY ROUTINE, RUN: the RP2350 is no machine QEMU models, so its Thumb instructions are
    /// stepped here against memory -- a run in flash, and RAM holding garbage -- and the RAM must hold
    /// the run's bytes after it, with nothing past the run's end written, and the `dsb` and `isb`
    /// executed before it returns.
    #[cfg(feature = "linked")]
    #[test]
    fn the_rp2350_data_copy_routine_copies_the_run_a_word_at_a_time() {
        let at: u32 = 0x1000_0108;
        let run = DataRun {
            load: 0x1000_0200,
            start: 0x2001_0010,
            end: 0x2001_0020,
        };
        let code = rp2350_data_copy_routine(run);
        let flash: Vec<u8> = (0u8..16)
            .map(|b| b.wrapping_mul(37).wrapping_add(5))
            .collect();
        let mut ram = alloc::vec![0xEEu8; 0x40];
        let read = |addr: u32, ram: &[u8]| -> u32 {
            let bytes: &[u8] = if (at..at + code.len() as u32).contains(&addr) {
                &code[(addr - at) as usize..]
            } else if (run.load..run.load + 16).contains(&addr) {
                &flash[(addr - run.load) as usize..]
            } else {
                &ram[(addr - 0x2001_0000) as usize..]
            };
            u32::from_le_bytes(bytes[..4].try_into().unwrap())
        };
        let (mut r, mut pc, mut carry, mut barriers) = ([0u32; 4], at, false, Vec::new());
        for _ in 0..200 {
            let op = u16::from_le_bytes([code[(pc - at) as usize], code[(pc - at) as usize + 1]]);
            let (t, n) = (usize::from(op & 7), usize::from((op >> 3) & 7));
            let imm5 = u32::from((op >> 6) & 31) * 4;
            match op {
                _ if op & 0xF800 == 0x4800 => {
                    r[usize::from((op >> 8) & 7)] =
                        read(((pc + 4) & !3) + u32::from(op & 0xFF) * 4, &ram)
                }
                _ if op & 0xF800 == 0x6800 => r[t] = read(r[n] + imm5, &ram),
                _ if op & 0xF800 == 0x6000 => {
                    let o = (r[n] + imm5 - 0x2001_0000) as usize;
                    ram[o..o + 4].copy_from_slice(&r[t].to_le_bytes());
                }
                _ if op & 0xF800 == 0x3000 => r[usize::from((op >> 8) & 7)] += u32::from(op & 0xFF),
                _ if op & 0xFFC0 == 0x4280 => carry = r[t] >= r[n],
                _ if op & 0xFF00 == 0xD300 => {
                    if !carry {
                        pc = (pc as i64 + 4 + i64::from(op as u8 as i8) * 2) as u32;
                        continue;
                    }
                }
                0xF3BF => {
                    let second = u16::from_le_bytes([
                        code[(pc - at) as usize + 2],
                        code[(pc - at) as usize + 3],
                    ]);
                    barriers.push(second);
                    pc += 4;
                    continue;
                }
                0x4770 => break,
                other => panic!("an instruction the routine should not hold: {other:#06x}"),
            }
            pc += 2;
        }
        assert_eq!(
            barriers,
            [0x8F4F, 0x8F6F],
            "a dsb, then an isb, before the return"
        );
        assert_eq!(&ram[0x10..0x20], flash.as_slice(), "the run, copied");
        assert!(
            ram[..0x10].iter().chain(&ram[0x20..]).all(|&b| b == 0xEE),
            "and nothing else"
        );
    }

    /// INITIALIZED RAM DATA LINKS FOR THE RP2350 ONLY: its startup copies the data run down, and a
    /// Nordic part's copies nothing, so a Nordic link of the same object is refused, naming the
    /// section, rather than build an image that runs the data as whatever RAM held at reset.
    #[cfg(feature = "linked")]
    #[test]
    fn only_the_rp2350_link_takes_an_object_that_carries_initialized_data() {
        let object =
            lamella_elf::read_object(&lamella_elf::write_relocatable_object_with_sections(
                lamella_elf::Machine::Arm,
                &[0x70, 0x47],
                &[
                    lamella_elf::Symbol {
                        name: "f0",
                        value: 1,
                        size: 2,
                        binding: lamella_elf::Binding::Global,
                        kind: lamella_elf::SymbolType::Func,
                        section: lamella_elf::SymbolSection::Text,
                    },
                    lamella_elf::Symbol {
                        name: "setting",
                        value: 0,
                        size: 4,
                        binding: lamella_elf::Binding::Global,
                        kind: lamella_elf::SymbolType::NoType,
                        section: lamella_elf::SymbolSection::InSection(0),
                    },
                ],
                &[],
                &[lamella_elf::Section {
                    name: ".data.setting",
                    flags: 0x3,
                    addralign: 4,
                    data: &[42, 0, 0, 0],
                    relocations: &[],
                }],
            ))
            .unwrap();
        let rp2350 = link_part_image(
            LinkedPart::Rp2350,
            core::slice::from_ref(&object),
            &[],
            "f0",
        )
        .expect("the RP2350 link lays the run");
        let run = linked_data_run(&rp2350, LinkedPart::Rp2350.text_base()).expect("and names it");
        assert_eq!(run.end - run.start, 4);
        assert_eq!(
            link_part_image(LinkedPart::Nordic(NRF51822_RAM), &[object], &[], "f0")
            .unwrap_err(),
            lamella_linker::LinkError::InitializedDataNotCopied(String::from(".data.setting"))
        );
    }
}

