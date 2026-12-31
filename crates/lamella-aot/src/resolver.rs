//! A [`CallResolver`] backed by a compiled assembly's metadata.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::OnceCell;

use lamella_cil::{MethodBodyImage, Opcode, Operand};
use lamella_ir::{Function, MirType, StaticOwner, TypeHandle};
use lamella_metadata::tables::table;
use lamella_metadata::{
    Assembly, CharSet, Method, MethodKind, MethodOwners, MethodSig, ResolvedMethod, SigType,
    TargetLayout, ToldApart, TypeDef, TypeLayout, TypeName, exception_tag_for_name, fnv1a32, layout_declared_value_type,
    layout_value_type,
};
use lamella_token::Token;

use crate::cil::{
    Array2DOp, ArrayCastTest, ArrayElement, ArrayElementTest, ArrayMDOp, CallInfo, CallResolver,
    CallTarget, CilError, ClosedCastTarget, InlineCheck, Intrinsic, NullableLayout,
    PInvokeCall, ReferenceLayout, StringCtorForm, lower_method_typed,
};

mod activation;
mod array_types;
mod empty_finalizer;
mod unaligned;
mod value_equals;
pub(crate) use value_equals::{EqualityField, value_type_equals};

/// Reference-owned [`TypeHandle`]s ride table byte 0x03: a handle only ever carries a TypeRef
/// (0x01) or TypeDef (0x02) token today, so 0x03 marks "a REFERENCE's TypeDef" with the
/// reference ordinal in bits 20..23 and the owning row in bits 0..19 -- the handle itself says
/// WHICH reference owns the row, so two references' equal rows stay distinct identities end to
/// end, descriptor symbols included. This-assembly handles remain raw tokens. The whole encoding
/// stays under bit 27, clear of every backend symbol FLAG (`DESC_SYMBOL_FLAG` is bit 30 -- a
/// table-byte scheme above 0x07 would alias the flags when a handle rides a descriptor
/// reference word). Capacity: 16 references, 2^20 rows each -- both loudly asserted at mint.
pub const REFERENCE_HANDLE_TABLE: u32 = 0x03;
/// An array whose shape includes another array or a rectangular rank.
const COMPOSITE_ARRAY_HANDLE_TABLE: u32 = 0x0a;
pub(crate) const POINTER_HANDLE_TABLE: u32 = 0x0b;
const POINTER_OWNER_SHIFT: u32 = 19;
const POINTER_OWNER_MASK: u32 = 0x1f << POINTER_OWNER_SHIFT;
const POINTER_ROW_BITS: u32 = 15;

/// A pointer identifies its leaf definition and indirection depth. The owner's ordinal is
/// local to the object file. Its descriptor symbol uses the leaf assembly's qualifier.
fn pointer_handle(ordinal: Option<usize>, row: u32, depth: usize) -> Option<TypeHandle> {
    if row == 0 || row >= 1 << POINTER_ROW_BITS || !(1..=16).contains(&depth)
        || ordinal.is_some_and(|index| index >= 16)
    {
        return None;
    }
    let owner = ordinal.map_or(0, |index| index as u32 + 1);
    Some(TypeHandle((POINTER_HANDLE_TABLE << 24) | (owner << POINTER_OWNER_SHIFT)
        | ((depth as u32 - 1) << POINTER_ROW_BITS) | row))
}

pub(crate) fn assembly_independent_handle(handle: TypeHandle) -> bool {
    matches!(handle.0 >> 24, crate::generics::INSTANTIATION_HANDLE_TABLE | COMPOSITE_ARRAY_HANDLE_TABLE)
        || is_reflected_array(handle)
}
pub(crate) use array_types::is_reflected_array;
// The program assigns these handles to GenericParam rows in the linked images.
pub(crate) const PARAMETER_HANDLE_TABLE: u32 = 0x0c;
const REFERENCE_ORDINAL_SHIFT: u32 = 20;
const REFERENCE_ROW_MASK: u32 = 0x000f_ffff;

/// Decodes a reference-owned handle to `(reference ordinal, owning-assembly TypeDef token)`,
/// or `None` for a this-assembly handle.
#[must_use]
pub fn reference_handle_parts(handle: TypeHandle) -> Option<(usize, u32)> {
    (handle.0 >> 24 == REFERENCE_HANDLE_TABLE).then_some((
        ((handle.0 >> REFERENCE_ORDINAL_SHIFT) & 0xf) as usize,
        ((table::TYPE_DEF as u32) << 24) | (handle.0 & REFERENCE_ROW_MASK),
    ))
}

/// The qualified handle for `ordinal`'s type at `type_def_token` (see
/// [`REFERENCE_HANDLE_TABLE`]). Panics past the encoding's capacity rather than aliasing.
pub(crate) fn reference_handle(ordinal: usize, type_def_token: u32) -> TypeHandle {
    let row = type_def_token & 0x00ff_ffff;
    assert!(
        ordinal < 16 && row <= REFERENCE_ROW_MASK,
        "reference handle out of encoding range (ordinal {ordinal}, row {row})"
    );
    TypeHandle(
        (REFERENCE_HANDLE_TABLE << 24) | ((ordinal as u32) << REFERENCE_ORDINAL_SHIFT) | row,
    )
}

/// The identity handle for `token` as seen from `assembly` with `references` attached: a TypeRef
/// that resolves through them becomes the REFERENCE-OWNED handle (see [`REFERENCE_HANDLE_TABLE`]),
/// and every other token keeps its raw value.
///
/// The free-standing half of
/// [`MetadataResolver::qualified_type_handle`](MetadataResolver::qualified_type_handle), extracted
/// so the two slot-typing twins that hold no resolver -- [`mir_type_across`] and `build::mir_type`
/// -- mint the SAME identity as every path that does hold one. While they did not, a cross-assembly
/// value type had TWO handles carrying identical size and identical trace map, and the verifier
/// rejected the slot where they met: `System.Decimal` reached through the program is that program's
/// own TypeRef row, and reached through the references is the corlib's TypeDef row.
///
/// An ARGUMENT-WORLD-MARKED token is returned untouched. The mark says the row belongs to the
/// CALLER's assembly, which `references` does not describe, so rebasing it would name a row in the
/// wrong world. The mark also lifts the token's table byte clear of `TYPE_REF`, so this is the
/// behavior the resolver method already had -- said out loud rather than left to the bit pattern.
pub(crate) fn qualified_handle_across<'x>(
    assembly: &Assembly<'x>,
    token: Token,
    references: &[&Assembly<'x>],
) -> TypeHandle {
    if argument_world_token(token).is_none()
        && let Some((ordinal, ref_td)) = assembly.referenced_type(token, references)
    {
        return reference_handle(ordinal, ref_td.token().0);
    }
    TypeHandle(token.0)
}

/// The MIR slot for an instantiation of a VALUE type -- `Holder<int>` -- laid out under its
/// arguments, or `None` when it cannot be laid out exactly.
///
/// # Why this is a slot type at all, and what it depends on
///
/// The MIR type needs a SIZE and a GC TRACE MAP, and both come from the definition's fields
/// SUBSTITUTED with the arguments. A slot that cannot carry a trace map has nothing to answer with
/// and must REFUSE instead: `Holder<string>`'s reference field would otherwise be laid in a cell the
/// collector never visits. So the ability to describe the cell is the precondition for this shape
/// being a slot type at all, and the refusal remains the honest answer wherever it is missing.
///
/// **THE IDENTITY IS THE CANONICAL SPELLING, NOT A ROW.** `Holder<int>` and `Holder<string>` are two
/// types with two layouts and two trace maps, and a handle taken from the DEFINITION's token would
/// make them one -- a collapse arriving through the layout rather than through the type tag, and no
/// less wrong for it. [`crate::generics::instantiation_handle`] derives the handle from the name, so
/// two builds of one instantiation agree by construction.
///
/// `None` (and therefore a refusal at the caller) when the definition does not resolve, a field does
/// not substitute, the layout does not compute, or the trace map does not fit -- every one of which
/// is a cell this tier cannot describe exactly, and an inexact cell is a wrong GC map rather than a
/// wrong size.
pub(crate) fn instantiated_value_type_slot<'x>(
    sig: &SigType,
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
    target: &TargetLayout,
) -> Option<MirType> {
    let SigType::GenericInst { definition, .. } = sig else {
        return None;
    };
    if !matches!(definition.as_ref(), SigType::ValueType(_)) {
        return None;
    }
    // The arguments are read in the assembly that spells the instantiation, and the definition's
    // fields in the one that declares it: `Nullable<Reading>` in a program is corlib's fields over
    // the program's `Reading`. See `value_layout_across`.
    let layout = value_layout_across(sig, assembly, None, references, target)?;
    Some(MirType::ValueType {
        handle: crate::generics::instantiation_handle(&crate::generics::spell_sig(assembly, sig)?),
        size: layout.size,
        refs: ref_words_of(&layout.reference_offsets)?,
        align: layout.alignment,
    })
}

/// [`instantiated_value_type_slot`] for a VALUE-type instantiation met inside a monomorphized body --
/// `Span<T>` inside `Span<T>`'s own `Slice` -- or `None` where this tier cannot give it one identity.
///
/// **ONE WORLD IS EXACT UNLESS AN ARGUMENT CARRIES THE OTHER WORLD'S TOKEN.** The slot is spelled and
/// laid out in `assembly` alone. That is exact in a body the module owns, whose arguments are written
/// in its own tables, and it is exact in a body read out of a REFERENCE whose arguments carry no token
/// -- `Span<byte>`, where the only row named is the definition's own. A rebased body whose argument
/// NAMES a type is the one shape it cannot answer: the token is the caller's, and read in the owner's
/// tables it would name, or lay out, an unrelated type. That shape answers `None`, which refuses the
/// body rather than guessing.
///
/// **AN INSTANTIATION WRITTEN WHOLLY IN THE CALLER's WORLD IS THE EXCEPTION, AND IT IS EXACT.** A type
/// argument that is itself a value-type instantiation (`List<int?>`'s `T`) arrives with every token
/// marked by [`caller_resolved_argument`], so it is laid out and spelled in `argument_world`, as the
/// caller's own slot of that type is, and its handle keeps the mark for `build::rebase_identities`.
/// With no `argument_world` the two worlds are one, and a mark names a row of `assembly` itself.
///
/// Every site that types a value-type instantiation inside a monomorphized body asks this one
/// function -- the slot a body declares, the value a `newobj` builds, the result a call returns -- so
/// the three cannot come to disagree about one type's identity where they meet.
pub(crate) fn instantiated_value_type_slot_across<'x>(
    closed: &SigType,
    assembly: &'x Assembly<'x>,
    argument_world: Option<&'x Assembly<'x>>,
    references: &[&'x Assembly<'x>],
    target: &TargetLayout,
) -> Option<MirType> {
    let Some(argument_world) = argument_world else {
        return instantiated_value_type_slot(&unmarked_sig(closed), assembly, references, target);
    };
    if wholly_marked(closed) {
        let MirType::ValueType { handle, size, refs, align } =
            instantiated_value_type_slot(&unmarked_sig(closed), argument_world, references, target)?
        else {
            return None;
        };
        return Some(MirType::ValueType {
            handle: TypeHandle(handle.0 | ARGUMENT_WORLD_BIT),
            size,
            refs,
            align,
        });
    }
    let SigType::GenericInst { arguments, .. } = closed else {
        return None;
    };
    if arguments.iter().any(crate::generics::names_a_type) {
        return None;
    }
    instantiated_value_type_slot(closed, assembly, references, target)
}

/// A value type's GC trace map from the byte offsets its layout already computed, or `None` when it
/// does not fit [`lamella_ir::RefWords`]' 32-word bound.
///
/// One function, because `build::mir_type` and `resolver::mir_type` are twins that must type one
/// struct identically -- the pair has drifted before, and a slot they disagree about is a verify
/// mismatch at best and an unenumerated root at worst.
pub(crate) fn ref_words_of(reference_offsets: &[u32]) -> Option<lamella_ir::RefWords> {
    lamella_ir::RefWords::from_offsets(reference_offsets)
}

/// One type identity, as minted while reading a REFERENCE's own metadata, respelled the way the
/// CALLER spells that reference -- or `None` when it has no caller-side spelling at all.
///
/// **THIS IS THE THIRD OF THE THREE CORRECTIONS A REBASED BODY NEEDS** (the other two are its calls
/// out and its statics, both in [`MetadataResolver`]), and it is the one that cannot be made where
/// the identity is minted: a handle is produced at a dozen sites -- an `Alloc`, a cast target, an
/// array's element, a delegate's layout, a box target -- and a rule threaded through all of them
/// gains a new site that silently keeps the old answer. Here the rule is TOTAL over the handle
/// encoding, so a byte with no arm is a refusal rather than a pass-through.
///
/// - A this-assembly `TypeDef` (`0x02`) is the owner's own row, and the caller names it by the
///   reference-owned encoding -- the ordinal it holds the owner at, plus that row.
/// - An already-reference-owned handle (`0x03`) needs NOTHING. Its ordinal indexes the owner's own
///   reference list, and a rebased resolver is built over `caller.references[..ordinal]`, so the
///   two lists agree on every entry the owner can name.
/// - A generic INSTANTIATION (`0x09`) is derived from its canonical SPELLING rather than a row, so
///   it is already assembly-independent -- that is the property that lets one descriptor serve one
///   instantiation across the link.
/// - A synthesized array (`0x04`) carries an element KIND, not a row.
/// - An ARRAY of any of those is its element's identity lifted by a fixed offset, so it rebases by
///   rebasing the element and lifting again.
/// - An unresolved `TypeRef` (`0x01`) is refused: it names a type the OWNER could not resolve, and
///   the caller cannot resolve it either without asking a different question than the one the owner
///   asked. Anything else -- a bare `TypeSpec` (`0x1B`), a byte with no meaning -- is refused for
///   the same reason: there is no caller-side spelling to give it.
#[must_use]
pub(crate) fn rebased_handle(handle: TypeHandle, ordinal: u8) -> Option<TypeHandle> {
    let table = handle.0 >> 24;
    let type_def = u32::from(table::TYPE_DEF);
    if table == type_def {
        return Some(reference_handle(ordinal as usize, handle.0));
    }
    if table == REFERENCE_HANDLE_TABLE
        || table == lamella_ir::SYNTHETIC_ARRAY_HANDLE_TABLE
        || assembly_independent_handle(handle)
    {
        return Some(handle);
    }
    let lifted = table.checked_sub(lamella_ir::ARRAY_HANDLE_TABLE_OFFSET);
    if lifted.is_some_and(|element_table| {
        element_table == type_def
            || element_table == REFERENCE_HANDLE_TABLE
            || element_table == crate::generics::INSTANTIATION_HANDLE_TABLE
    }) {
        let element = TypeHandle(handle.0 - (lamella_ir::ARRAY_HANDLE_TABLE_OFFSET << 24));
        return Some(lamella_ir::array_handle(rebased_handle(element, ordinal)?));
    }
    None
}

/// How descriptor SYMBOLS qualify by their OWNING assembly -- the N-reference identity scheme,
/// shared by every object-emitting backend (ARM32 and RISC-V name descriptors identically, so a
/// mixed-provenance link dedupes one canonical symbol per type). A build's OWN descriptors take
/// `own` (a library passes its fnv1a32 hash, the same identity its `L<hash>.` function prefix and
/// `__lamella_statics_<hash>` region use; a program stays unqualified); a REFERENCE-owned handle
/// (see [`REFERENCE_HANDLE_TABLE`]) takes `references[ordinal]`. Both sides of one type thus emit
/// the SAME symbol (the program's strong synthesized copy dedupes against the library's weak own
/// copy, identity-by-address preserved), while two DIFFERENT types never share a descriptor symbol.
#[derive(Default)]
pub struct DescQualifiers {
    /// The fnv1a32 hash (8 lowercase hex) qualifying THIS build's own descriptors; `None` = the
    /// program convention (plain `__lamella_typedesc_<token>`).
    pub own: Option<String>,
    /// Ordinal-indexed reference hashes, exactly the resolver's reference order.
    pub references: Vec<String>,
    /// `System.String`'s handle, when this build can name the type -- so a string LITERAL can be laid
    /// with an object header (`[obj - 4]` = the descriptor) like any other object.
    ///
    /// It rides here rather than as another parameter because it is descriptor IDENTITY, which is
    /// what this struct already carries to every object-emitting path. `None` (a build with no
    /// resolvable `System.String`) lays literals exactly as before.
    pub string: Option<u32>,
    /// The handle of the class a `Type` object dispatches as, when this build can name it -- the
    /// header of the `Type` object every descriptor carries (see [`lamella_ir::Inst::TypeObject`] and
    /// [`MetadataResolver::type_object_class_meta`]). Set only by a build that also stages the
    /// class's description among its descriptors, so the header's addend is known wherever the copy
    /// is laid. `None` lays the header as 0, in a build that has nothing to hand a `Type` out.
    pub type_object_class: Option<u32>,
}

/// The AMBIENT `System.String` descriptor: one data word holding the address of `System.String`'s
/// canonical descriptor, or 0 when this build cannot name the type.
///
/// **THE RUNTIME ARCHIVE CANNOT SPELL A DESCRIPTOR SYMBOL, WHICH IS WHY THIS EXISTS.**
/// [`descriptor_symbol`] qualifies a reference-owned handle with the OWNING build's fnv1a32 hash, so
/// `System.String`'s symbol name varies per image and a `no_std` archive compiled once cannot
/// reference it. This name does not vary. The seams that allocate a string -- `Substring`,
/// `Char.ToString`, `Double.ToString` -- read the word and write it into the object header, which is
/// how a string they produce comes to dispatch like one a literal produces.
///
/// **EMITTED UNCONDITIONALLY, INCLUDING AS 0.** Each runtime-support archive is one crate built with
/// `lto = true`, so an image that pulls in any of its objects may pull the reference to this symbol
/// whether or not it uses a string seam; laying the word only when `System.String` resolves would
/// turn that into an undefined-symbol link failure in, for instance, a Python-only image. One word
/// is cheaper than the question.
///
/// **IT LIVES HERE, BESIDE [`DescQualifiers`], BECAUSE IT IS ONE NAME FOR TWO BACKENDS.** The ARM
/// and RISC-V emitters each lay the word into their own object; the two archives each declare the
/// same `extern` and read it. A per-backend copy of the string would be a second place for the name
/// to drift, which is the failure this constant exists to remove rather than to reproduce.
pub(crate) const STRING_TYPEDESC_SYMBOL: &str = "__lamella_string_typedesc";

/// The longest list of tags that a `catch` clause of a program's own code keeps as compares in its method. A longer one
/// calls the matcher for its class instead ([`MetadataResolver::program_clause_matcher_tag`]): one matcher in an image,
/// however many clauses name the class, and a call in each clause.
pub(crate) const PROGRAM_CLAUSE_INLINE_TAGS: usize = 3;

/// The class that a handler accepts, after resolving its metadata in the
/// assembly that supplied the type. A constructed class also needs its arguments.
enum CatchClass<'a> {
    Named(&'a Assembly<'a>, TypeDef<'a>),
    Constructed(String),
}

/// The runtime seams that ALLOCATE a `System.String` and therefore need [`STRING_TYPEDESC_SYMBOL`]
/// to hold a real descriptor. Named here so a host refusal can say which one forced the build to
/// need it.
pub(crate) const STRING_ALLOCATING_SEAMS: [&str; 7] = [
    "lamella_string_substring",
    "lamella_string_repeat",
    "lamella_char_to_string",
    "lamella_double_to_string",
    "lamella_single_to_string",
    "lamella_double_to_fixed",
    "lamella_double_to_exponential",
];

/// The canonical symbol for `handle`'s descriptor under `qualifiers` (see [`DescQualifiers`]).
/// A reference-owned handle names the OWNER's token, so the symbol matches what the owning
/// library's own build emits. Panics on a reference handle with no attached hash -- that is a
/// build wiring bug, never a program's fault.
pub(crate) fn descriptor_symbol(handle: u32, qualifiers: &DescQualifiers) -> String {
    let reference = reference_handle_parts(TypeHandle(handle)).or_else(|| {
        if handle >> 24 != POINTER_HANDLE_TABLE {
            return None;
        }
        let ordinal = ((handle & POINTER_OWNER_MASK) >> POINTER_OWNER_SHIFT).checked_sub(1)?;
        Some((ordinal as usize, handle & !POINTER_OWNER_MASK))
    });
    if let Some((ordinal, owner_token)) = reference {
        let hash = qualifiers
            .references
            .get(ordinal)
            .unwrap_or_else(|| panic!("reference ordinal {ordinal} has no descriptor qualifier"));
        alloc::format!("{}{}_{}", lamella_elf::TYPE_DESC_PREFIX, hash, owner_token)
    } else if assembly_independent_handle(TypeHandle(handle)) {
        alloc::format!("{}{}", lamella_elf::TYPE_DESC_PREFIX, handle)
    } else if let Some(own) = &qualifiers.own {
        alloc::format!("{}{}_{}", lamella_elf::TYPE_DESC_PREFIX, own, handle)
    } else {
        alloc::format!("{}{}", lamella_elf::TYPE_DESC_PREFIX, handle)
    }
}

/// A type's namespace-qualified name: `Ns.Name`, or the bare name when the namespace is empty.
///
/// This is the text .NET's `Object.ToString()` produces -- it returns `GetType().ToString()`, which is
/// the FULL name -- so a global-namespace `Square` renders as `Square` and not as `.Square`.
pub(crate) fn qualified_type_name(namespace: &str, name: &str) -> alloc::boxed::Box<str> {
    if namespace.is_empty() {
        alloc::boxed::Box::from(name)
    } else {
        alloc::format!("{namespace}.{name}").into_boxed_str()
    }
}

/// The name a descriptor lays for a type that is not a constructed generic -- what `Type.FullName` and
/// `ToString()` answer: `Ns.Name`, and for a NESTED type its enclosing types' names joined by `+` after
/// the outermost one's namespace, `Ns.Outer+Inner`: `.` separates namespace identifiers and `+`
/// precedes a nested class (ECMA-335 4th ed, IV.5.5, the library XML's
/// `System.Type.AssemblyQualifiedName`, which gives the name syntax). A nested type's enclosing type is
/// recorded in the NestedClass table (ECMA-335 4th ed, II.22.32), not in its own row, so the row's
/// namespace and name alone give only `Inner`. `None` for a token that names no type, and for a
/// nesting cycle, which only malformed metadata can hold.
pub(crate) fn dotnet_type_name(assembly: &Assembly<'_>, token: Token) -> Option<alloc::boxed::Box<str>> {
    assembly.type_full_name(token).map(String::into_boxed_str)
}

/// The type `token` names, as the keys of a dispatch table and the names of interfaces compare it: its full name with the types around it,
/// and its assembly's before that where the build tells it from another's ([`Assembly::qualifier`]). `None` for a token that names no type.
fn identified_type_name(assembly: &Assembly<'_>, token: Token) -> Option<String> {
    crate::generics::type_def_full_name(assembly, token)
}

/// Resolves an assembly's `call` and `ldstr` tokens against its metadata.
///
/// `Clone` so one monomorphized body can be lowered under its own instantiation without rebuilding
/// the references, the rid map and the box-target set -- see [`Self::with_type_arguments`].
#[derive(Clone)]
pub struct MetadataResolver<'a> {
    assembly: &'a Assembly<'a>,
    /// The type owning each `MethodDef` of [`Self::assembly`], read once. Resolving a method token
    /// reads a definition's declaring type from it, where [`Assembly::resolve_method`] walks the
    /// TypeDef table for each one -- which, asked for every call in a class library, was the larger
    /// part of lowering it.
    method_owners: MethodOwners<'a>,
    /// The REFERENCED assemblies, in reference order, for cross-assembly vtable-slot agreement:
    /// with them, a type extending a referenced base numbers its slots INCLUDING the base's
    /// inherited virtuals (as the referenced assembly itself numbers them), and a `callvirt` on a
    /// `MemberRef` resolves to that shared slot. Without any, numbering stays this-assembly-relative
    /// (self-consistent, but a referenced type's virtual dispatched on a this-assembly object
    /// static-devirtualizes). Resolution is BY NAME, first reference wins -- the same order the
    /// build was handed the assemblies (corlib first by convention).
    references: Vec<&'a Assembly<'a>>,
    /// For module lowering: each callee's `MethodDef` rid paired with its function index in
    /// the module. Empty for single-method lowering, where a call keeps its rid (a one-
    /// function lowering does not dispatch internal calls anyway).
    rid_to_index: Vec<(u32, u32)>,
    /// The CALLER's [`Self::rid_to_index`] while this resolver is rebased, and empty otherwise: how a
    /// body lowered out of another assembly names a method of the assembly its type arguments were
    /// written in -- a struct argument's own override, which a constrained call on that argument
    /// calls directly, on the value (ECMA-335 4th ed, III.2.1).
    argument_rid_to_index: Vec<(u32, u32)>,
    /// The type arguments in force while lowering ONE monomorphized body -- `[I4]` while lowering
    /// `Box<int>`'s copy of `Box`1`'s methods. Empty for every ordinary body, which is what keeps
    /// the non-generic path byte-identical.
    type_arguments: Vec<SigType>,
    /// The SAME arguments, re-expressed by [`caller_resolved_arguments`] so that reading them does
    /// not depend on which assembly reads them -- what a LAYOUT substitutes, where
    /// [`Self::type_arguments`] is what an IDENTITY substitutes.
    ///
    /// **TWO LISTS BECAUSE ONE LIST ANSWERS TWO QUESTIONS AND THEY WANT DIFFERENT ANSWERS.** A
    /// caller's `MyEnum` is its underlying integer for a SIZE and is emphatically not
    /// `System.Int32` for a NAME. Equal to `type_arguments` for every ordinary body and for every
    /// argument that names nothing, which is what keeps the non-generic path byte-identical.
    layout_arguments: Vec<SigType>,
    /// The assembly the type ARGUMENTS are written in, when it is not [`Self::assembly`] -- set only
    /// by [`Self::rebased_on_reference`], where `assembly` becomes the definition's OWNER while the
    /// arguments remain the CALLER's. `None` everywhere else, which is every ordinary resolver.
    argument_assembly: Option<&'a Assembly<'a>>,
    /// The reference list that goes WITH [`Self::argument_assembly`] -- the caller's own, untruncated.
    ///
    /// **A WORLD IS AN ASSEMBLY *AND* ITS REFERENCES, AND CARRYING ONLY THE FIRST HALF IS WHAT MADE
    /// THE GENERIC STATIC BAND UNREADABLE FROM A REBASED VIEW.** `rebased_on_reference` truncates
    /// `references` to the owner's own (`[..ordinal]`), which is right for reading the owner's CIL
    /// and wrong for anything that has to be read back in the caller's world -- the band is numbered
    /// against the MODULE's region, so it needs the module's list to find that region's base at all.
    /// `None` everywhere else, which is every ordinary resolver.
    argument_references: Option<Vec<&'a Assembly<'a>>>,
    /// The METHOD type arguments in force while lowering a generic method's monomorphized body --
    /// what `!!n` substitutes to. Separate from `type_arguments` because the two axes are separate:
    /// `Pick<int>` called inside `Box<string>` resolves `!!0` to `int` and `!0` to `string`, and one
    /// list would answer the same for both.
    method_arguments: Vec<SigType>,
    /// Only a library method with named caller arguments needs a separate layout.
    method_layout_arguments: Option<Vec<SigType>>,
    /// The function index of the planned body being lowered, or `None` for any other body. A call in it
    /// can name a generic method at the body's own type parameters (`Inner<!!0>` in `Outer<T>`), and
    /// one such row means `Inner<int>` in one planned body and `Inner<string>` in another.
    planned_body: Option<u32>,
    /// Substitution confined to a copy of a class library Activator template.
    activation: Option<Box<activation::Substitution>>,
    /// The monomorphized bodies this module emits, keyed by `(instantiation, method, parameters)`.
    ///
    /// **THE RESOLVER MUST ALREADY HOLD THIS WHEN IT ANSWERS A CALL**, because the reachability
    /// walk discovers a monomorphized body the ordinary way -- through the `Inst::Call` this map
    /// produces. Empty for every ordinary build, and an empty plan answers nothing, which is what
    /// keeps the non-generic path byte-identical.
    mono: crate::generics::MonoPlan,
    /// Sorted interface tags with a closed vector helper in the caller's plan.
    /// The same helpers serve bodies lowered from a referenced assembly.
    vector_methods: Vec<u32>,
    /// Every type token this assembly's own code takes a `box` of, deduplicated -- the bound on
    /// [`Self::unbox_accepted_handles`].
    ///
    /// **THIS EXISTS BECAUSE THE UNBOUNDED SET COSTS 21 KB AN IMAGE.** An unbox's accepted set has
    /// to admit the enum/underlying interchange, and naming every type that could interchange drags
    /// each one's DESCRIPTOR -- and a descriptor drags its whole VTABLE (the mechanism the generics
    /// spike measured: a `long`+`double` step cost +25,272 B of which only +8,020 was specializations).
    /// Enumerating ~20 candidates per unbox site grew every image 19%, `hello` included, because
    /// corlib's own bodies unbox. A box target already has a descriptor -- boxing it laid one -- so
    /// bounding the set this way costs compares instead of vtables.
    box_target_tokens: Vec<Token>,
    /// Type specifications named by `ldtoken` in this assembly.
    type_literals: Vec<Token>,
    /// A separately linked library can receive boxes created by a later assembly.
    linked_library: bool,
    /// Core library field token for Thread._isBackground.
    background_field: Option<Token>,
    /// This build is a program's object that lays the `catch` matchers, so the program's own clauses whose list of
    /// classes is long call the matcher for their class ([`Self::program_clause_matcher_tag`]).
    catch_matchers: bool,
    exception_tests: Option<alloc::rc::Rc<crate::cil::ExceptionTests>>,
    /// Primitive and enum box descriptors resolved from planned bodies or carried from a caller.
    /// Caller handles retain the argument-world mark until the body's identities are rebased.
    resolved_box_targets: Vec<BoxTarget>,
    /// The initialization thunk of each type demanding precise timing, as `(TypeDef row, function
    /// index)`. Empty for an eager build, and empty answers nothing -- which is what keeps every
    /// image with no such type byte-identical.
    ///
    /// **THIS HAS TO BE ATTACHED BEFORE ANY BODY IS LOWERED**, for the reason
    /// [`Self::with_monomorphized`] gives at greater length: a trigger site emits a `Call` to this
    /// index, and a resolver handed the map late emits no call, leaving a site that reads the
    /// uninitialized field and answers from zeroed storage.
    type_init_thunks: Vec<(u32, u32)>,
    /// The CALLER's [`Self::type_init_thunks`] while this resolver is rebased, and empty otherwise:
    /// how a body lowered out of another assembly runs the initializer of a struct its type arguments
    /// name in the caller, before a constrained call on that struct calls the struct's own method, as
    /// .NET does (ECMA-335 4th ed I.8.9.5 names no trigger for an instance call).
    argument_type_init_thunks: Vec<(u32, u32)>,
    /// The initialization thunk of each generic INSTANTIATION whose definition declares a type
    /// initializer, as `(canonical instantiation spelling, function index)` -- keyed by spelling,
    /// like the plan and the static band, because one definition row stands for every instantiation.
    ///
    /// Carried across a rebase, unlike [`Self::type_init_thunks`]: a rebased body is lowered into the
    /// MODULE's function table, and these thunks and the band they guard are the module's.
    generic_type_init_thunks: Vec<(String, u32)>,
    /// Set while this resolver is REBASED: `assembly` is a REFERENCE of the module being emitted,
    /// not the module itself. See [`ReferenceOwner`].
    reference_owner: Option<ReferenceOwner>,
    /// [`Self::library_exceptions`], once a clause has asked.
    library_exceptions: OnceCell<Vec<LibraryException>>,
}

/// A constructed exception type that a library's own code makes ([`MetadataResolver::library_exceptions`]).
#[derive(Clone)]
struct LibraryException {
    /// Its canonical spelling.
    name: String,
    /// Each class above it: the place among the module's references of the assembly that declares it, its row there, and its spelling where
    /// it is a constructed type.
    above: Vec<(usize, u32, Option<String>)>,
}

/// The CALLER's view of the assembly a REBASED resolver reads -- what a body lowered from a
/// referenced assembly's own CIL needs in order to be spelled the way the emitting module spells
/// that assembly.
///
/// # Why a resolver is rebased at all
///
/// A cross-assembly monomorphized body lowers the OWNER's CIL into the CALLER's function table.
/// Every token in that CIL -- a field, a call, a string literal, a static -- is the owner's, so the
/// resolver reading it has to be over the OWNER. What it then MINTS, though, lands in the caller's
/// object: an own-assembly call would name a function index the caller does not have, an own-assembly
/// static would address the caller's region, and an own-assembly type identity would name whichever
/// of the caller's types happens to share that row. Each of those is a link that succeeds and a
/// program that answers wrong, which is why the three are corrected here rather than left to the
/// emitter to notice.
///
/// **THE ORDINAL IS THE CALLER'S, AND THE REFERENCES ARE THE OWNER'S OWN PREFIX.** A rebased
/// resolver is handed `caller.references[..ordinal]` -- the assemblies the owner itself was built
/// against, in the layering the reference list already encodes -- so an identity the owner resolves
/// through ITS references gets an ordinal that means the same assembly in the caller's list, and
/// needs no correction at all.
#[derive(Clone)]
pub(crate) struct ReferenceOwner {
    /// The owner's ordinal in the CALLER's reference list.
    ordinal: u8,
    /// The owner's own per-function symbol names, `MethodDef`-rid indexed -- exactly the names its
    /// own library object defines (`build::library_symbol_names`), so a call OUT of a rebased body
    /// names a symbol that exists rather than one derived a second way.
    ///
    /// `None` at a rid whose body that object does NOT carry -- an open generic definition's
    /// methods, which its own lowering skips and leaves as a `stub()` that RETURNS. Naming one
    /// would be a call that links and answers zero.
    symbols: Vec<Option<alloc::string::String>>,
    /// The closed types for which the image compiling this body provides a descriptor, by their handles.
    described_types: Vec<TypeHandle>,
}

impl ReferenceOwner {
    /// The caller-side view of an owner at `ordinal` whose own object defines `symbols`.
    pub(crate) fn new(ordinal: u8, symbols: Vec<Option<alloc::string::String>>) -> ReferenceOwner {
        ReferenceOwner { ordinal, symbols, described_types: Vec::new() }
    }
}

/// The types that may be boxed or named by a type literal in this assembly.
fn body_type_operands(assembly: &Assembly) -> (Vec<Token>, Vec<Token>) {
    let mut boxed = Vec::new();
    let mut literals = Vec::new();
    for type_def in assembly.type_defs() {
        for method in type_def.methods() {
            let Some(body) = method.body() else {
                continue;
            };
            for inst in body.code.iter() {
                if let Operand::Token(token) = inst.operand {
                    match inst.opcode {
                        Opcode::Box => boxed.push(token),
                        Opcode::Ldtoken if token.table() == table::TYPE_SPEC => literals.push(token),
                        _ => {}
                    }
                }
            }
        }
    }
    for tokens in [&mut boxed, &mut literals] {
        tokens.sort_unstable_by_key(|t| t.0);
        tokens.dedup_by_key(|t| t.0);
    }
    (boxed, literals)
}

/// A boxed primitive or enum descriptor and its exact primitive form for unbox compatibility.
/// Enum/underlying compatibility follows ECMA-335 4th ed I.8.5.2 and III.4.33.
#[derive(Clone, Copy)]
struct BoxTarget {
    handle: TypeHandle,
    normal_form: u8,
}

/// The primitive and enum boxes a planned body creates through `box !n` or `box !!n`
/// (ECMA-335 4th ed III.4.1).
/// Arguments are read in the module's world, while each body is read in its owner's world.
/// Primitive arguments can be encoded without type tokens (ECMA-335 4th ed II.23.2.12), so the
/// population carries descriptor handles and their unbox normal forms instead of tokens.
fn planned_box_targets(
    resolver: &MetadataResolver<'_>,
    plan: &crate::generics::MonoPlan,
) -> Vec<BoxTarget> {
    // The generic-parameter positions the body boxes: `!n` for type parameters and `!!n` for
    // method parameters (ECMA-335 4th ed II.9; VAR and MVAR encodings in II.23.2.12).
    let boxed_positions = |owner: &Assembly<'_>, rid: u32, method_level: bool| -> Vec<usize> {
        let Some(body) = owner.method(rid).and_then(|method| method.body()) else {
            return Vec::new();
        };
        body.code
            .iter()
            .filter_map(|inst| match (inst.opcode, &inst.operand) {
                (Opcode::Box, Operand::Token(token)) if token.table() == table::TYPE_SPEC => {
                    // `box Nullable<!n>` boxes the parameter's own type when the nullable has a
                    // value (ECMA-335 6th ed III.4.1), so it is counted as `box !n` is.
                    let boxed = owner.type_spec_signature(*token)?;
                    match nullable_argument(owner, &boxed).unwrap_or(&boxed) {
                        SigType::Var(n) if !method_level => Some(*n as usize),
                        SigType::MVar(n) if method_level => Some(*n as usize),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect()
    };
    let owner_of = |owner: crate::generics::BodyOwner| match owner {
        crate::generics::BodyOwner::Own => Some(resolver.assembly),
        crate::generics::BodyOwner::Reference(ordinal) => {
            resolver.references.get(usize::from(ordinal)).copied()
        }
    };
    let mut targets = Vec::new();
    let mut take = |arguments: &[SigType], positions: Vec<usize>| {
        targets.extend(positions.into_iter().filter_map(|position| {
            let (handle, normal_form) = match arguments.get(position)? {
                SigType::ValueType(token) => (
                    resolver.qualified_type_handle(*token),
                    unbox_normal_form(resolver.assembly, *token, resolver.references())?,
                ),
                signature => {
                    let (namespace, name) = primitive_sig_name(signature)?;
                    let primitive = primitive_sig_type(namespace, name)?;
                    (
                        resolver.primitive_box_handle(namespace, name)?,
                        sig_element_byte(&primitive),
                    )
                }
            };
            Some(BoxTarget { handle, normal_form })
        }));
    };
    for body in plan.bodies() {
        let Some(owner) = owner_of(body.owner) else {
            continue;
        };
        let positions = boxed_positions(owner, body.rid, false);
        if positions.is_empty() {
            continue;
        }
        let arguments = match &body.arguments {
            Some(arguments) => arguments.clone(),
            None => match resolver.assembly.type_spec_signature(body.spec) {
                Some(SigType::GenericInst { arguments, .. }) => arguments,
                _ => continue,
            },
        };
        take(&arguments, positions);
    }
    for body in plan.method_bodies() {
        let Some(owner) = owner_of(body.owner) else {
            continue;
        };
        let positions = boxed_positions(owner, body.rid, true);
        take(&body.arguments, positions);
    }
    // A module body's `box Nullable<X>` at a closed X boxes an X when the nullable has a value
    // (ECMA-335 6th ed III.4.1), so that X joins the population an unbox here can meet: a boxed
    // enum from a `Shade?` unboxes as its underlying integer (III.4.33, III.1.8.1.2.3), and a
    // boxed `int` from an `int?` as an enum over `int`.
    for &spec in &resolver.box_target_tokens {
        let Some(boxed) = resolver.assembly.type_spec_signature(spec) else { continue };
        if let Some(inner) = nullable_argument(resolver.assembly, &boxed)
            && !matches!(inner, SigType::Var(_) | SigType::MVar(_))
        {
            take(core::slice::from_ref(inner), alloc::vec![0]);
        }
    }
    targets.sort_unstable_by_key(|target| (target.handle.0, target.normal_form));
    targets.dedup_by_key(|target| (target.handle.0, target.normal_form));
    targets
}

/// The type argument of a `System.Nullable`1` instantiation, read in `assembly`; `None` for any
/// other signature.
fn nullable_argument<'s>(assembly: &Assembly<'_>, signature: &'s SigType) -> Option<&'s SigType> {
    let SigType::GenericInst { definition, arguments } = signature else { return None };
    let (SigType::Class(token) | SigType::ValueType(token)) = definition.as_ref() else {
        return None;
    };
    let name = assembly.type_token_name(*token)?;
    match arguments.as_slice() {
        [argument] if name.namespace == "System" && name.name == "Nullable`1" => Some(argument),
        _ => None,
    }
}

/// How a value type answers for the method a `constrained.` call names -- ECMA-335 4th ed III.2.1's
/// question, whether the type implements it. See [`MetadataResolver::value_type_implementation`].
enum ValueTypeImplementation<'a> {
    /// It does not: the method is `System.ValueType`'s, `System.Object`'s or `System.Enum`'s, so the
    /// value is boxed and the call dispatches on the box (ECMA-335 4th ed III.2.1).
    Inherited,
    /// It does, by a method it declares, in the assembly that declares it.
    Declared(&'a Assembly<'a>, Method<'a>),
    /// It does, and this is what its own interface table holds for the call.
    Dispatched(CallTarget),
    /// It does, or may, and nothing here names the implementation. Refuse the call to preserve the
    /// original value required by ECMA-335 4th ed III.2.1; boxing would lose receiver mutations.
    Unbound,
}

/// Whether `type_def`, read in `assembly`, is an enum: its immediate base is `System.Enum`
/// (ECMA-335 4th ed II.14.3).
fn extends_system_enum(assembly: &Assembly<'_>, type_def: &TypeDef<'_>) -> bool {
    assembly
        .type_token_name(type_def.extends())
        .is_some_and(|base| base.namespace == "System" && base.name == "Enum")
}

/// A method's function index in a module whose `(MethodDef rid, function index)` pairs are `map`,
/// or the rid itself when `map` is empty (a single-method lowering, where a call keeps its rid).
/// `None` for a rid the map does not hold.
fn index_of_rid(map: &[(u32, u32)], rid: u32) -> Option<u32> {
    if map.is_empty() {
        return Some(rid);
    }
    map.iter().find(|&&(r, _)| r == rid).map(|&(_, index)| index)
}

impl<'a> MetadataResolver<'a> {
    /// Wraps an assembly to resolve the tokens of a single method (no inter-method calls).
    #[must_use]
    pub fn new(assembly: &'a Assembly<'a>) -> MetadataResolver<'a> {
        let (box_target_tokens, type_literals) = body_type_operands(assembly);
        MetadataResolver {
            assembly,
            method_owners: assembly.method_owners(),
            references: Vec::new(),
            rid_to_index: Vec::new(),
            argument_rid_to_index: Vec::new(),
            type_arguments: Vec::new(),
            layout_arguments: Vec::new(),
            argument_assembly: None,
            argument_references: None,
            method_arguments: Vec::new(),
            method_layout_arguments: None,
            planned_body: None,
            activation: None,
            mono: crate::generics::MonoPlan::default(),
            vector_methods: Vec::new(),
            box_target_tokens,
            type_literals,
            linked_library: false,
            background_field: None,
            catch_matchers: false,
            exception_tests: None,
            resolved_box_targets: Vec::new(),
            type_init_thunks: Vec::new(),
            argument_type_init_thunks: Vec::new(),
            generic_type_init_thunks: Vec::new(),
            reference_owner: None,
            library_exceptions: OnceCell::new(),
        }
    }

    /// The assembly whose tokens this resolver reads -- the module being built, or, once
    /// [`rebased_on_reference`](Self::rebased_on_reference) has been applied, the REFERENCE whose
    /// CIL is being lowered into it.
    pub(crate) fn assembly(&self) -> &'a Assembly<'a> {
        self.assembly
    }

    pub(crate) fn with_linked_library(mut self, linked_library: bool) -> Self {
        self.linked_library = linked_library;
        if linked_library && self.assembly.is_core_library()
            && let Some(thread) = self.assembly.find_type("System.Threading", "Thread")
        {
            self.background_field = thread.fields().find(|f| {
                !f.is_static() && f.name() == Some("_isBackground")
                    && self.assembly.field_signature(f.token()) == Some(SigType::Boolean)
            }).map(|flag| flag.token());
        }
        self
    }

    /// Whether this build lays the `catch` matchers: a program's object does (`build::append_catch_matchers`).
    pub(crate) fn with_catch_matchers(mut self, catch_matchers: bool) -> Self {
        self.catch_matchers = catch_matchers;
        self
    }

    pub(crate) fn has_exception_filters(&self) -> bool {
        core::iter::once(self.assembly).chain(self.references.iter().copied()).any(|assembly| {
            assembly.type_defs().any(|ty| ty.methods().any(|method| {
                method.body().is_some_and(|body| body.handlers.iter()
                    .any(|h| matches!(h.kind, lamella_cil::EhKind::Filter { .. })))
            }))
        })
    }

    /// A caller's filter can observe a cleanup in a callee. Conversely,
    /// a catch in a library can stop the search before a caller's filter.
    /// A separately built library cannot know its eventual callers. Only
    /// the program can rule out a filter anywhere in the linked image.
    pub(crate) fn with_exception_tests(mut self, first: usize) -> Self {
        if self.linked_library || (self.catch_matchers && self.has_exception_filters()) {
            self.exception_tests = Some(alloc::rc::Rc::new(crate::cil::ExceptionTests::new(first)));
        }
        self
    }

    pub(crate) fn append_exception_tests(&self, functions: &mut Vec<lamella_ir::Function>) {
        if let Some(tests) = &self.exception_tests {
            tests.append_to(functions);
        }
    }

    /// This resolver READING the reference at `ordinal` instead of the module being built, for
    /// lowering that reference's own CIL into this module -- see [`ReferenceOwner`].
    ///
    /// **THE REFERENCE LIST IS TRUNCATED TO THE OWNER'S OWN**, `references[..ordinal]`: the lcsc
    /// layering the list already encodes says a reference resolves against the ones BEFORE it, which
    /// is exactly the list the owner's own library build was handed. That is what makes an identity
    /// the owner resolves through ITS references need no correction -- the same ordinal names the
    /// same assembly on both sides. Handing it the whole list instead would let the owner "resolve"
    /// a name through an assembly it was never built against, and resolve it to a DIFFERENT type
    /// than its own build did.
    ///
    /// The monomorphization plan is CARRIED, because it is keyed by canonical spelling and a
    /// spelling is assembly-independent; `rid_to_index` and the init-thunk indices are DROPPED,
    /// because both are this-module indices and the owner's rows do not occupy them. The CALLER's
    /// `rid_to_index` and init thunks are kept apart, as [`Self::argument_rid_to_index`] and
    /// [`Self::argument_type_init_thunks`], for the one call a rebased body makes to the caller's own
    /// code: a constrained call on a struct argument that implements the method itself, which calls
    /// it directly on the value (ECMA-335 4th ed III.2.1). Its initialization check uses the caller's
    /// thunk indices.
    ///
    /// `None` when `ordinal` names no attached reference -- a plan built against a different
    /// reference list than the one being consumed, which is a wrong bind rather than a lookup miss.
    pub(crate) fn rebased_on_reference(
        &self,
        ordinal: u8,
        symbols: Vec<Option<alloc::string::String>>,
    ) -> Option<MetadataResolver<'a>> {
        let owner = *self.references.get(usize::from(ordinal))?;
        let (box_target_tokens, type_literals) = body_type_operands(owner);
        let mut reference_owner = ReferenceOwner::new(ordinal, symbols);
        if !type_literals.is_empty() {
            reference_owner.described_types =
                self.instantiation_descriptors().into_iter().map(|meta| meta.handle).collect();
        }
        // Resolve caller tokens before changing assemblies. These descriptors already name the
        // caller's types, so rebase_identities must remove their mark without remapping their rows.
        let mut resolved_box_targets: Vec<_> = self
            .box_target_tokens
            .iter()
            .filter_map(|token| {
                Some(BoxTarget {
                    handle: self.qualified_type_handle(*token),
                    normal_form: unbox_normal_form(self.assembly, *token, self.references())?,
                })
            })
            .chain(self.resolved_box_targets.iter().copied())
            .map(|target| BoxTarget {
                handle: TypeHandle(target.handle.0 | ARGUMENT_WORLD_BIT),
                ..target
            })
            .collect();
        resolved_box_targets.sort_unstable_by_key(|target| (target.handle.0, target.normal_form));
        resolved_box_targets.dedup_by_key(|target| (target.handle.0, target.normal_form));
        Some(MetadataResolver {
            assembly: owner,
            method_owners: owner.method_owners(),
            references: self.references[..usize::from(ordinal)].to_vec(),
            rid_to_index: Vec::new(),
            argument_rid_to_index: self.rid_to_index.clone(),
            type_arguments: Vec::new(),
            layout_arguments: Vec::new(),
            argument_assembly: Some(self.assembly),
            argument_references: Some(self.references.clone()),
            method_arguments: Vec::new(),
            method_layout_arguments: None,
            planned_body: None,
            activation: None,
            mono: self.mono.clone(),
            vector_methods: self.vector_methods.clone(),
            box_target_tokens,
            type_literals,
            linked_library: self.linked_library,
            background_field: None,
            catch_matchers: self.catch_matchers,
            exception_tests: self.exception_tests.clone(),
            resolved_box_targets,
            type_init_thunks: Vec::new(),
            argument_type_init_thunks: self.type_init_thunks.clone(),
            generic_type_init_thunks: self.generic_type_init_thunks.clone(),
            reference_owner: Some(reference_owner),
            library_exceptions: self.library_exceptions.clone(),
        })
    }

    /// The initialization thunks a lowering may call at a trigger site, as `(TypeDef row, function
    /// index)` -- see [`type_init_types`] for which types get one and why the relaxed ones do not.
    ///
    /// **ATTACH BEFORE LOWERING ANY BODY.** A resolver without this answers `None` everywhere, which
    /// is the eager tier's behavior: correct only while something else runs the initializers.
    #[must_use]
    pub fn with_type_init_thunks(mut self, thunks: Vec<(u32, u32)>) -> MetadataResolver<'a> {
        self.type_init_thunks = thunks;
        self
    }

    /// The initialization thunks of the generic instantiations, as `(canonical instantiation
    /// spelling, function index)` -- see [`generic_type_init_types`]. Attached before lowering, for
    /// the reason [`Self::with_type_init_thunks`] gives.
    #[must_use]
    pub fn with_generic_type_init_thunks(mut self, thunks: Vec<(String, u32)>) -> MetadataResolver<'a> {
        self.generic_type_init_thunks = thunks;
        self
    }

    /// Attaches a referenced assembly (corlib, or a further library), enabling cross-assembly slot
    /// numbering: inherited referenced-base virtuals occupy their referenced-assembly slots (filled
    /// with extern entries a library object exports), and `virtual_slot` resolves a `MemberRef`
    /// against that numbering. Repeated calls APPEND -- references resolve by name in the order
    /// attached.
    #[must_use]
    pub fn with_reference(mut self, reference: &'a Assembly<'a>) -> MetadataResolver<'a> {
        self.references.push(reference);
        self
    }

    /// The type arguments in force while lowering one monomorphized body.
    ///
    /// **THIS IS WHAT MAKES A MONOMORPHIZED BODY DIFFER FROM THE DEFINITION'S, AND IT CANNOT COME
    /// FROM THE TOKEN.** Inside `Box`1`'s own body a field access names its field by a plain `Field`
    /// token whose signature is `!0` -- there is no `TypeSpec` anywhere to decode, because the
    /// definition is talking about ITSELF. The instantiation is CONTEXT a caller supplies, not
    /// information the metadata carries at that point. (A field access from OUTSIDE, on
    /// `Box<int>`, does carry a TypeSpec parent, and that path is separate and already works.)
    ///
    /// Empty by default, which is exactly right for every non-generic body: a resolver with no
    /// arguments substitutes nothing, so the ordinary path is untouched.
    #[must_use]
    pub fn with_type_arguments(mut self, arguments: Vec<SigType>) -> MetadataResolver<'a> {
        self.layout_arguments.clone_from(&arguments);
        self.type_arguments = arguments;
        self
    }

    /// The LAYOUT reading of the arguments already in force, when it differs from the identity one.
    ///
    /// **THIS EXISTS BECAUSE A CROSS-ASSEMBLY BODY READS ITS ARGUMENTS IN THE WRONG WORLD
    /// OTHERWISE.** A monomorphized body declared next door is lowered under a resolver over its
    /// OWNER, and a type argument is a token of the CALLER's -- so a `ValueType` argument's width,
    /// field offsets and trace map get read from the owner's tables at the caller's row number,
    /// which is a real, unrelated type. [`caller_resolved_arguments`] re-expresses the arguments so
    /// no such read can happen, and this is where the result goes.
    ///
    /// **IT DOES NOT TOUCH [`Self::type_arguments`], AND THAT IS THE POINT.** The identity path
    /// (`closed_spec_signature` and everything that spells) must keep the argument the caller
    /// WROTE, or two instantiations collapse under one tag.
    #[must_use]
    pub fn with_layout_arguments(mut self, arguments: Vec<SigType>) -> MetadataResolver<'a> {
        self.layout_arguments = arguments;
        self
    }

    /// The assembly a TYPE ARGUMENT is written in, which is not always the one being read.
    ///
    /// For an ordinary resolver these are the same assembly. For one
    /// [`rebased_on_reference`](Self::rebased_on_reference) onto a definition's owner they are not:
    /// `self.assembly` becomes the OWNER and the arguments stay the CALLER's, which is the whole
    /// hazard this family exists to close.
    pub(crate) fn argument_world(&self) -> &'a Assembly<'a> {
        self.argument_assembly.unwrap_or(self.assembly)
    }

    /// The reference list of the world [`Self::argument_world`] names -- the other half of it.
    ///
    /// For an ordinary resolver this is just `references`. For a rebased one it is the CALLER's
    /// full list rather than the owner's truncated one, which is what lets a lookup keyed to the
    /// module (the generic static band) be answered from inside a body lowered next door, and what
    /// resolves a type argument's token wherever a layout reads one: [`Self::caller_resolved`],
    /// [`Self::slot_type`] and every layout site that may meet a marked token.
    pub(crate) fn argument_world_references(&self) -> &[&'a Assembly<'a>] {
        self.argument_references
            .as_deref()
            .unwrap_or(&self.references)
    }

    /// `arguments` re-expressed for LAYOUT by [`caller_resolved_arguments`]: resolved in
    /// [`Self::argument_world`], through that world's own references.
    ///
    /// The two travel together because a type argument's token is read in the assembly that wrote
    /// it, and only that assembly's reference list can resolve it there: a token is scoped to the
    /// metadata binary that holds it (ECMA-335 4th ed, I.9.2.1), and a type token in a signature is a
    /// row of that module's TypeDef, TypeRef or TypeSpec table (II.23.2.8). A rebased resolver's own
    /// `references` are the OWNER's, and the owner need not reference what the caller does: a
    /// program's `TimeSpan?` closes the class library's `Nullable<T>` over the program's TypeRef
    /// to `System.TimeSpan`, and the class library itself references nothing.
    fn caller_resolved(&self, arguments: &[SigType]) -> Option<Vec<SigType>> {
        caller_resolved_arguments(
            arguments,
            self.argument_world(),
            self.argument_world_references(),
        )
    }

    /// The arguments of the instantiation a `TypeSpec` of [`Self::assembly`] names, in their LAYOUT
    /// reading. `closed` is the same spec's identity reading, as [`Self::instantiated_parent`]
    /// returns it.
    ///
    /// **IN A BODY READ OUT OF ANOTHER ASSEMBLY, ONLY THE ARGUMENTS IN FORCE ARE THE CALLER's; THE
    /// SPEC's OWN TOKENS ARE THE OWNER's.** The class library's `Dictionary<TKey, TValue>` walks its
    /// source through `IEnumerator<KeyValuePair<TKey, TValue>>`: the `KeyValuePair` row is the class
    /// library's, and only `TKey` and `TValue` are the caller's. So the spec's open arguments are
    /// closed over [`Self::layout_arguments`], which [`caller_resolved_arguments`] has already
    /// re-expressed in the caller's world: each of the caller's tokens arrives marked, and each of
    /// the owner's stays unmarked and is read in the owner. Marking the closed spelling instead would
    /// mark the owner's tokens as the caller's too, and read in the caller's tables such a row names
    /// nothing or an unrelated type.
    ///
    /// A resolver that is not rebased reads a `TypeSpec` of its own assembly, every token of which the
    /// caller wrote, so it re-expresses `closed` as it always has.
    fn laid_out_spec_arguments(&self, spec: Token, closed: &[SigType]) -> Option<Vec<SigType>> {
        if self.argument_assembly.is_none() {
            return self.caller_resolved(closed);
        }
        let SigType::GenericInst { arguments, .. } = self.assembly.type_spec_signature(spec)? else {
            return None;
        };
        if self.layout_arguments.is_empty() {
            return Some(arguments);
        }
        arguments
            .iter()
            .map(|argument| crate::generics::substitute_sig(argument, &self.layout_arguments))
            .collect()
    }

    /// The canonical spelling of the instantiation a `TypeSpec` of [`Self::assembly`] names, closed
    /// over the type arguments in force -- the key the plan, the static band and the generic
    /// initialization thunks are all looked up by. A body of the generic definition spells its own
    /// type open (`Cmp`1[!0]`), so the arguments are closed before the name is spelled.
    ///
    /// **EACH SIDE IS DECODED IN ITS OWN WORLD AND COMPOSED AFTER, WHICH IS WHY THE OPEN SIGNATURE
    /// IS HANDED OVER RATHER THAN A SUBSTITUTED ONE.** The `TypeSpec` is the OWNER's -- an owner's
    /// body spells its own parent -- while the arguments are the CALLER's, because the caller is what
    /// spelled the instantiation. Substituting first and spelling second reads both through ONE
    /// assembly, and the wrong side then gets a name out of the other's tables:
    /// `EqualityComparer`1[System.Type]` closes to a corlib definition holding a MODULE `TypeRef`, and
    /// the corlib has no `TypeRef` table at all. `spell_sig_across` exists for exactly this pair and
    /// is `spell_sig` byte for byte when the two worlds are the same.
    fn closed_instantiation_name(&self, spec: Token) -> Option<String> {
        let signature = self.assembly.type_spec_signature(spec)?;
        crate::generics::spell_sig_across_with_methods(
            self.assembly,
            self.argument_world(),
            &signature,
            &self.type_arguments,
            &self.method_arguments,
        )
        .or_else(|| {
            crate::generics::spell_sig(self.assembly, &signature)
        })
    }

    fn closed_type_init_thunk(&self, name: &str) -> Option<crate::cil::TypeInitThunk> {
        self.generic_type_init_thunks
            .iter()
            .find(|(instantiation, _)| instantiation == name)
            .map(|(_, index)| crate::cil::TypeInitThunk::Local(*index))
    }

    /// The thunk owed to the static method at `index` when no call site can ask for it: an indirect
    /// call has no method token there, and the startup's call of the entry point and a call from
    /// outside the program stand in no method. Recover the declaring type from the body instead.
    pub(crate) fn addressed_static_init(&self, index: u32) -> Option<crate::cil::TypeInitThunk> {
        use crate::cil::{InitTrigger, TypeInitThunk};
        use crate::generics::BodyOwner;

        let (owner, rid, closed) = if let Some(body) = self.mono.bodies().iter().find(|b| b.index == index) {
            (body.owner, body.rid, Some(body.instantiation.as_ref()))
        } else if let Some(body) = self.mono.method_bodies().iter().find(|b| b.index == index) {
            (body.owner, body.rid, body.constructed.as_deref())
        } else {
            (BodyOwner::Own, index, None)
        };
        let assembly = match owner {
            BodyOwner::Own => self.assembly,
            BodyOwner::Reference(n) => *self.references.get(usize::from(n))?,
        };
        let method = assembly.method(rid)?;
        if !method.is_static() || method.name() == Some(".cctor") {
            return None;
        }
        let ty = assembly.method_def_owner(method.token())?;
        if ty.is_before_field_init() {
            return None;
        }
        if let Some(name) = closed {
            return self.closed_type_init_thunk(name);
        }
        match owner {
            BodyOwner::Own => self.type_init_thunk(&Operand::Token(method.token()), InitTrigger::Method),
            BodyOwner::Reference(_) => cross_assembly_type_init(assembly, &ty)
                .map(|(_, symbol)| TypeInitThunk::Extern(symbol)),
        }
    }

    /// Selects the precise initializer for a struct's own instance method, including methods
    /// reached through a box (ECMA-335 6th ed I.8.9.5). A constructed struct has its own thunk.
    pub(crate) fn instance_method_init(
        &self,
        method: &Method<'_>,
        closed_type: Option<&str>,
    ) -> Option<crate::cil::TypeInitThunk> {
        if method.is_static() || method.name() == Some(".ctor") {
            return None;
        }
        let owner = self.method_owners.owner_of(method.token())?;
        if !owner.is_value_type() || owner.is_before_field_init() {
            return None;
        }
        match closed_type {
            Some(name) => self.closed_type_init_thunk(name),
            None => self.type_init_thunk(
                &Operand::Token(owner.token()),
                crate::cil::InitTrigger::ValueTypeCall,
            ),
        }
    }

    /// Whether the generic type that `spec` instantiates is marked `beforefieldinit`. A type
    /// parameter that stands for an instantiation is read as its argument.
    fn instantiates_before_field_init(&self, spec: Token) -> bool {
        let definition = |signature: &SigType| match signature {
            SigType::GenericInst { definition, .. } => match **definition {
                SigType::Class(token) | SigType::ValueType(token) => Some(token),
                _ => None,
            },
            _ => None,
        };
        let named = self.assembly.type_spec_signature(spec).as_ref().and_then(definition);
        let declared = match named {
            Some(token) => resolve_value_type_def(self.assembly, token, &self.references),
            None => self.closed_type_parameter(spec).as_ref().and_then(definition).and_then(|token| {
                resolve_value_type_def(self.argument_world(), token, self.argument_world_references())
            }),
        };
        declared.is_some_and(|(_, type_def)| type_def.is_before_field_init())
    }

    /// The `TypeSpec` a type-initializer trigger site names, when the type it touches is a generic
    /// instantiation: a static field's parent, a static method's or constructor's parent, or the
    /// `constrained.` operand itself. An ordinary instance call checks its declaring struct on
    /// method entry (ECMA-335 6th ed I.8.9.5). A site naming a plain type has no instantiation.
    fn instantiation_named(&self, token: Token, trigger: crate::cil::InitTrigger) -> Option<Token> {
        use crate::cil::InitTrigger;
        let spec = match trigger {
            InitTrigger::StaticField | InitTrigger::Method => {
                if token.table() != table::MEMBER_REF {
                    return None;
                }
                let member = self.assembly.member_ref(token.row())?;
                if trigger == InitTrigger::StaticField {
                    if !member.is_field() {
                        return None;
                    }
                } else {
                    let resolved = self.method_owners.resolve_method(token)?;
                    let is_static = resolved.signature.as_ref().is_some_and(|sig| !sig.has_this);
                    if resolved.name != Some(".ctor") && !is_static {
                        return None;
                    }
                }
                member.parent()
            }
            InitTrigger::ValueTypeCall => token,
        };
        (spec.table() == table::TYPE_SPEC).then_some(spec)
    }

    /// The METHOD type arguments in force while lowering one generic method's monomorphized body --
    /// what `!!n` resolves to. The twin of [`with_type_arguments`](Self::with_type_arguments), and
    /// separate for the reason the field is: the two axes are indexed independently, so a body
    /// inside `Box<string>` calling `Pick<int>` needs both lists and one would collapse them.
    #[must_use]
    pub fn with_method_arguments(mut self, arguments: Vec<SigType>) -> MetadataResolver<'a> {
        self.method_arguments = arguments;
        self.method_layout_arguments = None;
        self
    }

    pub(crate) fn with_method_layout_arguments(mut self, layouts: Vec<SigType>) -> Self {
        self.method_layout_arguments = Some(layouts);
        self
    }

    /// Says that the body being lowered is the planned one at function index `index`, so that a call in
    /// it of a generic method at the body's own type parameters binds to the body for its arguments.
    /// It goes with [`with_type_arguments`](Self::with_type_arguments) and
    /// [`with_method_arguments`](Self::with_method_arguments), which give what the parameters are there.
    #[must_use]
    pub fn with_planned_body(mut self, index: u32) -> MetadataResolver<'a> {
        self.planned_body = Some(index);
        self
    }

    /// Attaches the module's [`MonoPlan`](crate::generics::MonoPlan), so a call on a generic
    /// instantiation binds to the monomorphized body's function index.
    ///
    /// **THIS HAS TO BE ATTACHED BEFORE ANY BODY IS LOWERED, NOT AFTER.** The reachability walk
    /// finds a monomorphized body through the `Inst::Call` this map produces, so a resolver handed
    /// the plan late answers `None` to every instantiated call and the walk never learns those
    /// bodies exist. Collect, assign indices, THEN walk.
    #[must_use]
    pub fn with_monomorphized(mut self, plan: crate::generics::MonoPlan) -> MetadataResolver<'a> {
        self.resolved_box_targets = planned_box_targets(&self, &plan);
        self.mono = plan;
        self.vector_methods.clear();
        self
    }

    #[cfg(any(feature = "arm32", feature = "riscv32", feature = "wasm"))]
    pub(crate) fn with_vector_methods(mut self, routes: &alloc::collections::BTreeMap<u32, u32>) -> Self {
        self.vector_methods = routes.keys().copied().collect();
        self
    }

    /// The plan this resolver carries, for the passes that must number STATICS the same way the
    /// lowering reads them -- see [`constructed_statics`]. Handing the plan back rather than
    /// cloning it into a second holder is the point: two copies is how the emitter and the
    /// collector come to disagree about a slot.
    #[must_use]
    pub(crate) fn monomorphized(&self) -> &crate::generics::MonoPlan {
        &self.mono
    }

    /// How a call to a method THIS resolver's assembly declares is named -- the module's own
    /// function index, or, when the resolver is REBASED, an extern to the symbol the owner's own
    /// object defines.
    ///
    /// **THE REBASED ANSWER IS THE ONE THAT PREVENTS A LINK THAT MEANS SOMETHING ELSE.** `rid`
    /// is a row of the OWNER's `MethodDef` table, so an `Internal` target would name whatever sits
    /// at that index in the CALLER's function table -- an unrelated method, or a `stub()` that
    /// returns, and both link.
    ///
    /// **NAMED FROM THE OWNER'S OWN NAMING, NOT FROM A SECOND DERIVATION.** A library exports an
    /// accessible method under [`extern_method_symbol`] and keeps every other one as
    /// `L<hash>.f<rid>`, with a demotion rule for a mangled name two methods share -- three rules a
    /// rebase spelling its own would have to keep agreeing with. `symbols` is that function's own
    /// output, so there is nothing to keep agreeing with. A rid past its end -- or one the owner's
    /// object carries no BODY for -- is a REFUSAL, for which see [`ReferenceOwner::symbols`].
    fn own_call_target(&self, rid: u32) -> Option<CallTarget> {
        match &self.reference_owner {
            Some(owner) => Some(CallTarget::External(
                owner.symbols.get(rid as usize)?.as_deref()?.into(),
            )),
            None => Some(CallTarget::Internal(self.function_index(rid).unwrap_or(rid))),
        }
    }

    /// Where a call to the array method at `token` goes when nothing it copies or stores is converted
    /// ([`crate::as_stored`]). `None` where the class library does not declare the method, or has no other for it.
    fn target_as_stored(&self, token: Token) -> Option<CallTarget> {
        let (_, owner, declaring) = self.method_home(self.assembly, token)?;
        if !owner.is_core_library() {
            return None;
        }
        let method = self.method_owners.resolve_method(token)?;
        let row = crate::as_stored::counterpart(&declaring, method.name?, method.signature.as_ref()?.parameters.len())?;
        if core::ptr::eq(owner, self.assembly) {
            return self.own_call_target(row);
        }
        Some(CallTarget::External(generic_body_symbol(owner, row)?.into()))
    }

    /// Sends each call in `body`, the body of `method`, that cannot convert an array element past the code that converts.
    pub(crate) fn mark_calls_as_stored(&self, method: &lamella_metadata::Method<'_>, body: &mut lamella_cil::MethodBodyImage) {
        let reaches = |token| self.resolve(&Operand::Token(token)).is_some();
        crate::as_stored::mark(self.assembly, method, body, &reaches);
    }

    /// A call on a generic INSTANTIATION resolved to the monomorphized body's function index, or
    /// `None` when this is not such a call or the plan does not carry that body.
    ///
    /// **THE RETURN TYPE IS SUBSTITUTED HERE AND THAT IS NOT A DETAIL.** A `MemberRef` on a
    /// `TypeSpec` carries the DEFINITION's signature, so `Box<int>::Get`'s return type arrives as
    /// `!0`. Typing the call from that gives the caller a result with no MIR type at all -- and
    /// `Box<string>::Get` would type identically, which is the same "two instantiations answer the
    /// same" hole the layout side had to close. It is closed with the CALL SITE's arguments, which
    /// the `TypeSpec` carries.
    ///
    /// **A result whose type does not resolve REFUSES rather than lowering untyped.** An untyped
    /// value is not a smaller version of a typed one; it is a hole the verifier cannot see into.
    fn monomorphized_call(&self, token: Token, signature: &MethodSig) -> Option<CallInfo> {
        if self.mono.is_empty() || token.table() != table::MEMBER_REF {
            return None;
        }
        let member = self.assembly.member_ref(token.row())?;
        let spec = member.parent();
        if spec.table() != table::TYPE_SPEC {
            return None;
        }
        let open = self.assembly.type_spec_signature(spec)?;
        let name = crate::generics::spell_sig_across_with_methods(
            self.assembly,
            self.argument_world(),
            &open,
            &self.type_arguments,
            &self.method_arguments,
        )?;
        let index = self.planned_member(&name, self.assembly, member.name()?, signature)?;
        if matches!(member.name(), Some("BeginInvoke" | "EndInvoke"))
            && self.mono.bodies().iter().any(|body| body.index == index && body.declaration_only)
        {
            return None;
        }
        let (_, _, arguments) = self.instantiated_parent(spec)?;
        self.monomorphized_call_info(index, signature, Some(spec), &arguments)
    }

    /// The planned body of the method `name` with `signature`, whose tokens are rows of `assembly`, for the constructed type spelled
    /// `instantiation`. The signature can be the definition's own or that of a call, which writes the definition's (ECMA-335 6th ed
    /// II.9.8).
    fn planned_member(
        &self,
        instantiation: &str,
        assembly: &Assembly<'_>,
        name: &str,
        signature: &MethodSig,
    ) -> Option<u32> {
        let spelled = crate::generics::SpelledSignature::of(assembly, signature)?;
        let references = self.argument_world_references();
        self.mono.index_of(instantiation, name, &spelled, &|body| {
            let owner = match body.owner {
                crate::generics::BodyOwner::Own => self.argument_world(),
                crate::generics::BodyOwner::Reference(ordinal) => references[usize::from(ordinal)],
            };
            let declared = owner.method(body.rid).and_then(|method| method.signature());
            let same = |one, other| one_type(references, (assembly, one), (owner, other));
            declared.is_some_and(|declared| crate::generics::same_types(signature, &declared, &same))
        })
    }

    /// [`Self::planned_member`] for a method that `assembly` declares.
    fn planned_method(
        &self,
        instantiation: &str,
        assembly: &Assembly<'_>,
        method: &Method<'_>,
    ) -> Option<u32> {
        self.planned_member(instantiation, assembly, method.name()?, &decodable_signature(method)?)
    }

    /// A call bound to a monomorphized body at `index`, typed for the caller: the shared tail of
    /// [`Self::monomorphized_call`] and [`Self::monomorphized_self_call`].
    ///
    /// **EXTRACTED RATHER THAN RESTATED, because the two differ only in HOW they find the
    /// instantiation and not in what they do with it.** One reads the arguments off a `TypeSpec`
    /// parent; the other is inside the definition and already holds them. Everything after that --
    /// the result substitution, the argument count, the target -- is one rule, and a second copy of
    /// it is how the result type comes to be substituted on one path and not the other.
    ///
    /// `arguments` are the instantiation's arguments in their identity reading: off the `TypeSpec`
    /// parent `spec` names, or, with `spec` `None`, the instantiation in force.
    fn monomorphized_call_info(
        &self,
        index: u32,
        signature: &MethodSig,
        spec: Option<Token>,
        arguments: &[SigType],
    ) -> Option<CallInfo> {
        let has_result = !matches!(signature.return_type, SigType::Void);
        let result_type = if has_result {
            let arguments = match spec {
                Some(spec) => self.laid_out_spec_arguments(spec, arguments)?,
                None => self.caller_resolved(arguments)?,
            };
            let closed = crate::generics::substitute_sig(&signature.return_type, &arguments)?;
            Some(self.slot_type(&closed)?)
        } else {
            None
        };
        Some(CallInfo {
            args: signature.parameters.len() + usize::from(signature.has_this),
            has_result,
            has_this: signature.has_this,
            result_type,
            target: CallTarget::Internal(index),
        })
    }

    /// An IN-BODY SIBLING CALL spelled as a bare `MethodDef` -- `Add` calling `Grow()` from inside
    /// `List<T>` -- bound to the monomorphized body for the instantiation in force.
    ///
    /// **A DEFINITION CALLING ITS OWN MEMBER NEED NOT NAME AN INSTANTIATION, AND THE TWO SPELLINGS
    /// ARE BOTH LEGAL.** csc and lcsc both emit a `MemberRef` parented by a
    /// `TypeSpec` over the type's own parameters, which [`Self::monomorphized_call`] resolves. An
    /// older lcsc emits the definition's own `MethodDef` row, which carries no instantiation at all
    /// -- the enclosing body supplies it. Without this arm that spelling reached `resolve_method`,
    /// bound to the OPEN definition's rid, and refused as `UnresolvedCall`.
    ///
    /// The key is built the way the `TypeSpec` path builds its own, through the SAME speller, so the
    /// two cannot disagree about the string the plan is holding: [`Self::instantiation_in_force`].
    fn monomorphized_self_call(&self, token: Token, signature: &MethodSig) -> Option<CallInfo> {
        if self.mono.is_empty() || token.table() != table::METHOD_DEF {
            return None;
        }
        let declaring = self.type_token_of(token)?;
        let name = self.instantiation_in_force(declaring)?;
        let method = self.method_owners.resolve_method(token)?;
        let index = self.planned_member(&name, self.assembly, method.name?, signature)?;
        self.monomorphized_call_info(index, signature, None, &self.type_arguments)
    }

    /// The canonical spelling of the generic type `declaring` instantiated over the type arguments
    /// in force: the instantiation a body lowered under those arguments belongs to, when the body
    /// names its own type by a bare `TypeDef` -- the declaring type over its own parameters
    /// (`` List`1<!0> ``), spelled with the arguments in force. `None` with no arguments in force.
    ///
    /// **THE ARITY GUARD IS WHAT KEEPS THIS FROM ANSWERING FOR A TYPE IT IS NOT ABOUT.** A
    /// non-generic type, or a generic type of a different arity, would spell a name no
    /// instantiation in force has -- but requiring the counts to match refuses it before a lookup
    /// rather than relying on a string not to collide.
    fn instantiation_in_force(&self, declaring: Token) -> Option<String> {
        if self.type_arguments.is_empty() || self.type_arity(declaring) != self.type_arguments.len()
        {
            return None;
        }
        let open = SigType::GenericInst {
            definition: alloc::boxed::Box::new(SigType::Class(declaring)),
            arguments: (0..self.type_arguments.len() as u32).map(SigType::Var).collect(),
        };
        crate::generics::spell_sig_across(
            self.assembly,
            self.argument_world(),
            &open,
            &self.type_arguments,
        )
    }

    /// How many generic parameters this assembly's `TypeDef` declares; 0 for a non-generic type.
    fn type_arity(&self, type_def: Token) -> usize {
        self.assembly
            .generic_params()
            .filter(|&(_, _, owner, _)| owner & 1 == 0 && (owner >> 1) == type_def.row())
            .count()
    }

    /// A `callvirt` on a GENERIC INTERFACE instantiation -- `` IBox`1<int32>::Get() `` -- typed for
    /// the caller, with a PLACEHOLDER target the itable routing replaces.
    ///
    /// **THERE IS NO BODY TO BIND HERE AND THAT IS THE DIFFERENCE FROM [`Self::monomorphized_call`].**
    /// That one binds `` Box`1[System.Int32]::Get `` to the monomorphized body the plan emits. An
    /// INTERFACE method is abstract: the receiver's itable is what answers it, so what this has to
    /// produce is a correctly TYPED call whose target is overridden by `Inst::CallInterface`. An
    /// abstract method's own rid is the same placeholder a non-generic interface call already uses.
    ///
    /// **THE RESULT TYPE IS SUBSTITUTED, for `monomorphized_call`'s reason.** The `MemberRef`
    /// carries the definition's signature (II.22.25), so `` IBox`1<int32>::Get ``'s return type
    /// arrives as `!0`; typing the call from that gives the caller an untyped result, and
    /// `IBox<string>` would type identically.
    ///
    /// **AN INTERFACE DECLARED NEXT DOOR RESOLVES HERE TOO, AND ITS PLACEHOLDER IS A SYMBOL RATHER
    /// THAN A RID** -- which is `IEnumerable<T>` arriving from a BCL rather than from the program.
    /// [`Self::instantiated_parent`] resolves the spec to the OWNER's `TypeDef`, so the interface
    /// has a name to be spelled by even though a `TypeSpec` carries none itself.
    ///
    /// **THE PLACEHOLDER MUST NOT BE [`Self::own_call_target`] THERE, AND THAT IS THE WHOLE
    /// JUDGEMENT.** `rid` indexes the OWNER's `MethodDef` table, so a this-assembly function index
    /// names whatever sits at that row HERE -- an unrelated method, and one that LINKS. The
    /// reference arm names the interface method's own extern symbol instead.
    ///
    /// **A BODY REBASED ONTO ITS OWNER TAKES THE SAME PLACEHOLDER.** It reads the interface's
    /// assembly as its own, but [`Self::own_call_target`] answers there from the symbols the owner
    /// exports, and those withhold every method of an open generic type. The corlib's
    /// `Dictionary<TKey, TValue>` calling through `IEqualityComparer<TKey>` is that shape.
    ///
    /// **A CALL WHOSE INTERFACE TAG DOES NOT COMPUTE IS REFUSED, BECAUSE EVERY PLACEHOLDER IS
    /// CALLABLE.** The itable routing replaces the instruction, so the ordinary path never calls
    /// the placeholder. But each one names a function that exists and returns -- the interface
    /// method's stub in the object that declares it -- so a call that fell through to a direct
    /// call would answer zero rather than fail to link.
    fn instantiated_interface_call(
        &self,
        token: Token,
        signature: &MethodSig,
    ) -> Option<CallInfo> {
        if token.table() != table::MEMBER_REF {
            return None;
        }
        let member = self.assembly.member_ref(token.row())?;
        let spec = member.parent();
        if spec.table() != table::TYPE_SPEC {
            return None;
        }
        let (owner, type_def, arguments) = self.instantiated_parent(spec)?;
        if !type_def.is_interface() {
            return None;
        }
        if self.interface_call_tag(&Operand::Token(token)).is_none() {
            return None;
        }
        let own = core::ptr::eq(owner, self.assembly);
        let rebased = own && self.reference_owner.is_some();
        let name = member.name()?;
        let key = param_key(
            self.assembly,
            signature.generic_param_count,
            &signature.parameters,
        );
        let declared = type_def.methods().find(|method| {
            method.name() == Some(name)
                && method.signature().is_some_and(|sig| {
                    param_key(owner, sig.generic_param_count, &sig.parameters) == key
                })
        })?;
        let rid = declared.rid();
        let has_result = !matches!(signature.return_type, SigType::Void);
        let result_type = if has_result {
            let arguments = self.laid_out_spec_arguments(spec, &arguments)?;
            let closed = crate::generics::substitute_sig(&signature.return_type, &arguments)?;
            Some(self.slot_type(&closed)?)
        } else {
            None
        };
        let target = if own && !rebased {
            self.own_call_target(rid)?
        } else {
            let named = symbol_type_name(owner, type_def.token());
            let declared = decodable_signature(&declared)?;
            CallTarget::External(method_symbol(&named, owner, name, &declared.parameters, &declared.return_type).into())
        };
        Some(CallInfo {
            args: signature.parameters.len() + usize::from(signature.has_this),
            has_result,
            has_this: signature.has_this,
            result_type,
            target,
        })
    }

    /// Binds a `constrained.` call on a constructed value type to its planned implementation,
    /// passing the original managed pointer without boxing (ECMA-335 4th ed III.2.1).
    ///
    /// The call site's declaration supplies the argument and result types; the struct supplies
    /// the target. Constructed member references retain the declaration's uninstantiated signature
    /// (ECMA-335 4th ed II.9.8), so resolution closes it using the call site's arguments. The plan
    /// identifies the implementation by its declaring type, name and parameter key.
    ///
    /// Interface selection gives MethodImpl entries precedence over name matching (ECMA-335
    /// 4th ed II.12.2 and II.22.27); a class virtual requires an override of its slot (II.10.3.1).
    /// Returns `None` if the constraint is not a value type, no implementation matches, or the plan
    /// has no body for it. The caller handles fallback dispatch and refusal.
    fn constrained_instantiation_call(&self, spec: Token, method: Token) -> Option<CallInfo> {
        let (owner, type_def, arguments) = self.instantiated_parent(spec)?;
        if !type_def.is_value_type() {
            return None;
        }
        let named = self.method_owners.resolve_method(method)?;
        let name = named.name?;
        let signature = named.signature.as_ref()?;
        let key = param_key(
            self.assembly,
            signature.generic_param_count,
            &signature.parameters,
        );
        let of_the_call = |candidate: &Method<'a>, key: &str| {
            candidate.is_virtual()
                && candidate.name() == Some(name)
                && decodable_signature(candidate).is_some_and(|sig| {
                    param_key(owner, sig.generic_param_count, &sig.parameters) == key
                })
        };
        let provided = match self.interface_call_tag(&Operand::Token(method)) {
            Some(tag) => {
                let explicit = type_def.method_impls().find_map(|(body, declaration)| {
                    let (_, implemented) =
                        self.explicit_interface_dispatch(owner, declaration, &arguments)?;
                    let is_meant = implemented.iter().any(|(each, _)| *each == tag);
                    (is_meant && body.table() == table::METHOD_DEF).then_some(body)
                });
                match explicit {
                    Some(body) => owner.method(body.row())?,
                    // `Equals(T)` of `IEquatable<T>` is `Equals(Pair<T>)` where the struct's row
                    // names `IEquatable<Pair<T>>`.
                    None => {
                        let key = self
                            .implicit_method_key(owner, type_def, &arguments, name, tag)
                            .unwrap_or(key);
                        type_def.methods().find(|candidate| of_the_call(candidate, &key))?
                    }
                }
            }
            None => type_def
                .methods()
                .find(|candidate| of_the_call(candidate, &key) && candidate.flags() & 0x0100 == 0)?,
        };
        let index = self.planned_method(&self.spelled_spec(spec)?, owner, &provided)?;
        let call = self.resolve(&Operand::Token(method))?;
        Some(CallInfo {
            args: signature.parameters.len() + 1,
            has_result: call.has_result,
            has_this: true,
            result_type: call.result_type,
            target: CallTarget::Internal(index),
        })
    }

    /// The key of the method of `type_def` that implements the interface method `name` with the dispatch
    /// tag `tag`, or `None` when no interface of the type declares it. `arguments` are the type's own.
    fn implicit_method_key(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
        name: &str,
        tag: u32,
    ) -> Option<String> {
        self.interface_closure(owner, type_def, arguments)
            .into_iter()
            .find_map(|(token, in_force, _)| {
                let (declaring, interface, identity) = self.interface_link(owner, token, &in_force)?;
                let row_arguments = key_arguments(owner, token, &[]);
                interface
                    .methods()
                    .filter(|method| method.name() == Some(name))
                    .filter_map(|method| decodable_signature(&method))
                    .find_map(|signature| {
                        self.interface_method_keys(
                            declaring,
                            &identity.type_name(),
                            name,
                            &signature,
                            &row_arguments,
                        )
                        .into_iter()
                        .find_map(|(each, key)| (each == tag).then_some(key))
                    })
            })
    }

    /// A `constrained.` call whose constraint is a type PARAMETER bound to a struct or an enum that
    /// implements the method itself, bound to that implementation and called on the byref, with no
    /// box: ECMA-335 4th ed III.2.1's case for a value type that implements the method. `None` when
    /// the operand is not bound to a named value type or the type does not implement the method --
    /// the call then boxes, III.2.1's case for a value type that does not -- and when nothing here
    /// names the implementation, which `constrained_implementation_unbound` then refuses.
    ///
    /// The implementation receives the original value, so changes to its fields persist. For
    /// `HasValue == true`, `Nullable<T>.ToString` returns `Value.ToString()` (ECMA-335 4th ed IV.7.1,
    /// library XML member `System.Nullable<T>.ToString`). The corlib's constrained call therefore
    /// lets a struct override update the nullable's stored value; boxing would update a copy.
    ///
    /// Which method that is: [`Self::value_type_implementation`]. A method the struct declares is
    /// called where the struct is declared: see [`Self::argument_method_target`].
    fn constrained_argument_call(&self, spec: Token, method: Token) -> Option<CallInfo> {
        self.implementation_call(self.argument_implementation(spec, method)?, method)
    }

    /// The direct call a `constrained.` call makes to `implementation`, the value type's own answer for
    /// `method` (the call's method token), on the byref: ECMA-335 4th ed III.2.1's case for a value
    /// type that implements the method. `None` where the type inherits the method, and where nothing
    /// here names the implementation or types its result.
    fn implementation_call(
        &self,
        implementation: ValueTypeImplementation<'a>,
        method: Token,
    ) -> Option<CallInfo> {
        let target = match implementation {
            ValueTypeImplementation::Declared(declaring, provided) => {
                self.argument_method_target(declaring, provided.rid())?
            }
            ValueTypeImplementation::Dispatched(target) => target,
            ValueTypeImplementation::Inherited | ValueTypeImplementation::Unbound => return None,
        };
        // A MethodSpec identifies its generic declaration (ECMA-335 4th ed II.22.29). Read the
        // parameter count there; resolve the instantiated call below to obtain its result type.
        let declared = if method.table() == table::METHOD_SPEC {
            self.assembly.method_spec_method(method)?
        } else {
            method
        };
        let named = self.method_owners.resolve_method(declared)?;
        let signature = named.signature.as_ref()?;
        let call = self.resolve(&Operand::Token(method))?;
        if call.has_result && call.result_type.is_none() {
            return None;
        }
        Some(CallInfo {
            args: signature.parameters.len() + 1,
            has_result: call.has_result,
            has_this: true,
            result_type: call.result_type,
            target,
        })
    }

    /// How the struct or enum a type-parameter operand `spec` is bound to answers for `method` (see
    /// [`Self::value_type_implementation`]); `None` when the operand is not bound to a named value
    /// type.
    ///
    /// Read where the argument was written: the identity list holds the token as that assembly
    /// spelled it, so it resolves there, through that assembly's references -- a token is scoped to
    /// the metadata binary that holds it (ECMA-335 4th ed, I.9.2.1; II.23.2.8 for a signature's).
    fn argument_implementation(
        &self,
        spec: Token,
        method: Token,
    ) -> Option<ValueTypeImplementation<'a>> {
        let SigType::ValueType(named) = self.closed_type_parameter(spec)? else {
            return None;
        };
        let (declaring, type_def) = resolve_value_type_def(
            self.argument_world(),
            named,
            self.argument_world_references(),
        )?;
        Some(self.value_type_implementation(declaring, type_def, method))
    }

    /// How the value type `type_def`, declared in `declaring`, answers for the method `method` a
    /// `constrained.` call names: ECMA-335 4th ed III.2.1 asks whether the type implements it.
    ///
    /// Interface calls use the type's interface table, as dispatch on a box would. MethodImpl
    /// entries take precedence over name matching (ECMA-335 4th ed II.12.2 and II.22.27).
    /// Constructed-interface signatures use the interface's arguments (II.9.8), and generic
    /// method instantiations use their MethodSpec arguments (II.22.29).
    ///
    /// Only a type this module lays out has its table in reach. `System.ValueType` declares no
    /// interfaces (ECMA-335 4th ed IV.7.1, library XML type `System.ValueType`), so a struct's
    /// interface implementation must be found on the struct. Refuse the call if it cannot be bound.
    /// Enums declare no methods or interfaces of their own and inherit from `System.Enum`
    /// (ECMA-335 4th ed II.14.3).
    ///
    /// **A CLASS VIRTUAL IS IMPLEMENTED ONLY BY AN OVERRIDE**: see [`Self::class_virtual_override`].
    fn value_type_implementation(
        &self,
        declaring: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        method: Token,
    ) -> ValueTypeImplementation<'a> {
        if let Some(tag) = self.interface_call_tag(&Operand::Token(method)) {
            if extends_system_enum(declaring, &type_def) {
                return ValueTypeImplementation::Inherited;
            }
            if !core::ptr::eq(declaring, self.assembly) || self.reference_owner.is_some() {
                return ValueTypeImplementation::Unbound;
            }
            let slots = self.vtable_methods(type_def);
            let entries = self.interface_entries(self.assembly, type_def, &slots, &[], &|rid| {
                self.function_index(rid)
            });
            return match entries.into_iter().find(|(entry, _)| *entry == tag) {
                Some((_, VtableEntry::Func(index))) => {
                    ValueTypeImplementation::Dispatched(CallTarget::Internal(index))
                }
                Some((_, VtableEntry::Extern(symbol))) => {
                    ValueTypeImplementation::Dispatched(CallTarget::External(symbol.into()))
                }
                Some((_, VtableEntry::Membership)) | None => ValueTypeImplementation::Unbound,
            };
        }
        match self.class_virtual_override(declaring, type_def, method) {
            Some(Some(provided)) => ValueTypeImplementation::Declared(declaring, provided),
            Some(None) => ValueTypeImplementation::Inherited,
            None => ValueTypeImplementation::Unbound,
        }
    }

    /// The override the value type `type_def`, declared in `declaring`, gives the class virtual
    /// `method` (`Object.ToString`, `ValueType.Equals`, ...): `Some(None)` when it gives none and
    /// inherits the method, `None` when that is not decided here -- the method does not resolve, or
    /// an explicit override (`MethodImpl`, ECMA-335 4th ed II.22.27) names a class method of that name
    /// and signature, or its declaration cannot be resolved.
    ///
    /// An override is a virtual method of the method's name and parameters that takes over the
    /// inherited slot, which a `newslot` one does not (ECMA-335 4th ed II.10.3.1), whatever interface
    /// it implements. A new slot leaves the inherited `Object.ToString` slot unchanged.
    /// That is the rule [`Self::vtable_methods`] numbers slots by, so a direct call and a box agree.
    fn class_virtual_override(
        &self,
        declaring: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        method: Token,
    ) -> Option<Option<Method<'a>>> {
        let target = self.method_owners.resolve_method(method)?;
        let name = target.name?;
        let signature = target.signature.as_ref()?;
        let key = param_key(
            self.assembly,
            signature.generic_param_count,
            &signature.parameters,
        );
        for (_, declaration) in type_def.method_impls() {
            let declared = declaring.resolve_method(declaration)?;
            if declared.name != Some(name) {
                continue;
            }
            let declared_signature = declared.signature.as_ref()?;
            if declared_signature.has_this != signature.has_this
                || declared_signature.explicit_this != signature.explicit_this
                || declared_signature.is_vararg != signature.is_vararg
                || param_key(
                    declaring,
                    declared_signature.generic_param_count,
                    &declared_signature.parameters,
                ) != key
                || param_key(
                    declaring,
                    0,
                    core::slice::from_ref(&declared_signature.return_type),
                ) != param_key(
                    self.assembly,
                    0,
                    core::slice::from_ref(&signature.return_type),
                )
            {
                continue;
            }
            // A MethodImpl names the declaration it implements (ECMA-335 4th ed II.22.27).
            // Resolve that declaration in its own assembly and reference list: an interface
            // method does not override a class virtual, even when their signatures match.
            let declaration_resolver =
                MetadataResolver::new(declaring).with_references(self.argument_world_references());
            let owner = declaration_resolver
                .method_home(declaring, declaration)
                .map(|(_, _, owner)| owner)
                .or_else(|| {
                    if declaration.table() != table::MEMBER_REF {
                        return None;
                    }
                    let parent = declaring.member_ref(declaration.row())?.parent();
                    declaration_resolver
                        .instantiated_parent(parent)
                        .map(|(_, owner, _)| owner)
                })?;
            if !owner.is_interface() {
                return None;
            }
        }
        Some(type_def.methods().find(|candidate| {
            // ECMA-335 4th ed II.23.1.10: NewSlot (0x0100) requests a new virtual slot.
            candidate.is_virtual()
                && candidate.flags() & 0x0100 == 0
                && candidate.name() == Some(name)
                && decodable_signature(candidate).is_some_and(|sig| {
                    param_key(declaring, sig.generic_param_count, &sig.parameters) == key
                })
        }))
    }

    /// How this resolver's body names method `rid` of `declaring`, the assembly that declares a type
    /// argument's struct: [`Self::own_call_target`] when that is the assembly whose body this is; the
    /// caller's own function index when it is the assembly that wrote the argument, while this
    /// resolver is rebased; and otherwise the symbol a referenced library's own object defines for
    /// the method, from that library's own naming. `None` when none of the three names it.
    fn argument_method_target(&self, declaring: &'a Assembly<'a>, rid: u32) -> Option<CallTarget> {
        if core::ptr::eq(declaring, self.assembly) {
            return self.own_call_target(rid);
        }
        if self
            .argument_assembly
            .is_some_and(|caller| core::ptr::eq(declaring, caller))
        {
            return Some(CallTarget::Internal(index_of_rid(
                &self.argument_rid_to_index,
                rid,
            )?));
        }
        let references = self.argument_world_references();
        let ordinal = references
            .iter()
            .position(|reference| core::ptr::eq(*reference, declaring))?;
        let symbols = crate::build::library_function_symbols(declaring, &references[..ordinal])?;
        Some(CallTarget::External(
            symbols.get(rid as usize)?.as_deref()?.into(),
        ))
    }

    /// The initialization thunk of the struct or enum `named`, a type argument's token read where the
    /// argument was written, as [`Self::argument_method_target`] names its methods: this assembly's own
    /// thunk for a type it declares (the owner's exported one while rebased), the caller's index for a
    /// type of the assembly that wrote the argument, and the thunk a referenced library's object exports
    /// otherwise. `None` for a type with no thunk, whose initializer, if any, is not run at this site.
    fn argument_type_init_thunk(&self, named: Token) -> Option<crate::cil::TypeInitThunk> {
        use crate::cil::TypeInitThunk;
        let (declaring, type_def) = resolve_value_type_def(
            self.argument_world(),
            named,
            self.argument_world_references(),
        )?;
        let row = type_def.token().row();
        let local = |thunks: &[(u32, u32)]| {
            thunks
                .iter()
                .find(|(type_row, _)| *type_row == row)
                .map(|(_, index)| TypeInitThunk::Local(*index))
        };
        if type_def.is_before_field_init() {
            return None;
        }
        if core::ptr::eq(declaring, self.assembly) && self.reference_owner.is_none() {
            return local(&self.type_init_thunks);
        }
        if self
            .argument_assembly
            .is_some_and(|caller| core::ptr::eq(declaring, caller))
        {
            return local(&self.argument_type_init_thunks);
        }
        cross_assembly_type_init(declaring, &type_def).map(|(_, symbol)| TypeInitThunk::Extern(symbol))
    }

    /// The GENERIC METHOD twin of [`Self::monomorphized_call`]: a call site naming a `MethodSpec`
    /// binds to the body planned for that exact `(method, arguments)` pair.
    ///
    /// **THE TOKEN IS THE KEY AND NOTHING IS SPELLED.** A `MethodSpec` row IS the pair, so unlike
    /// the type axis there is no canonical name to compare and no overload to tell apart -- the
    /// call site and the plan hold the same token. A row that names the method at a type parameter of
    /// the body it stands in is a pair in each planned body, and the plan holds it once for each.
    ///
    /// **A `MethodSpec` THE PLAN DOES NOT CARRY ANSWERS `None`, AND THAT IS THE WHOLE SAFETY
    /// PROPERTY.** `resolve` then finds no method for the token at all (`resolve_method` handles
    /// `MethodDef` and `MemberRef` only) and refuses `UnresolvedCall`. There is deliberately no arm
    /// that resolves a `MethodSpec` to the `MethodDef` it names: that fallback binds a VIRTUAL
    /// generic call to the base's declaration, producing a program that links, runs, and calls the
    /// wrong override on a derived receiver -- with nothing anywhere reporting it. The plan keeps a
    /// virtual one out of the map read here, and this has no fallback: two halves of one guarantee,
    /// and either alone would leave the hole open.
    ///
    /// **The result type is substituted with the CALL SITE's method arguments**, for the reason the
    /// type axis substitutes with the TypeSpec's: a generic definition's signature returns `!!0`,
    /// and typing the call from that gives every instantiation the same answer.
    fn monomorphized_method_call(&self, token: Token) -> Option<CallInfo> {
        if token.table() != table::METHOD_SPEC {
            return None;
        }
        if self.reference_owner.is_some() {
            return None;
        }
        let index = match self.mono.method_index_in(self.planned_body, token) {
            Some(index) => index,
            None => match self.virtual_generic_dispatch(token)? {
                GenericDispatch::Slot(_) => match self.mono.virtual_method_index_in(self.planned_body, token) {
                    Some(index) => index,
                    None => self.generic_declaration(token)?.1.rid(),
                },
                GenericDispatch::Tag(_) => self.generic_declaration(token)?.1.rid(),
            },
        };
        self.generic_method_call(token, index)
    }

    /// The call of the planned body at `index` that the `MethodSpec` at `token` makes, typed by the method's signature at the call's
    /// type arguments.
    fn generic_method_call(&self, token: Token, index: u32) -> Option<CallInfo> {
        let definition = self.assembly.method_spec_method(token)?;
        let arguments = self.close_arguments(self.assembly.method_spec_instantiation(token)?)?;
        let type_arguments = match self.assembly.member_ref(definition.row()) {
            Some(member) if definition.table() == table::MEMBER_REF && member.parent().table() == table::TYPE_SPEC => {
                self.instantiated_parent(member.parent())?.2
            }
            _ => self.type_arguments.clone(),
        };
        let signature = self.method_owners.resolve_method(definition)?.signature?;
        let has_result = !matches!(signature.return_type, SigType::Void);
        let result_type = if has_result {
            let closed = crate::generics::substitute_sig_with(
                &signature.return_type,
                &type_arguments,
                &arguments,
            )?;
            Some(self.slot_type(&closed)?)
        } else {
            None
        };
        Some(CallInfo {
            args: signature.parameters.len() + usize::from(signature.has_this),
            has_result,
            has_this: signature.has_this,
            result_type,
            target: CallTarget::Internal(index),
        })
    }

    /// A call of a generic method that .NET's class library has and this one serves with a method that is not generic, because the type argument
    /// reaches no value: `Array.Reverse<T>` moves elements, and `Interlocked.CompareExchange<T>` compares and exchanges one reference. A C#
    /// compiler calls the first for `Array.Reverse(a)` where `a` has an array's type, and the second in both accessors of an event.
    ///
    /// The closed set names these methods as seams ([`Seam`](lamella_generics::Seam)) and plans no body for one. `None` for every other call, for
    /// a `CompareExchange<T>` whose `T` is no reference type, and where no reference declares the method that serves the call.
    fn served_generic_call(&self, token: Token) -> Option<CallInfo> {
        use lamella_generics::Seam;
        if token.table() != table::METHOD_SPEC {
            return None;
        }
        let definition = self.assembly.method_spec_method(token)?;
        if definition.table() != table::MEMBER_REF {
            return None;
        }
        let called = self.method_owners.resolve_method(definition)?;
        let args = called.signature.as_ref()?.parameters.len();
        let declaring = called.declaring_type.as_ref()?;
        let seam = Seam::named(&alloc::format!("{}.{}", declaring.namespace, declaring.name), called.name?, args)?;
        let result_type = match seam {
            Seam::Reverse | Seam::ReverseRange => None,
            Seam::CompareExchange => {
                let arguments = self.close_arguments(self.assembly.method_spec_instantiation(token)?)?;
                Some(self.slot_type(arguments.first()?).filter(|ty| *ty == MirType::ObjectRef)?)
            }
            // CreateInstance binds through the method plan. Never call its placeholder.
            Seam::CreateInstance | Seam::Empty => return None,
        };
        let (_, owner, type_def) = self.reference_type_of(self.assembly, self.assembly.member_ref(definition.row())?.parent())?;
        let (name, signature) = type_def.methods().filter(|method| method.name() == called.name).find_map(|method| {
            let signature = method.signature()?;
            let one_word = match signature.parameters.first() {
                Some(SigType::ByRef(of)) => matches!(**of, SigType::I4),
                _ => true,
            };
            (signature.generic_param_count == 0 && signature.parameters.len() == args && one_word).then_some((method.name()?, signature))
        })?;
        let symbol = method_symbol(&symbol_type_name(owner, type_def.token()), owner, name, &signature.parameters, &signature.return_type);
        Some(CallInfo {
            args,
            has_result: result_type.is_some(),
            has_this: false,
            result_type,
            target: CallTarget::External(symbol.into()),
        })
    }

    /// How a `callvirt` at a `MethodSpec` naming a VIRTUAL generic method reaches the body that must
    /// actually run -- or `None`, which is a refusal and never a fallback.
    ///
    /// # This is asked in three places and answered in one
    ///
    /// [`Self::monomorphized_method_call`] asks whether a dispatch exists at all before it will type
    /// the call; [`Self::virtual_slot`] and [`Self::interface_call_tag`] each take the half they
    /// emit. Three separate derivations of the same judgement is how a call site comes to type
    /// itself against a dispatch that was never built, which on this shape is a DIRECT call to the
    /// base's body: a program that links, runs and answers 5 where 42 is correct.
    ///
    /// # What it refuses, and why each refusal is a wrong answer rather than a missing feature
    ///
    /// * **A definition declared NEXT DOOR.** The owning
    ///   assembly numbered its own vtable from its own metadata, with no view of this module's call
    ///   sites, so it laid no slot for this instantiation -- a `callvirt` computed against a
    ///   numbering this build invented would index past the end of a real object's table.
    /// * **A call the plan did not bind**, which is every shape that `MonoPlan`'s documentation says it
    ///   does not cover.
    ///
    /// # A call in a library
    ///
    /// The program that links the library lays tables of its own, for its classes and for the constructed types that both use. Its plan has the
    /// library's calls ([`MonoPlan::library`](crate::generics::MonoPlan::library)), so those tables have a place for each, and the bodies.
    ///
    /// # A method of a constructed type
    ///
    /// `Box<int>.Tag<string>` is a slot of `Box<B>`'s own table, by the signature that the class declares: every instantiation numbers
    /// its slots alike, and so does each class below one, whose table begins with them. `IMap<int>.Map<string>` is a tag made of the
    /// interface's spelling at its arguments, as the tag of a method that is not generic is.
    fn virtual_generic_dispatch(&self, token: Token) -> Option<GenericDispatch> {
        if token.table() != table::METHOD_SPEC {
            return None;
        }
        if self.reference_owner.is_some() {
            return None;
        }
        if !self.mono.is_dispatched_in(self.planned_body, token) {
            return None;
        }
        let (type_def, method, constructed) = self.generic_declaration(token)?;
        let name = method.name()?;
        let signature = decodable_signature(&method)?;
        let arguments = self.close_arguments(self.assembly.method_spec_instantiation(token)?)?;
        let key = instantiated_slot_key(
            self.assembly,
            &param_key(
                self.assembly,
                signature.generic_param_count,
                &signature.parameters,
            ),
            &arguments,
        );
        if type_def.is_interface() {
            let identity = match constructed {
                Some(spec) => InterfaceIdentity::Spelled(self.closed_target_spelling(spec)?),
                None => InterfaceIdentity::named(self.assembly, type_def.token())?,
            };
            return instantiated_interface_method_tag(
                self.assembly,
                &identity.type_name(),
                name,
                &signature.parameters,
                self.assembly,
                &arguments,
            )
            .map(GenericDispatch::Tag);
        }
        if method.body().is_some() {
            self.mono.virtual_method_index_in(self.planned_body, token)?;
        }
        call_site_slot(
            &self.vtable_methods(type_def),
            name,
            &key,
            Some(method.is_virtual()),
        )
        .map(GenericDispatch::Slot)
    }

    /// The generic method of this module's own that the `MethodSpec` at `token` names, with the type that declares it, and the `TypeSpec`
    /// that names that type where it is a constructed one. `None` for a method that another assembly declares.
    fn generic_declaration(&self, token: Token) -> Option<(TypeDef<'a>, Method<'a>, Option<Token>)> {
        let definition = self.assembly.method_spec_method(token)?;
        if definition.table() == table::METHOD_DEF {
            let type_token = self.type_token_of(definition).filter(|declaring| declaring.table() == table::TYPE_DEF)?;
            let type_def = self.assembly.type_def(type_token.row())?;
            if is_generic_definition(self.assembly, &type_def) {
                return None;
            }
            return Some((type_def, self.assembly.method(definition.row())?, None));
        }
        let parent = self.assembly.member_ref(definition.row())?.parent();
        if parent.table() != table::TYPE_SPEC {
            return None;
        }
        let (declaring, rid) = declared_method(&self.references, self.assembly, definition)?;
        if !core::ptr::eq(declaring, self.assembly) {
            return None;
        }
        let type_token = generic_base_definition(self.assembly, parent).filter(|declaring| declaring.table() == table::TYPE_DEF)?;
        Some((self.assembly.type_def(type_token.row())?, self.assembly.method(rid)?, Some(parent)))
    }

    /// `ty` with this resolver's instantiation applied, or `ty` unchanged when none is in force.
    ///
    /// **A type parameter with NO argument in force answers `None` rather than passing through.**
    /// `!0` reaching a layout with nothing to substitute is not a type that happens to be generic --
    /// it is a body being lowered without the context it needed, and letting it through would size a
    /// field by whatever the layout code makes of an unresolved parameter.
    ///
    /// Both axes at once: `!n` from the enclosing type's arguments, `!!n` from the method's. A body
    /// lowered under one axis passes an empty list for the other, so an unresolvable parameter
    /// refuses exactly as it did when only the type axis existed.
    fn apply_instantiation(&self, ty: &SigType) -> Option<SigType> {
        if self.layout_arguments.is_empty() && self.method_arguments.is_empty() {
            return Some(ty.clone());
        }
        let methods = self.method_layout_arguments.as_deref().unwrap_or(&self.method_arguments);
        crate::generics::substitute_sig_with(ty, &self.layout_arguments, methods)
    }

    /// [`with_reference`](Self::with_reference) for a whole reference list at once (the
    /// multi-assembly deploy shape: corlib + System.Device + a BSP + ...), preserving order.
    #[must_use]
    pub fn with_references(mut self, references: &[&'a Assembly<'a>]) -> MetadataResolver<'a> {
        self.references.extend_from_slice(references);
        self
    }

    /// The attached reference list, in order -- the object-build typing path threads it into the
    /// value-type/enum resolution family so a cross-assembly `ValueType` TypeRef (e.g. a driver
    /// method's `AdcChannelMode` parameter) resolves to its owning assembly before it is laid out.
    pub(crate) fn references(&self) -> &[&'a Assembly<'a>] {
        &self.references
    }

    /// The first attached reference declaring the type IDENTIFIED by `namespace.name`, with its
    /// ordinal and `TypeDef` -- the one cross-assembly name-resolution rule every consumer shares.
    /// Reference ORDER is the tie-break (a name declared by two references resolves to the earlier
    /// one, exactly as the build was handed them).
    ///
    /// **THE PAIR IS THE IDENTIFYING ONE** ([`Assembly::type_token_full_name`]), in which a nested
    /// type's enclosing chain stands where its namespace would be. A type token's own row names every
    /// nested type of one simple name alike, so a caller holding a TOKEN asks
    /// [`Self::reference_type_of`], which reads the identifying pair for it.
    fn find_reference_type(
        &self,
        namespace: &str,
        name: &str,
    ) -> Option<(usize, &'a Assembly<'a>, TypeDef<'a>)> {
        Assembly::find_in_references_identified(&self.references, namespace, name)
            .map(|(ordinal, type_def)| (ordinal, self.references[ordinal], type_def))
    }

    /// The reference declaring the type the `TypeRef` `type_ref` names, where `type_ref` is a row of
    /// `assembly`'s tables ([`Assembly::referenced_type`]). `None` for a token that is not a `TypeRef`, or one
    /// no attached reference declares.
    fn reference_type_of(
        &self,
        assembly: &Assembly<'_>,
        type_ref: Token,
    ) -> Option<(usize, &'a Assembly<'a>, TypeDef<'a>)> {
        Self::reference_type_among(&self.references, assembly, type_ref)
    }

    /// [`Self::reference_type_of`] among `references`.
    fn reference_type_among(
        references: &[&'a Assembly<'a>],
        assembly: &Assembly<'_>,
        type_ref: Token,
    ) -> Option<(usize, &'a Assembly<'a>, TypeDef<'a>)> {
        assembly
            .referenced_type(type_ref, references)
            .map(|(ordinal, type_def)| (ordinal, references[ordinal], type_def))
    }

    fn names_value_type(&self, token: Token) -> bool {
        resolve_value_type_def(self.assembly, token, self.references())
            .is_some_and(|(_, definition)| definition.is_value_type())
    }

    /// Where the type `type_token` names is declared, `type_token` being a `TypeDef` or `TypeRef` row
    /// of `assembly`'s tables: the declaring assembly's ordinal among the references (`None` for
    /// `assembly` itself), that assembly, and the type's `TypeDef` there. `None` for any other table.
    fn type_home(
        &self,
        assembly: &'a Assembly<'a>,
        type_token: Token,
    ) -> Option<(Option<usize>, &'a Assembly<'a>, TypeDef<'a>)> {
        match type_token.table() {
            table::TYPE_DEF => Some((None, assembly, assembly.type_def(type_token.row())?)),
            table::TYPE_REF => {
                let (ordinal, owner, type_def) = self.reference_type_of(assembly, type_token)?;
                Some((Some(ordinal), owner, type_def))
            }
            _ => None,
        }
    }

    /// Whether the type tokens `a` and `b`, two `TypeDef` or `TypeRef` rows of this resolver's assembly, name one type: one definition of one
    /// assembly. A full name says less, because a `TypeRef` can name another assembly's type that has the name of a type declared here
    /// ([`Assembly::referenced_type`]). Where no reference declares a type, the full names answer.
    fn same_type(&self, a: Token, b: Token) -> bool {
        a == b
            || self.assembly.has_the_full_name_of(a, self.assembly, b)
                && match (self.type_home(self.assembly, a), self.type_home(self.assembly, b)) {
                    (Some((_, one, first)), Some((_, other, second))) => {
                        same_row((one, first.token().row()), (other, second.token().row()))
                    }
                    _ => true,
                }
    }

    /// [`Self::type_home`] for the type declaring the method `method` names, `method` being a
    /// `MethodDef` or `MemberRef` row of `assembly`'s tables: a definition's owner read from its ROW,
    /// a reference's from its parent. `None` for any other table, and for a member of an
    /// instantiation, whose parent is a `TypeSpec`.
    ///
    /// **NEVER THROUGH [`ResolvedMethod::declaring_type`]**, which is a name: a nested type's
    /// namespace is empty, so `A.Node` and `B.Node` answer one pair, and finding a type by it finds
    /// whichever of the two comes first in the table.
    fn method_home(
        &self,
        assembly: &'a Assembly<'a>,
        method: Token,
    ) -> Option<(Option<usize>, &'a Assembly<'a>, TypeDef<'a>)> {
        match method.table() {
            table::METHOD_DEF => {
                let owner = if core::ptr::eq(assembly, self.assembly) {
                    self.method_owners.owner_of(method)
                } else {
                    assembly.method_def_owner(method)
                };
                Some((None, assembly, owner?))
            }
            table::MEMBER_REF => {
                self.type_home(assembly, assembly.member_ref(method.row())?.parent())
            }
            _ => None,
        }
    }

    /// The IDENTITY handle for a type token: a this-assembly TypeDef keeps its raw token, and a
    /// TypeRef that resolves through the attached references becomes the REFERENCE-OWNED handle
    /// (the 0x03 encoding: ordinal + the owner's TypeDef row) -- so every consumer of the type's
    /// descriptor (an `Alloc`, a `box`, a cast target's compare, an `unbox.any` check) names the
    /// OWNER's canonical descriptor, and one type stays ONE identity across the link. Without
    /// this, a `castclass`/`isinst`/`unbox.any` against a referenced type minted a 0x01
    /// TypeRef-keyed handle whose minimal descriptor was a SECOND identity: the address compare
    /// against a cross-assembly-allocated instance's (owner-keyed) header descriptor could never
    /// match. A TypeRef the references do not resolve keeps its raw token -- the reference-less
    /// single-assembly behavior, where the 0x01-keyed descriptor is the only identity anyone
    /// mints and every compare is self-consistent.
    fn qualified_type_handle(&self, token: Token) -> TypeHandle {
        qualified_handle_across(self.assembly, token, &self.references)
    }

    /// Wraps an assembly to resolve calls among the methods of a module: `method_rids` are
    /// their `MethodDef` rids in lowering order, so a call between them resolves to the
    /// callee's function index (what [`crate::cil::CallTarget::Internal`] names).
    #[must_use]
    pub fn for_module(assembly: &'a Assembly<'a>, method_rids: &[u32]) -> MetadataResolver<'a> {
        let (box_target_tokens, type_literals) = body_type_operands(assembly);
        let rid_to_index = method_rids
            .iter()
            .enumerate()
            .map(|(index, &rid)| (rid, index as u32))
            .collect();
        MetadataResolver {
            assembly,
            method_owners: assembly.method_owners(),
            references: Vec::new(),
            rid_to_index,
            argument_rid_to_index: Vec::new(),
            type_arguments: Vec::new(),
            layout_arguments: Vec::new(),
            argument_assembly: None,
            argument_references: None,
            method_arguments: Vec::new(),
            method_layout_arguments: None,
            planned_body: None,
            activation: None,
            mono: crate::generics::MonoPlan::default(),
            vector_methods: Vec::new(),
            box_target_tokens,
            type_literals,
            resolved_box_targets: Vec::new(),
            linked_library: false,
            background_field: None,
            catch_matchers: false,
            exception_tests: None,
            type_init_thunks: Vec::new(),
            argument_type_init_thunks: Vec::new(),
            generic_type_init_thunks: Vec::new(),
            reference_owner: None,
            library_exceptions: OnceCell::new(),
        }
    }

    /// Maps a callee's `MethodDef` rid to its function index in the module, or passes the rid
    /// through for single-method lowering. `None` if the call names a method outside the
    /// module being lowered.
    fn function_index(&self, rid: u32) -> Option<u32> {
        index_of_rid(&self.rid_to_index, rid)
    }

    /// The type token a metadata token names: a type token as-is (`TypeRef`/`TypeDef`/
    /// `TypeSpec`), or the declaring type of a method token -- a `MemberRef`'s parent (an
    /// external type like `System.Exception`), or the `TypeDef` that owns a `MethodDef` row.
    /// `None` for any other token.
    ///
    /// **THE OWNER IS READ FROM THE ROW, AND A NAME WOULD ANSWER FOR THE WRONG TYPE.** A nested
    /// type's namespace is empty (II.22.32), so `A.Node` and `B.Node` share the pair a lookup by name
    /// asks with, and the first of them in the table answers for both.
    fn type_token_of(&self, token: Token) -> Option<Token> {
        match token.table() {
            table::TYPE_REF | table::TYPE_DEF | table::TYPE_SPEC => Some(token),
            table::MEMBER_REF => Some(self.assembly.member_ref(token.row())?.parent()),
            table::METHOD_DEF => Some(self.method_owners.owner_of(token)?.token()),
            _ => None,
        }
    }

    /// The symbol under which its own library exports the method of another assembly that `token` names.
    fn symbol_of_a_referenced_method(&self, token: Token) -> Option<Box<str>> {
        let method = self.method_owners.resolve_method(token)?;
        let signature = method.signature.as_ref()?;
        let declaring = self.type_token_of(token)?;
        let scope = declaring_scope(self.assembly, declaring, self.references());
        // A public type with the same name in an unrelated library cannot
        // stand in for a missing definition (ECMA-335 6th ed I.8.5.2).
        let declaring = match self.type_home(self.assembly, declaring) {
            Some((_, owner, type_def)) if scope.is_none() || owner.assembly_name() == scope => {
                symbol_type_name(owner, type_def.token())
            }
            _ if scope.is_none() || has_core_type_scope(self.assembly, declaring, self.references())
                || scope.is_some_and(|name| framework_contract(self.assembly, name)) => {
                crate::generics::type_def_full_name(self.assembly, declaring)?
            }
            _ => {
                // Preserve the destination even when it is absent at link time.
                let rows = [(declaring.row(), Box::from(scope?))];
                crate::generics::type_def_full_name(&self.assembly.naming_forwarded(&rows), declaring)?
            }
        };
        Some(method_symbol(&declaring, self.assembly, method.name?, &signature.parameters, &signature.return_type).into())
    }

    /// An exception type can be a `System.*Exception` or a type whose `extends` chain reaches
    /// one. The chain is followed across assemblies: a `TypeRef` is walked on in the tables of the
    /// reference that declares it, because most exception types live outside namespace `System` --
    /// `System.IO.IOException`, `System.Collections.Generic.KeyNotFoundException`, a driver's own
    /// `SensorError : IOException` -- and a name test alone answers no for every one of them. The walk
    /// is bounded so a malformed cyclic base cannot loop.
    fn is_exception_type(&self, type_token: Token) -> bool {
        let mut assembly = self.assembly;
        let mut current = type_token;
        for _ in 0..64 {
            if current.table() == table::TYPE_SPEC {
                let Some(definition) = generic_base_definition(assembly, current) else {
                    return false;
                };
                current = definition;
                continue;
            }
            let Some((namespace, name)) = assembly.type_token_full_name(current) else {
                return false;
            };
            if namespace == "System" && (name == "Exception" || name.ends_with("Exception")) {
                return true;
            }
            let type_def = match current.table() {
                table::TYPE_DEF => assembly.type_def(current.row()),
                table::TYPE_REF => self.reference_type_of(assembly, current).map(|(_, owner, type_def)| {
                    assembly = owner;
                    type_def
                }),
                _ => None,
            };
            let Some(type_def) = type_def else {
                return false;
            };
            let base = type_def.extends();
            if base.row() == 0 {
                return false;
            }
            current = base;
        }
        false
    }

    /// Whether the base chain of `type_def`, which `owner` declares and `arguments` close, reaches the
    /// instantiation spelled `spelling` -- the subtype test for a CONSTRUCTED catch type or cast target,
    /// where a name comparison cannot work because the link that names the base is a `TypeSpec` and a
    /// `TypeSpec` has no name. The chain goes on into the assemblies that declare the bases.
    ///
    /// Compared by CLOSED SPELLING through the one speller, so it agrees with the tag the throw side
    /// mints for the same type rather than by a second reading of the same rule.
    fn chain_reaches_instantiation(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
        spelling: &str,
    ) -> bool {
        let mut links = self.class_chain_in_the_module(owner, type_def, arguments);
        links.reverse();
        (2..=links.len())
            .any(|end| self.constructed_base(&links[..end]).is_some_and(|base| base.name == spelling))
    }

    /// The constructed types that this build plans below the constructed class spelled `spelling`, each by
    /// its own spelling: a generic class of this assembly or of a library, closed over any arguments.
    fn planned_below(&self, spelling: &str) -> Vec<&str> {
        self.planned_types()
            .into_iter()
            .filter(|(name, planned)| {
                *name != spelling
                    && self.chain_reaches_instantiation(planned.assembly, planned.type_def, &planned.arguments, spelling)
            })
            .map(|(name, _)| name)
            .collect()
    }

    /// Each constructed type of this build's plan by its canonical spelling, with its definition and its arguments.
    ///
    /// **THE PLAN IS THE MODULE'S, AND SO IS EACH ROW THAT NAMES A TYPE IN IT,** also while a library's generic code is read. The same row of the library
    /// names another type or none.
    fn planned_types(&self) -> Vec<(&str, ChainLink<'a>)> {
        let (module, references) = (self.argument_world(), self.argument_world_references());
        let planned = |(name, spec): (_, Token)| {
            let (ordinal, type_def, arguments) =
                planned_definition(module, references, spec, self.mono.carried(name))?;
            let assembly = ordinal.map_or(module, |ordinal| references[ordinal]);
            Some((name, ChainLink { assembly, type_def, arguments }))
        };
        self.mono.instantiations().into_iter().filter_map(planned).collect()
    }

    /// The constructed types of this build's plan that derive from the plain class `definition` of `declaring`, by their
    /// canonical spellings: `Gate<string>` for `Plain`, where `class Gate<N> : Plain`, whatever stands between the two.
    ///
    /// The open `Gate<N>` is not among them. An object's descriptor and an exception's tag are those of a constructed type.
    ///
    /// **A NAME IS LISTED WHERE IT IS RIGHT FOR EVERY TYPE THAT HAS IT.** The descriptor and the tag are found by the name. So where two libraries each
    /// show a `Gate<N>` and one of the two is not below `Plain`, the list has neither ([`types_of_one_name`]).
    fn planned_below_class(&self, declaring: &'a Assembly<'a>, definition: TypeDef<'a>) -> Vec<&str> {
        let below = |assembly: &'a Assembly<'a>, type_def: TypeDef<'a>, arguments: &[SigType]| {
            self.class_chain_in_the_module(assembly, type_def, arguments).split_last().is_some_and(|(_, bases)| {
                bases.iter().any(|link| {
                    core::ptr::eq(link.assembly, declaring) && link.type_def.token() == definition.token()
                })
            })
        };
        self.planned_types()
            .into_iter()
            .filter(|(_, ChainLink { assembly, type_def, arguments })| {
                below(assembly, *type_def, arguments)
                    && types_of_one_name(assembly, *type_def, self.argument_world(), self.argument_world_references())
                        .into_iter()
                        .all(|(assembly, type_def)| below(assembly, type_def, arguments))
            })
            .map(|(name, _)| name)
            .collect()
    }

    /// The constructed exception types that the code of the module's libraries makes, each with the classes above it: `Worse<int>`, where only a
    /// library says `new Worse<int>()`. The module's plan has the ones that its own code names or reaches, and a clause of the module takes
    /// these as well.
    fn library_exceptions(&self) -> &[LibraryException] {
        use crate::generics::{Program, Roots};
        self.library_exceptions.get_or_init(|| {
            let references = self.argument_world_references();
            let mut found = Vec::new();
            let has_a_generic_exception = |library: &&'a Assembly<'a>| {
                let generic = library.type_parameter_names();
                generic.keys().filter_map(|&row| library.type_def(row)).any(|class| is_below_exception(references, library, class))
            };
            if !references.iter().any(has_a_generic_exception) {
                return found;
            }
            for ordinal in 0..references.len() {
                // The library itself, whose code makes them, and then every other one, which can declare them.
                let others = (0..references.len()).filter(|&other| other != ordinal);
                let places: Vec<usize> = core::iter::once(ordinal).chain(others).collect();
                let assemblies: Vec<Assembly<'a>> = places.iter().map(|&place| *references[place]).collect();
                let program = Program::new(&assemblies).telling_names_apart();
                let Ok(closed) = program.closed(Roots::Program) else { continue };
                for ty in &closed.types {
                    let above: Vec<_> = program
                        .classes_above(ty)
                        .into_iter()
                        .map(|((position, row), spelling)| (places[position], row, spelling))
                        .collect();
                    let raised = above.last().is_some() && above.iter().any(|&(place, row, _)| {
                        let name = references[place].type_def(row).and_then(|class| class.name());
                        name.is_some_and(|name| (name.namespace, name.name) == ("System", "Exception"))
                    });
                    if raised {
                        found.push(LibraryException { name: String::from(&*ty.name), above });
                    }
                }
            }
            found
        })
    }

    /// The tags of the [`library_exceptions`](Self::library_exceptions) below a class: the constructed one spelled `spelling`, or the plain one
    /// that `declared` is.
    fn library_exception_tags(&self, spelling: Option<&str>, declared: Option<DeclaredRow<'a>>) -> Vec<u32> {
        let references = self.argument_world_references();
        let below = |exception: &&LibraryException| {
            exception.above.iter().any(|(place, row, spelled)| match declared {
                Some(class) => same_row((references[*place], *row), class),
                None => spelled.as_deref() == spelling,
            })
        };
        self.library_exceptions().iter().filter(below).map(|exception| exception_tag_for_name("", &exception.name)).collect()
    }

    /// The exception tag of a CONSTRUCTED type -- what `throw new MyError<int>()` puts in flight and
    /// what `catch (MyError<int>)` matches against.
    ///
    /// A `TypeSpec` has no name of its own, so `type_token_name` answers `None` for one and every
    /// tag path keyed on a name declines. A constructed type's identity is its canonical SPELLING,
    /// and its tag is [`exception_tag_for_name`] of that spelling in the NAME position with the
    /// namespace empty -- the same three steps, and therefore the same tag, that
    /// [`Self::instantiation_descriptors`] already writes into the descriptor. The throw side and
    /// the catch side meet by construction rather than by agreement.
    ///
    /// Whether a constructed type is an exception at all is decided by its DEFINITION:
    /// `MyError<int>` is one exactly when `MyError<T>` extends `System.Exception`. A definition
    /// owned by another assembly is followed no further than its name, which is
    /// [`Self::is_exception_type`]'s own rule for a `TypeRef` rather than a second one written
    /// here.
    fn instantiation_exception_tag(&self, type_token: Token) -> Option<u32> {
        if type_token.table() != table::TYPE_SPEC {
            return None;
        }
        let SigType::GenericInst { definition, .. } =
            self.assembly.type_spec_signature(type_token)?
        else {
            return None;
        };
        let (SigType::Class(definition) | SigType::ValueType(definition)) = definition.as_ref()
        else {
            return None;
        };
        if !self.is_exception_type(*definition) {
            return None;
        }
        let spelled = self.spelled_spec(type_token)?;
        let tag = exception_tag_for_name("", &spelled);
        (tag != 0).then_some(tag)
    }

    /// The vtable of a type, slot by slot. Built ECMA-335 / `lamella-load::build_vtables`-style so the
    /// AOT and interpreter agree on slots: walk the bases root-first, inheriting their slots; a virtual
    /// whose `newslot` flag (II.23.1.10) is clear and whose NAME + PARAMETER IDENTITY match an inherited
    /// slot REPLACES it (an override), otherwise it APPENDS in MethodDef order. With a
    /// [`with_reference`](Self::with_reference) assembly attached, a root whose `extends` names a
    /// referenced type seeds the referenced base chain's virtuals FIRST -- numbered exactly as that
    /// assembly numbers them itself -- so a program type extending `System.Object` agrees with corlib on
    /// every inherited slot; an inherited-not-overridden slot's implementation is the referenced method,
    /// named by its stable extern symbol. Without a reference, numbering stays this-assembly-relative.
    fn vtable_methods(&self, type_def: TypeDef<'a>) -> Vec<VSlot<'a>> {
        self.vtable_methods_under(type_def, &[])
    }

    /// [`Self::vtable_methods`] with the type arguments in force at `type_def`, for the table of an
    /// instantiation. The slots and their order are the same for every list, the empty one too; the
    /// arguments say which constructed type's bodies the inherited slots name.
    fn vtable_methods_under(&self, type_def: TypeDef<'a>, arguments: &[SigType]) -> Vec<VSlot<'a>> {
        let chain = assembly_base_chain_under(self.assembly, type_def, arguments, &[]);
        let mut slots: Vec<VSlot<'a>> = Vec::new();
        if let Some(root) = chain.last() {
            let base = root.type_def.extends();
            if base.row() != 0 && base.table() != table::TYPE_DEF {
                if let Some((_, reference, ref_td)) = self.reference_type_of(self.assembly, base) {
                    slots = self.library_class_slots(reference, ref_td);
                }
                else if let Some((_, reference, ref_td)) = generic_base_definition(self.assembly, base)
                    .and_then(|definition| self.reference_type_of(self.assembly, definition))
                {
                    slots = match composed_base_instantiation(self.assembly, base, &root.in_force)
                    {
                        Some((spelled, arguments)) => {
                            self.referenced_instantiation_slots(reference, ref_td, &spelled, &arguments)
                        }
                        None => reference_vtable_slots(&self.references, &self.mono, reference, ref_td),
                    };
                    read_in_the_class_below(&mut slots, &key_arguments(self.assembly, base, &[]));
                }
            }
        }
        for (place, link) in chain.iter().enumerate().rev() {
            let td = link.type_def;
            let before: Vec<DeclaredRow<'a>> = slots.iter().map(|slot| slot.filled).collect();
            let constructed = self.constructed_name(link);
            for method in td.methods() {
                if !method.is_virtual() {
                    continue;
                }
                let name = method.name();
                let rid = method.rid();
                let of_the_method = slot_key(self.assembly, &method, &[]);
                let returns = return_key(self.assembly, &method, &[]);
                let filled = (self.assembly, rid);
                let newslot = method.flags() & 0x0100 != 0;
                let bodies = Self::slots_for(self.assembly, || self.numbering_plan(), &method, constructed.as_deref());
                // A library's table has a place for each list of type arguments that the library calls the method with. This module can lack
                // a name for one of the types, and then it has no body for that place. The class overrides the method, so the library's body
                // must not stay there. The method's open row stands in its place, which is a trap.
                if !newslot {
                    let unwritten = |slot: &VSlot<'a>| {
                        slot.name == name && !slot.at.is_empty() && slot.returns == returns && !bodies.iter().any(|(at, _)| *at == slot.at)
                    };
                    let lists: alloc::collections::BTreeSet<String> = slots.iter().filter(|slot| unwritten(slot)).map(|slot| slot.at.clone()).collect();
                    for at in lists {
                        let key = alloc::format!("{of_the_method}{at}");
                        if let Some(index) = lamella_metadata::overridden_slot(&slots, |slot| unwritten(slot) && slot.key == key) {
                            slots[index].impl_ = SlotImpl::Rid(rid);
                            slots[index].filled = filled;
                            slots[index].own.push(filled);
                        }
                    }
                }
                for (at, impl_) in bodies {
                    let key = alloc::format!("{of_the_method}{at}");
                    let impl_ = self.instantiated_slot_impl(link.through.as_deref(), &method, impl_);
                    if !newslot {
                        if let Some(index) = lamella_metadata::overridden_slot(&slots, |slot| {
                            slot.name == name && slot.key == key && slot.returns == returns
                        }) {
                            slots[index].impl_ = impl_;
                            slots[index].filled = filled;
                            slots[index].own.push(filled);
                            continue;
                        }
                    }
                    slots.push(VSlot {
                        name,
                        key,
                        returns: returns.clone(),
                        public: is_public(&method),
                        filled,
                        impl_,
                        own: alloc::vec![filled],
                        at,
                        together: false,
                        finalizes: is_object_finalize(td, &method),
                    });
                }
            }
            replace_methods(&mut slots, &before, &self.references, self.assembly, td);
            if let Some(below) = place.checked_sub(1) {
                let base = chain[below].type_def.extends();
                read_in_the_class_below(&mut slots, &key_arguments(self.assembly, base, &[]));
            }
        }
        slots
    }

    /// The plan that says how many places a virtual generic method of this assembly has in a table. In the code of a library that this build
    /// compiles, that is the plan of the library's own build: the tables have its numbers ([`reference_vtable_slots`]).
    fn numbering_plan(&self) -> &crate::generics::MonoPlan {
        let of_the_library = self.reference_owner.as_ref().and_then(|owner| self.mono.library(usize::from(owner.ordinal)));
        of_the_library.unwrap_or(&self.mono)
    }

    /// The plan of `assembly`, this module or a library that it references, as the assembly's own build makes it. It says which lists of type
    /// arguments the assembly calls its virtual generic methods with. `None` for a library without such a method in it and below it.
    fn plan_of(&self, assembly: &Assembly<'_>) -> Option<&crate::generics::MonoPlan> {
        if core::ptr::eq(assembly, self.assembly) {
            return Some(self.numbering_plan());
        }
        let position = self.references.iter().position(|reference| core::ptr::eq(*reference, assembly))?;
        self.mono.library(position)
    }

    /// The canonical spelling of the constructed type at `link`, a class of this assembly in a chain of base classes, or `None`
    /// where the class is not generic, and where the chain has no arguments for it because only its slots are counted.
    fn constructed_name(&self, link: &BaseLink<'_>) -> Option<String> {
        if link.in_force.is_empty() {
            return None;
        }
        link.through.clone().or_else(|| self.constructed_spelling(link.type_def, &link.in_force))
    }

    /// The canonical spelling of this assembly's class `type_def` at `arguments`, or `None` for a class that has none.
    fn constructed_spelling(&self, type_def: TypeDef<'a>, arguments: &[SigType]) -> Option<String> {
        if arguments.is_empty() {
            return None;
        }
        let constructed = SigType::GenericInst {
            definition: Box::new(SigType::Class(type_def.token())),
            arguments: arguments.to_vec(),
        };
        crate::generics::spell_sig(self.assembly, &constructed)
    }

    /// The slots of the class `class` in its own type parameters. The bodies in them are those of its open form,
    /// so the places count and nothing else ([`implementing_slot`]).
    fn own_table(&self, class: &ChainLink<'a>) -> Vec<VSlot<'a>> {
        if core::ptr::eq(class.assembly, self.assembly) {
            self.vtable_methods(class.type_def)
        } else {
            reference_vtable_slots(&self.references, &self.mono, class.assembly, class.type_def)
        }
    }

    /// Whether the method a call names on `type_def` is virtual: its most-derived declaration with
    /// `name` and the parameter `key`, searched from `type_def` up its base class chain, or `None`
    /// when no class in that chain declares one.
    ///
    /// The chain, and the base it continues into in another assembly, are the ones
    /// [`Self::vtable_methods`] lays `type_def`'s slots over, so every slot that table holds has its
    /// declaration within reach of this search.
    fn declared_virtual(&self, type_def: TypeDef<'a>, name: &str, key: &str) -> Option<bool> {
        let chain = assembly_base_chain(self.assembly, type_def);
        if let Some(declared) = declared_virtual_in(self.assembly, &chain, name, key) {
            return Some(declared);
        }
        let base = chain.last()?.type_def.extends();
        if base.row() == 0 || base.table() == table::TYPE_DEF {
            return None;
        }
        let definition = if base.table() == table::TYPE_SPEC {
            generic_base_definition(self.assembly, base)?
        } else {
            base
        };
        let (_, reference, ref_td) = self.reference_type_of(self.assembly, definition)?;
        let reached = key_arguments(self.assembly, base, &chain.last()?.key_arguments);
        reference_declared_virtual(&self.references, reference, ref_td, name, key, 0, &reached)
    }

    /// An inherited slot's implementation, REBOUND to the monomorphized body when the link that
    /// declared it was reached through a constructed generic base.
    ///
    /// `class Derived : Base<int>` inherits `` Base`1 ``'s virtuals. The slot is numbered as the
    /// definition's, but the address in it has to be
    /// `` Base`1[System.Int32] ``'s body, which the plan numbers past `max_rid`. A definition's rid
    /// left in that slot names a function never lowered for these arguments.
    ///
    /// **UNRESOLVED KEEPS THE CALLER'S ANSWER, AND THAT IS THE SAFE DIRECTION.** No spelling, an
    /// undecodable signature, or a plan carrying no such body all leave the slot exactly as the
    /// caller built it. Only an EXACT (instantiation, name, parameters) hit rebinds, and the
    /// parameters compare with no substitution on either side because both are the definition's,
    /// still spelled with `!n` (ECMA-335 II.22.25).
    ///
    /// A slot [`Self::slots_for`] already resolved to a [`SlotImpl::Mono`] -- the generic METHOD
    /// axis -- is left alone: that axis already asked the plan, and asking twice would answer the
    /// type axis over the method one.
    fn instantiated_slot_impl(
        &self,
        through: Option<&str>,
        method: &lamella_metadata::Method<'a>,
        impl_: SlotImpl,
    ) -> SlotImpl {
        let SlotImpl::Rid(rid) = impl_ else {
            return impl_;
        };
        let resolved = through
            .and_then(|instantiation| self.planned_method(instantiation, self.assembly, method));
        match resolved {
            Some(index) => SlotImpl::Mono(index),
            None => SlotImpl::Rid(rid),
        }
    }

    /// The vtable slots ONE declared virtual method occupies: ordinarily exactly one, and for a
    /// VIRTUAL GENERIC METHOD one per argument list the module calls it at.
    ///
    /// # Why a generic virtual needs more than one slot, and why that is the cheap arm here
    ///
    /// A slot holds ONE function address, and `Tag<int>` and `Tag<string>` are two bodies -- so one
    /// slot cannot serve both. The alternative is a per-call lookup keyed by signature, which suits
    /// a tier whose tables are frozen once built; these are rebuilt whole on every compile, so the
    /// cost of a slot is paid at build time and a lookup would be paid on every call.
    ///
    /// # The key gains a component and no encoding freezes
    ///
    /// [`param_key`]'s own note records the measurement: the slot key is a COMPARISON key, never
    /// serialized -- the link name and the interface tag are computed elsewhere -- so it may gain a
    /// component without touching anything a later build must reproduce. This is that component.
    ///
    /// # What it deliberately does NOT expand, and the refusal that stands behind it
    ///
    /// A declaration the module calls at NO argument list keeps its single open slot, unchanged
    /// (`genarity` declares a generic virtual nobody calls, and its numbering must not move). And a
    /// slot INHERITED from a reference is never expanded here at all: it was numbered by the owning
    /// assembly, from ITS metadata, with no view of this module's call sites -- so growing it would
    /// leave the library's own emitted table shorter than the numbering a `callvirt` computes
    /// against, which indexes past the end of a real object's vtable. The call site refuses that
    /// shape instead, because it finds no argument-keyed slot to dispatch through.
    ///
    /// Each slot is given by what its key ends with, the type arguments that it is for: empty for the one of an ordinary method.
    ///
    /// `constructed` is the canonical spelling of the type that declares the method, where that is a
    /// constructed one: its bodies are its own, and another instantiation of the class has others.
    fn slots_for<'m>(
        assembly: &Assembly<'_>,
        plan: impl FnOnce() -> &'m crate::generics::MonoPlan,
        method: &lamella_metadata::Method<'a>,
        constructed: Option<&str>,
    ) -> Vec<(String, SlotImpl)> {
        let rid = method.rid();
        let one = || alloc::vec![(String::new(), SlotImpl::Rid(rid))];
        let Some(signature) = decodable_signature(method) else {
            return one();
        };
        if signature.generic_param_count == 0 {
            return one();
        }
        let Some(name) = method.name() else {
            return one();
        };
        let mono = plan();
        let instantiations = mono.virtual_method_instantiations(
            name,
            signature.generic_param_count,
            &signature.parameters,
        );
        if instantiations.is_empty() {
            return one();
        }
        instantiations
            .into_iter()
            .map(|arguments| {
                let at = instantiated_slot_key(assembly, "", arguments);
                let impl_ = match mono.own_method_body(rid, constructed, arguments) {
                    Some(index) => SlotImpl::Mono(index),
                    None => SlotImpl::Rid(rid),
                };
                (at, impl_)
            })
            .collect()
    }

    /// Every this-module `TypeDef` an image may lay a DESCRIPTOR for, which is every type except an
    /// OPEN GENERIC DEFINITION.
    ///
    /// **AN OPEN DEFINITION IS NOT A RUNTIME TYPE.** `` Box`1 `` cannot be allocated, cast to or
    /// caught; only its INSTANTIATIONS can, and each of those lays its own through
    /// [`Self::instantiation_descriptors`]. A descriptor laid for the definition puts its own
    /// methods' rids in a vtable, and those are the one set of bodies this tier cannot lower -- an
    /// open body's `!0` sizes nothing -- so the slot points at a body that does not exist.
    ///
    /// **AND IT IS WHAT KEEPS THE REACHABILITY WALK'S STATED INVARIANT TRUE.** That walk never
    /// reaches an open definition because every CALL SITE binds to a monomorphized index instead --
    /// a premise written down where the lowering skips those bodies. A vtable entry on the
    /// definition's own descriptor is a reference that is not a call site, so without this filter
    /// the walk reaches an open body and the build refuses `BadOperand` on it. That is not
    /// hypothetical: it is what a generic type implementing a GENERIC INTERFACE produces, because
    /// an interface implementation is virtual where an ordinary method is not.
    ///
    /// Read from the `GenericParam` rows rather than from a backtick in the name: an arity suffix
    /// is a naming convention this tier does not own, and a type could carry one without being
    /// generic.
    fn descriptor_type_defs(&self) -> Vec<TypeDef<'a>> {
        let generic_definitions = self.assembly.type_parameter_names();
        self.assembly
            .type_defs()
            .filter(|type_def| !generic_definitions.contains_key(&type_def.token().row()))
            .collect()
    }

    /// Every this-module type's vtable in slot order -- the backend emits this table before the type's
    /// TypeDesc so `callvirt` indexes it. A slot implemented in this module maps to its function index;
    /// a slot inherited from the [reference](Self::with_reference) assembly and not overridden stays an
    /// [`VtableEntry::Extern`] the linker resolves against the library object exporting it. A type whose
    /// vtable is empty, or any of whose local slots is not a module function (e.g. an abstract type,
    /// never instantiated), is omitted. Keyed by the type's handle (`TypeHandle(token.0)`), matching the
    /// handle its `Alloc`/TypeDesc use.
    #[must_use]
    pub fn vtables(&self) -> Vec<(TypeHandle, Vec<VtableEntry>)> {
        self.virtual_tables()
            .into_iter()
            .map(|(handle, table)| (handle, table.entries))
            .collect()
    }

    fn virtual_tables(&self) -> Vec<(TypeHandle, VirtualTable)> {
        let mut result = Vec::new();
        for type_def in self.descriptor_type_defs() {
            let methods = self.vtable_methods(type_def);
            if methods.is_empty() {
                continue;
            }
            if let Some(entries) = slot_entries(self, &methods, &|rid| self.function_index(rid)) {
                result.push((TypeHandle(type_def.token().0), entries));
            }
        }
        result
    }

    /// The index of a REFERENCE-owned type's nullary virtual `name`, in the SAME numbering
    /// [`Self::reference_type_meta`] fills its vtable with.
    ///
    /// [`Self::nullary_vtable_slot`] cannot answer this: it walks `self.assembly`'s slots, and a
    /// referenced type's are numbered inside its OWNER (that is the whole reason
    /// `reference_vtable_slots` exists). Asking the wrong one returns either `None` or an index into
    /// a different vtable, and the second is the dangerous answer.
    #[must_use]
    pub fn reference_nullary_vtable_slot(&self, handle: TypeHandle, name: &str) -> Option<usize> {
        let (ordinal, token) = reference_handle_parts(handle)?;
        let reference = *self.references.get(ordinal)?;
        let type_def = reference.type_def(token & 0x00ff_ffff)?;
        let key = param_key(reference, 0, &[]);
        reference_vtable_slots(&self.references, &self.mono, reference, type_def)
            .iter()
            .position(|slot| slot.name == Some(name) && slot.key == key)
    }

    /// The slot index at which `type_def`'s vtable carries the PARAMETERLESS virtual method `name` --
    /// the index a `callvirt` of it dispatches through on a receiver of this type.
    ///
    /// It answers through [`vtable_methods`](Self::vtable_methods), the same walk
    /// [`vtables`](Self::vtables) builds the EMITTED table from, so the index cannot disagree with the
    /// table it indexes. That is the whole point of asking here rather than counting slots at the call
    /// site: a synthesized body placed at a hardcoded index is a wrong method dispatched under a right
    /// name, and nothing downstream can tell.
    ///
    /// The key is NAME plus the identity of a NON-GENERIC, PARAMETERLESS signature, which is what
    /// distinguishes `ToString()` from an overload of it -- and from a `ToString<T>()`, which is a
    /// legal overload of exactly this shape. `None` when the type has no such slot (it inherits no
    /// virtuals -- e.g. an enum built with no corlib attached, whose base `System.Enum` cannot be
    /// resolved).
    ///
    /// **THE KEY IS ASKED OF [`param_key`] RATHER THAN SPELLED HERE.** A predicate that spells the
    /// key's FORMAT in a second place (`slot.key.is_empty()`) stops matching anything at all the
    /// moment the format gains a component, and it does so SILENTLY: an enum's synthesized
    /// `ToString` misses Object's slot, its body dead-strips, and the image comes out SMALLER with
    /// no gate red, because the size gate fails on growth and that is a shrink. Making the arity a
    /// required parameter enumerates the CALLERS of `param_key` and cannot reach a site that does
    /// not call it. **A format has one implementation or it has none.**
    #[must_use]
    pub fn nullary_vtable_slot(&self, type_def: TypeDef<'a>, name: &str) -> Option<usize> {
        let key = param_key(self.assembly, 0, &[]);
        self.vtable_methods(type_def)
            .iter()
            .position(|slot| slot.name == Some(name) && slot.key == key)
    }

    /// Every this-module type's `type_tag` for the TypeDesc the AOT emits: [`Assembly::exception_tag`]
    /// (the shared FNV-1a32 scheme, so an exception type's `type_tag` EQUALS its
    /// exception tag -- one tag space for all types). The interpreter computes the same from metadata,
    /// so a shared object's type is identified identically both ways -- the mixed-mode type-identity
    /// bridge. Keyed by `TypeHandle(token.0)`.
    #[must_use]
    pub fn type_tags(&self) -> Vec<(TypeHandle, u32)> {
        self.assembly
            .type_defs()
            .filter_map(|type_def| {
                self.assembly.type_token_name(type_def.token())?;
                Some((TypeHandle(type_def.token().0), self.assembly.exception_tag(type_def.token())))
            })
            .collect()
    }

    /// The per-type emission metadata the backend's GC module path takes: `(handle, type_tag, vtable)`
    /// for every this-module type -- [`type_tags`](Self::type_tags) joined with
    /// [`vtables`](Self::vtables), and [`itables`](Self::itables), joined per type into a [`TypeMeta`].
    /// The backend appends the tag to each TypeDesc, lays the vtable before it, and the itable after.
    #[must_use]
    pub fn type_descriptors(&self) -> Vec<TypeMeta> {
        let vtables = self.virtual_tables();
        let itables = self.itables();
        let bases = self.base_handles();
        let words: Vec<(TypeHandle, Box<[u32]>)> = self
            .descriptor_type_defs()
            .into_iter()
            .filter_map(|type_def| {
                let name = self.assembly.type_token_name(type_def.token())?;
                let type_tag = self.assembly.exception_tag(type_def.token());
                let (size, reference_offsets) = match self.reference_layout_of(self.assembly, type_def) {
                    Some(layout) => (layout.size, layout.reference_offsets),
                    None => match primitive_value_size(name.namespace, name.name)
                        .or_else(|| native_int_size(name.namespace, name.name))
                    {
                        Some(size) => (size, Vec::new()),
                        None => {
                            let layout = value_type_layout_across(
                                self.assembly,
                                None,
                                type_def.token(),
                                self.references(),
                                &TargetLayout::ilp32(),
                            )?;
                            (layout.size, layout.reference_offsets)
                        }
                    },
                };
                if name.namespace == "System" && name.name == "String" {
                    return Some((
                        TypeHandle(type_def.token().0),
                        string_descriptor_words(type_tag).to_vec().into_boxed_slice(),
                    ));
                }
                let mut w = alloc::vec![size, reference_offsets.len() as u32, type_tag, 0];
                w.extend(reference_offsets.iter().copied());
                Some((TypeHandle(type_def.token().0), w.into_boxed_slice()))
            })
            .collect();
        let names: Vec<(TypeHandle, alloc::boxed::Box<str>)> = self
            .assembly
            .type_defs()
            .filter_map(|type_def| {
                Some((
                    TypeHandle(type_def.token().0),
                    dotnet_type_name(self.assembly, type_def.token())?,
                ))
            })
            .collect();
        self.type_tags()
            .into_iter()
            .map(|(handle, type_tag)| {
                let vtable = vtables
                    .iter()
                    .find(|(h, _)| *h == handle)
                    .map(|(_, slots)| slots.clone())
                    .unwrap_or_default();
                let itable = itables
                    .iter()
                    .find(|(h, _)| *h == handle)
                    .map(|(_, entries)| entries.clone())
                    .unwrap_or_default();
                let base = bases
                    .iter()
                    .find(|(h, _)| *h == handle)
                    .and_then(|(_, b)| *b);
                let words = words.iter().find(|(h, _)| *h == handle).map(|(_, w)| w.clone());
                let definition = self.assembly.type_def(handle.0 & 0x00ff_ffff);
                TypeMeta {
                    handle,
                    type_tag,
                    vtable: vtable.entries,
                    finalizer_slot: vtable.finalizer_slot,
                    itable,
                    base,
                    pointee: None,
                    reflection_kind: definition.map_or(0, |d| {
                        reflection_kind(self.assembly, d, self.references())
                    }),
                    words,
                    exported: definition.is_some(),
                    laid_by_owner: false,
                    full_name: names
                        .iter()
                        .find(|(h, _)| *h == handle)
                        .map(|(_, n)| n.clone()),
                }
            })
            .collect()
    }

    /// EVERY descriptor an image lays: this assembly's own types, then one per INSTANTIATION the
    /// attached [`MonoPlan`](crate::generics::MonoPlan) covers.
    ///
    /// **THE UNION IS ONE FUNCTION SO THAT A BUILD PATH CANNOT HOLD HALF OF IT.** A path that lays
    /// this assembly's descriptors and not the plan's gives every instantiation TAG ZERO -- one
    /// identity shared by all of them, which is exactly what `isinst`/`castclass` compares -- and,
    /// once instantiations carry dispatch tables, an EMPTY VTABLE. **Neither is visible in an object
    /// file that links and boots.** Assembled here, a path can only be missing it by not calling
    /// this at all.
    ///
    /// A resolver with no plan attached answers exactly [`Self::type_descriptors`], which is what
    /// keeps every non-generic build on the bytes it was already on.
    #[must_use]
    pub fn image_descriptors(&self) -> Vec<TypeMeta> {
        let mut descriptors = self.type_descriptors();
        descriptors.extend(self.instantiation_descriptors());
        for &token in &self.type_literals {
            let Some(signature) = self.assembly.type_spec_signature(token) else { continue };
            let mut leaf = &signature;
            while let SigType::SzArray(inner) | SigType::Array { element: inner, .. } = leaf {
                leaf = inner;
            }
            if let Some(pointers) = self.pointer_descriptors(leaf) {
                for pointer in pointers {
                    if !descriptors.iter().any(|d| d.handle == pointer.handle) {
                        descriptors.push(pointer);
                    }
                }
            }
        }
        descriptors
    }

    /// Each indirection has its own type object and refers to the preceding element type
    /// (ECMA-335 6th ed II.14.4).
    fn pointer_descriptors(&self, signature: &SigType) -> Option<Vec<TypeMeta>> {
        let SigType::Pointer(first) = signature else { return None };
        let mut leaf = first.as_ref();
        let mut depth = 1;
        while let SigType::Pointer(inner) = leaf {
            leaf = inner.as_ref();
            depth += 1;
        }
        let (ordinal, owner, definition) = match leaf {
            SigType::Class(token) | SigType::ValueType(token) => self.type_home(self.assembly, *token)?,
            element => {
                let (ns, name) = match element {
                    SigType::Void => ("System", "Void"),
                    _ => row_free_element_name(element)?,
                };
                let (ordinal, owner) = if self.assembly.is_core_library() {
                    (None, self.assembly)
                } else {
                    let (index, &core) = self.references.iter().enumerate().find(|(_, a)| a.is_core_library())?;
                    (Some(index), core)
                };
                (ordinal, owner, owner.find_type(ns, name)?)
            }
        };
        let token = definition.token();
        let mut element = ordinal.map_or(TypeHandle(token.0), |index| reference_handle(index, token.0));
        let mut name = crate::generics::without_assemblies(&crate::generics::type_def_full_name(owner, token)?);
        let scope = fnv1a32(fnv1a32(0x811c_9dc5, owner.assembly_name()?.as_bytes()), &[0]);
        let mut descriptors = Vec::with_capacity(depth);
        for level in 1..=depth {
            name.push('*');
            let hash = fnv1a32(scope, name.as_bytes());
            let handle = pointer_handle(ordinal, token.row(), level)?;
            descriptors.push(TypeMeta {
                handle,
                type_tag: hash,
                vtable: Vec::new(),
                finalizer_slot: None,
                itable: Vec::new(),
                base: None,
                pointee: Some(element),
                reflection_kind: POINTER_TYPE_KIND,
                words: Some(alloc::vec![0, 0, hash, 0].into_boxed_slice()),
                exported: false,
                laid_by_owner: false,
                full_name: Some(name.as_str().into()),
            });
            element = handle;
        }
        Some(descriptors)
    }

    fn descriptor_instantiations(&self) -> Vec<(String, Token)> {
        let mut types = self.required_instantiations();
        for &spec in &self.type_literals {
            if let Some(name) = self.literal_instantiation(spec)
                && !types.iter().any(|(other, _)| other == &name)
            {
                types.push((name, spec));
            }
        }
        for (name, spec) in self.value_instantiations() {
            if !types.iter().any(|(other, _)| other == &name) {
                types.push((name, spec));
            }
        }
        types
    }

    /// Reflection can see a type literal or an object created solely by a
    /// library. Read the descriptors with the library's own plan and references.
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    pub(crate) fn library_view(&self, assembly: &'a Assembly<'a>) -> Self {
        let references: Vec<_> = crate::generics::references_of_its_own_build(self.references(), assembly)
            .into_iter()
            .map(|index| self.references[index])
            .collect();
        // A library without virtual generic methods may still construct
        // types that reflection can observe (ECMA-335 6th ed II.9.4).
        let plan = self.plan_of(assembly).cloned().unwrap_or_else(|| {
            let first = assembly.tables().row_count(table::METHOD_DEF) + 1;
            crate::generics::MonoPlan::for_assembly_with_references(assembly, &references, first).unwrap_or_default()
        });
        Self::new(assembly).with_references(&references).with_monomorphized(plan)
    }

    /// A closed type reads the attributes of its definition. The definition's
    /// token belongs to its own image. Its arguments are in the caller's scope.
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    pub(crate) fn instantiation_owners(
        &self,
    ) -> impl Iterator<Item = (TypeHandle, &'a Assembly<'a>, Token, Vec<SigType>)> {
        self.descriptor_instantiations()
            .into_iter()
            .filter_map(|(name, spec)| {
                let (image, definition, args) = self.instantiated_parent_named(&name, spec)?;
                Some((crate::generics::instantiation_handle(&name), image, definition.token(), args))
            })
    }

    /// A [`TypeMeta`] per INSTANTIATION the attached [`MonoPlan`](crate::generics::MonoPlan) covers.
    ///
    /// # WHAT WAS ACTUALLY MISSING WAS THE TAG, NOT THE DESCRIPTOR
    ///
    /// An `Inst::Alloc` already carries the SUBSTITUTED payload size and reference offsets, and the
    /// emitters build a descriptor's words straight out of them -- so an instantiation's descriptor
    /// was being laid, with the right size and the right GC trace map. What it took from the
    /// resolver was the `type_tag`, by handle, and an instantiation had no entry: **`map_or(0, ..)`,
    /// so every instantiation's descriptor carried TAG ZERO.**
    ///
    /// **A zero tag is not a missing feature, it is the collapsed identity arriving through the
    /// tag word.** The tag is what `isinst`/`castclass` compares and what a catch clause matches, so
    /// `Box<int>` and `Box<string>` -- and every other type the table does not name -- would all
    /// answer as one identity. The Alloc site's own comment reasons that a type with no entry is
    /// harmless because "only virtual dispatch on it would be undefined"; that holds for the VTABLE
    /// and does not hold for the TAG.
    ///
    /// The tag comes from [`exception_tag_for_name`] of the canonical spelling -- the SAME function
    /// and therefore the same tag space every non-generic type's identity already comes from, which
    /// is why an instantiation needs no new hash and no new tag space.
    ///
    /// **`vtable` and `itable` COME FROM [`Self::instantiation_dispatch`], AND AN INSTANTIATION
    /// THAT CANNOT PRODUCE THEM IS DROPPED HERE RATHER THAN DESCRIBED WITHOUT THEM.** An empty
    /// vtable does not fail -- it dispatches to nothing, silently -- so "cannot describe" and
    /// "describe with no slots" must not be the same answer. Dropping is safe only because
    /// `build::refuse_undispatchable_instantiations` compares this table against the plan and
    /// REFUSES THE BUILD for anything missing: on its own, a drop here is a filter, and a filter
    /// let a program that hard-faults out of the door once already.
    ///
    /// **`exported` is `false` deliberately.** It only controls whether a LIBRARY lays a
    /// descriptor PROACTIVELY for a type it never allocates. An instantiation's symbol is
    /// assembly-independent by definition, so two libraries laying one proactively would define one
    /// symbol twice; a build lays it because it REACHES it, which is one definition per image.
    #[must_use]
    pub fn instantiation_descriptors(&self) -> Vec<TypeMeta> {
        let mut handles = alloc::collections::BTreeSet::new();
        self.descriptor_instantiations()
            .into_iter()
            .filter_map(|(name, spec)| {
                let name = name.as_str();
                let layout = self.instantiated_reference_layout_named(name, spec)
                    .or_else(|| self.constructed_box_layout(spec))
                    .or_else(|| self.element_value_layout(spec))?;
                let (vtable, itable) = self.instantiation_dispatch(name, spec)?;
                let definition = self.instantiated_parent_named(name, spec);
                let reflection_kind = definition
                    .as_ref()
                    .map_or(0, |(owner, d, _)| reflection_kind(owner, *d, self.references()));
                let base = definition
                    .and_then(|(owner, type_def, arguments)| self.base_edge(owner, type_def.extends(), &arguments));
                let boxes_as = self.nullable_value_box(spec, layout.size);
                let reflection_kind = if boxes_as.is_some() { NULLABLE_TYPE_KIND } else { reflection_kind };
                let mut words = alloc::vec![
                    layout.size,
                    layout.reference_offsets.len() as u32,
                    exception_tag_for_name("", name),
                    0,
                ];
                words.extend(layout.reference_offsets.iter().copied());
                if !handles.insert(layout.handle.0) {
                    return None;
                }
                Some(TypeMeta {
                    handle: layout.handle,
                    type_tag: exception_tag_for_name("", name),
                    vtable: vtable.entries,
                    finalizer_slot: vtable.finalizer_slot,
                    itable,
                    base,
                    pointee: boxes_as,
                    reflection_kind,
                    words: Some(words.into_boxed_slice()),
                    exported: false,
                    laid_by_owner: false,
                    full_name: Some(crate::generics::without_assemblies(name).into_boxed_str()),
                })
            })
            .collect()
    }

    fn required_instantiations(&self) -> Vec<(String, Token)> {
        let mut types: Vec<_> = self.mono.instantiations().into_iter()
            .filter(|(name, spec)| self.instantiated_parent_named(name, *spec)
                .is_some_and(|(_, def, _)| !def.is_value_type()))
            .map(|(name, spec)| (String::from(name), spec))
            .collect();
        // A struct with only fields can be boxed without any method of its own in the plan
        // (ECMA-335 6th ed III.4.1).
        for &spec in &self.box_target_tokens {
            if self.constructed_box_type(spec).is_some()
                && let Some(name) = self.closed_instantiation_name(spec)
                && !types.iter().any(|(other, _)| other == &name)
            {
                types.push((name, spec));
            }
        }
        types
    }

    /// A closed constructed type can be named in metadata without any call to its methods
    /// (ECMA-335 6th ed II.22.39).
    fn literal_instantiation(&self, spec: Token) -> Option<String> {
        if spec.table() != table::TYPE_SPEC {
            return None;
        }
        let sig = self.assembly.type_spec_signature(spec)?;
        if !matches!(sig, SigType::GenericInst { .. }) {
            return None;
        }
        let ty = crate::generics::sig_to_type_arg(self.assembly, &sig).ok()?;
        ty.is_closed().then(|| ty.name())
    }

    /// Every instantiation the attached plan carries that NEEDS a descriptor and did not get one
    /// from [`Self::instantiation_descriptors`] -- the set `build::refuse_undispatchable_instantiations`
    /// turns into a build error.
    ///
    /// **IT DIFFS AGAINST THE TABLE ACTUALLY PRODUCED RATHER THAN RE-DERIVING WHY.** Whatever
    /// [`Self::instantiation_dispatch`] declines tomorrow is refused tomorrow, with no second
    /// predicate to keep in step -- which is the whole reason the refusal moved out of the layout
    /// path in the first place.
    ///
    /// An unboxed struct is stored inline. A boxed struct also needs its closed type's descriptor
    /// (ECMA-335 6th ed I.8.2.4, III.4.1).
    #[must_use]
    pub fn undescribed_instantiations(&self) -> Vec<alloc::boxed::Box<str>> {
        let described = self.instantiation_descriptors();
        self.required_instantiations()
            .into_iter()
            .filter(|(name, _)| {
                let handle = crate::generics::instantiation_handle(name);
                !described.iter().any(|meta| meta.handle == handle)
            })
            .map(|(name, _)| name.into_boxed_str())
            .collect()
    }

    /// For an instantiation [`Self::undescribed_instantiations`] lists, the field that stops its
    /// LAYOUT -- `(Namespace.Type::field, the field's type)` -- or `None` when it lays out and what
    /// it lacks is a dispatch table.
    #[must_use]
    pub fn undescribed_instantiation_field(&self, name: &str) -> Option<(String, String)> {
        let (_, spec) = self
            .mono
            .instantiations()
            .into_iter()
            .find(|(carried, _)| *carried == name)?;
        if self
            .instantiated_reference_layout_named(name, spec)
            .is_some()
        {
            return None;
        }
        let (owner, type_def, arguments) = self.instantiated_parent_named(name, spec)?;
        let arguments = self.caller_resolved(&arguments)?;
        self.unlaid_chain_field(owner, type_def, &arguments)
    }

    /// The first instantiation the plan carries whose INTERFACE TABLE this tier cannot key, as
    /// `(instantiation, interface, argument)`, or `None` when every planned instantiation's
    /// interfaces can be keyed.
    ///
    /// **AN INTERFACE ENTRY IS FOUND BY THE INTERFACE's SPELLING, AND A REFERENCED GENERIC TYPE's
    /// INTERFACES ARE SPELLED IN ITS OWN ASSEMBLY's TABLES.** A generic class another assembly
    /// declares -- the corlib's `List<T>` and the `ListEnumerator<T>` its `GetEnumerator` returns --
    /// implements `IEnumerator<T>` through a `TypeSpec` row of that assembly. Closed over a type that
    /// assembly does not declare (a program's `Node`), the interface is spelled by reading the
    /// argument in the wrong assembly's tables, so its entries are keyed under a name no call site
    /// spells: a call through `IEnumerator<Node>` finds nothing and faults. Such an instantiation is
    /// refused at build, naming the instantiation, the interface and the argument, rather than
    /// built into an image that faults when the interface is called. The CLI's built-in types carry
    /// no token, so an argument such as `int` or `string` is spelled the same in every assembly and
    /// is never the cause.
    #[must_use]
    pub fn unkeyable_interface_instantiation(&self) -> Option<(String, String, String)> {
        for (name, spec) in self.mono.instantiations() {
            let Some((owner, type_def, arguments)) = self.instantiated_parent_named(name, spec)
            else {
                continue;
            };
            if core::ptr::eq(owner, self.assembly) {
                continue;
            }
            let Some(argument) = argument_owner_does_not_declare(owner, name) else {
                continue;
            };
            for (iface_token, in_force, ..) in self.interface_closure(owner, type_def, &arguments) {
                if iface_token.table() != table::TYPE_SPEC
                    || self.vector_support_interface(owner, type_def, iface_token, &in_force).is_some()
                {
                    continue;
                }
                let signature = owner.type_spec_signature(iface_token);
                if signature
                    .as_ref()
                    .is_some_and(|sig| crate::generics::substitute_sig(sig, &[]).is_some())
                {
                    continue;
                }
                let interface = signature
                    .and_then(|sig| match sig {
                        SigType::GenericInst { definition, .. } => match *definition {
                            SigType::Class(token) | SigType::ValueType(token) => {
                                owner.type_token_full_name(token).map(|(namespace, name)| {
                                    String::from(&*qualified_type_name(&namespace, &name))
                                })
                            }
                            _ => None,
                        },
                        _ => None,
                    })
                    .unwrap_or_else(|| String::from("a generic interface"));
                return Some((String::from(name), interface, argument));
            }
        }
        None
    }

    /// ONE INSTANTIATION'S DISPATCH TABLES: its vtable in slot order and its itable keyed by
    /// interface-method tag, both naming the MONOMORPHIZED bodies the plan already emits.
    ///
    /// # The vtable is numbered on the OPEN DEFINITION, and the call site leaves no choice
    ///
    /// A slot's identity is `(name, parameter key)` and the key is computed from the method's
    /// PARAMETERS, which substitution changes -- so numbering each instantiation from its own
    /// substituted signatures would give `Box<int>` and `Box<string>` different layouts. The caller
    /// cannot follow that: a `callvirt` on an instantiation names a `MemberRef` parented by the
    /// `TypeSpec`, whose signature is the DEFINITION's verbatim (ECMA-335 II.22.25), and a call
    /// through a BASE-typed reference names the base's own method. Both derive the slot from the
    /// definition's numbering, which is what [`Self::vtable_methods`] answers, so this asks the same
    /// function every ordinary type's table is built from. Numbering it any other way would leave
    /// the two sides agreeing only by accident.
    ///
    /// # What differs from an ordinary type is ONE mapping, and it is the parameter
    ///
    /// A slot the DEFINITION ITSELF declares resolves to the plan's body for
    /// `(instantiation, method, declared parameters)` -- **never to the definition's own rid**,
    /// which is a `stub()` that returns, because an open definition's body is never emitted. A slot
    /// inherited from a base in this assembly keeps its ordinary function index; one inherited from
    /// a REFERENCE keeps its extern symbol, exactly as [`Self::vtables`] leaves it.
    ///
    /// # A definition declared NEXT DOOR is the same rule read against the OWNER's tables
    ///
    /// **This is the shape a BCL generic takes**, so it is what stands between this tier and
    /// `List<T>`. Its rows -- bases, interfaces, method names, `MethodImpl` pairs -- live in the
    /// OWNER's tables and index nothing here, so the numbering comes from
    /// [`reference_vtable_slots`] over the owner and [`Self::interface_entries`] is pointed at the
    /// owner too. Only one thing is genuinely different from a reference-owned ORDINARY type: that
    /// walk names every slot by the symbol the owning object exports, and for a slot the OPEN
    /// DEFINITION declares no such symbol exists, because the library lowering skips an open
    /// definition's bodies. Those slots come back onto the rid path and reach the plan's
    /// monomorphized body; the inherited ones keep their externs.
    ///
    /// # What it refuses, and why each refusal is a wrong answer rather than a missing feature
    ///
    /// * **A base spelled as an instantiation** (`class C<T> : Base<T>`), in EITHER assembly. The
    ///   layout walk stops at a `TypeSpec` base, so the descriptor would omit the base's fields AND
    ///   its slots.
    /// * **A slot with no implementation to name** -- an abstract method of the definition (the plan
    ///   emits no body for a method with no CIL), or an inherited rid that is not a function of this
    ///   module. On the owner arm this also covers a rid that is not the definition's own at all,
    ///   where the this-assembly fallback would name an unrelated method that LINKS.
    ///
    /// `None` for every one of those, and the caller turns it into a build error rather than an
    /// image.
    /// The monomorphized body index for a slot INHERITED from a generic base -- looked up under
    /// the BASE's instantiation spelling rather than the derived one's.
    ///
    /// **A RID IS A ROW, AND A ROW BELONGS TO THE TYPE THAT DECLARES IT.** `Derived<int>`'s vtable
    /// carries a slot for `Base<T>.Corners`, whose rid names a method of `` Base`1 ``. Asked under
    /// `` Derived`1[System.Int32] `` the plan holds no such body, and the fallback then maps the rid
    /// through this assembly's FUNCTION INDEX -- which names whatever happens to sit at that row and
    /// links, so the dispatch reaches an unrelated body instead of failing.
    ///
    /// The arguments come from [`Self::cross_class_chain`], which composes each base's out of the
    /// ones in force, so `class D<T> : B<T>` and `class D<T> : B<int>` are spelled differently and
    /// correctly rather than both taking the derived type's list.
    ///
    /// `None` for a NON-generic base -- its slot's body IS an ordinary function at that rid and the
    /// caller's existing fallback is right for it -- and for a base declared in another assembly,
    /// whose spelling would be read out of the wrong world.
    fn inherited_instantiation_index(&self, chain: &[ChainLink<'a>], rid: u32) -> Option<u32> {
        for link in chain {
            if link.arguments.is_empty() || !core::ptr::eq(link.assembly, self.assembly) {
                continue;
            }
            let Some(method) = link.type_def.methods().find(|method| method.rid() == rid) else {
                continue;
            };
            let open = SigType::GenericInst {
                definition: alloc::boxed::Box::new(SigType::Class(link.type_def.token())),
                arguments: (0..link.arguments.len() as u32).map(SigType::Var).collect(),
            };
            let spelled = crate::generics::spell_sig_across(
                self.assembly,
                self.argument_world(),
                &open,
                &link.arguments,
            )?;
            return self.planned_method(&spelled, link.assembly, &method);
        }
        None
    }

    /// The vtable slots a REFERENCE-OWNED instantiation lays, with every implementation RESOLVED.
    ///
    /// [`reference_vtable_slots`] names **every** slot by the symbol its owning object exports,
    /// which is right for one INHERITED from a base -- an ordinary non-generic method the library
    /// lowered and exported -- and wrong for one the OPEN DEFINITION ITSELF declares. The library
    /// lowering SKIPS an open definition's bodies, because an open body's `!0` sizes nothing, so no
    /// such symbol is exported and only the PLAN holds the body. Left alone the slot would name an
    /// undefined symbol; rebound it reaches the monomorphized body for THIS instantiation.
    ///
    /// The same holds for a slot inherited from a base that is itself a constructed type: `Case<int>`,
    /// whose base is `Shelf<int>`, takes that type's body.
    ///
    /// The class that implements a slot is the one that declares the method which fills it
    /// ([`VSlot::filled`]). The slot's symbol does not say so where the class has two overloads that only
    /// its type parameters tell apart.
    ///
    /// **IT NEVER RETURNS A [`SlotImpl::Rid`], AND THAT IS THE INVARIANT ITS SECOND CALLER NEEDS.**
    /// A rid here indexes the OWNER's `MethodDef` table. A caller that resolved it against THIS
    /// assembly's function table would land on whatever sits at that row here -- an unrelated
    /// method, or a `stub()` that returns -- and BOTH LINK. So the rebind happens here, where the
    /// owner is still in hand, and a body the plan does not carry keeps the extern symbol rather
    /// than becoming an index into the wrong table.
    fn referenced_instantiation_slots(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        name: &str,
        arguments: &[SigType],
    ) -> Vec<VSlot<'a>> {
        let mut slots = reference_vtable_slots(&self.references, &self.mono, owner, type_def);
        let mut links = self.cross_class_chain(owner, type_def, arguments);
        links.reverse();
        self.name_constructed_bodies(&mut slots, &links, Some(name));
        slots
    }

    /// The vtable slots of an ordinary class that a referenced library declares, each with the body that runs
    /// for an object of it.
    ///
    /// The library's object exports the methods of its ordinary classes, and a slot names one by its symbol. A
    /// slot that the class inherits from a constructed type, `Case<int>` for `class Ints : Case<int>`, names
    /// that type's body, which the library's object has under [`instantiated_body_symbol`].
    fn library_class_slots(&self, owner: &'a Assembly<'a>, type_def: TypeDef<'a>) -> Vec<VSlot<'a>> {
        let mut slots = reference_vtable_slots(&self.references, &self.mono, owner, type_def);
        let mut links = self.cross_class_chain(owner, type_def, &[]);
        links.reverse();
        if links.iter().any(|link| !link.arguments.is_empty()) {
            self.name_constructed_bodies(&mut slots, &links, None);
        }
        slots
    }

    /// Whether the ordinary class `type_def`, which `owner` declares, has a constructed type among its base
    /// classes: `class Ints : Case<int>`, or a class below that.
    fn is_below_a_constructed_type(&self, owner: &'a Assembly<'a>, type_def: TypeDef<'a>) -> bool {
        self.cross_class_chain(owner, type_def, &[]).iter().any(|link| !link.arguments.is_empty())
    }

    /// Gives each slot of `slots` that a constructed type declares the body of that type. `links` runs from the
    /// class whose slots they are down to `object`, and `head` is that class's spelling where it is itself a
    /// constructed type of this build's plan. Any other slot keeps its symbol.
    fn name_constructed_bodies(&self, slots: &mut [VSlot<'a>], links: &[ChainLink<'a>], head: Option<&str>) {
        for slot in slots {
            if !matches!(slot.impl_, SlotImpl::Extern(_)) {
                continue;
            }
            let Some((depth, method)) = links.iter().enumerate().find_map(|(depth, link)| {
                let mut methods = link.type_def.methods();
                let method = methods.find(|method| same_row((link.assembly, method.rid()), slot.filled))?;
                Some((depth, method))
            }) else {
                continue;
            };
            let is_generic = decodable_signature(&method).is_none_or(|signature| signature.generic_param_count > 0);
            // A delegate type declares `Invoke` without CIL, because the runtime supplies the method (ECMA-335 6th ed II.14.6).
            // The plan of this build has a body for it, as for a method with CIL.
            let has_body = method.body().is_some() || method.is_runtime_impl();
            let body = if is_generic && slot.at.is_empty() || !has_body {
                None
            } else if depth == 0 {
                match head {
                    Some(name) if is_generic => self.constructed_generic_body(name, &links[0], method.rid(), &slot.at),
                    Some(name) => self.planned_method(name, links[0].assembly, &method),
                    None => None,
                }
                .map(SlotImpl::Mono)
            } else {
                self.constructed_base_body(&links[..=depth], &method, &slot.at)
            };
            if let Some(body) = body {
                slot.impl_ = body;
            }
        }
    }

    /// The body in this build's plan of the generic method at row `rid` that the constructed type spelled `name`, the class at `link`, has for
    /// the type arguments that a table's keys spell `at`.
    fn constructed_generic_body(&self, name: &str, link: &ChainLink<'a>, rid: u32, at: &str) -> Option<u32> {
        let declaring = crate::generics::type_def_full_name(link.assembly, link.type_def.token())?;
        let meant = |given: &[SigType]| instantiated_slot_key(self.argument_world(), "", given) == at;
        self.mono.constructed_method_body((&declaring, name), rid, &meant)
    }

    fn instantiation_dispatch(
        &self,
        name: &str,
        spec: Token,
    ) -> Option<(VirtualTable, Vec<(u32, VtableEntry)>)> {
        let (owner, type_def, arguments) = self.instantiated_parent_named(name, spec)?;
        let own = core::ptr::eq(owner, self.assembly);
        let slots = if own {
            self.vtable_methods_under(type_def, &arguments)
        } else {
            self.referenced_instantiation_slots(owner, type_def, name, &arguments)
        };
        let inherited_chain = self.cross_class_chain(owner, type_def, &arguments);
        let resolve = |rid: u32| -> Option<u32> {
            match type_def.methods().find(|method| method.rid() == rid) {
                Some(method) => self.planned_method(name, owner, &method),
                None => self
                    .inherited_instantiation_index(&inherited_chain, rid)
                    .or_else(|| own.then(|| self.function_index(rid)).flatten()),
            }
        };
        let vtable = slot_entries(self, &slots, &resolve)?;
        let itable = self.interface_entries(owner, type_def, &slots, &arguments, &resolve);
        Some((vtable, itable))
    }

    /// `System.String`'s own [`TypeMeta`] -- the vtable every STRING dispatches through, and the
    /// identity every type test on one compares against.
    ///
    /// Everything that reaches a string through its header -- `s.ToString()`, `o.GetHashCode()`,
    /// `o.Equals(s)`, `o is string`, `"x" + n` -- resolves against this. The WORDS it is laid with
    /// are the array form, which is [`string_descriptor_words`]' decision, not this one's.
    ///
    /// Answers in both directions the emitter meets, exactly as [`system_array_meta`](Self::system_array_meta)
    /// does: this-assembly when building corlib, reference-owned in a program.
    #[must_use]
    pub fn string_type_meta(&self) -> Option<TypeMeta> {
        self.system_namespace_meta("String")
    }

    /// The [`TypeMeta`] of the class a `Type` object dispatches as -- the header of the `Type` object
    /// every descriptor carries ([`lamella_ir::Inst::TypeObject`]), so a virtual call on a `Type`
    /// (`FullName`, `ToString`, `Equals`) dispatches through this vtable like a call on any object.
    ///
    /// That class is `System.RuntimeType`, the class of the runtime's own `Type` objects, where a
    /// corlib declares it: `System.Type` is abstract, and the bodies of its abstract members are
    /// `RuntimeType`'s overrides, so `Type`'s own slots for them hold no body. A corlib that declares
    /// no `RuntimeType` keeps those bodies on a concrete `System.Type`, which answers instead.
    ///
    /// Answers in both directions, as [`string_type_meta`](Self::string_type_meta) does: this-assembly
    /// when building corlib, reference-owned in a program.
    ///
    /// The choice is made on whether `RuntimeType` is DECLARED, never on whether its description
    /// was found: a corlib that declares it and a description that went missing would otherwise
    /// fall back to `Type`'s bodiless slots without a word.
    #[must_use]
    pub fn type_object_class_meta(&self) -> Option<TypeMeta> {
        let declared = |name: &str| {
            self.assembly.type_defs().any(|type_def| {
                self.assembly
                    .type_token_name(type_def.token())
                    .is_some_and(|n| n.namespace == "System" && n.name == name)
            }) || self.find_reference_type("System", name).is_some()
        };
        self.system_namespace_meta(if declared("RuntimeType") { "RuntimeType" } else { "Type" })
    }

    /// The [`TypeMeta`] of `System.<name>`, declared by this assembly or by a reference.
    fn system_namespace_meta(&self, name: &str) -> Option<TypeMeta> {
        let own = self.assembly.type_defs().find(|type_def| {
            self.assembly
                .type_token_name(type_def.token())
                .is_some_and(|n| n.namespace == "System" && n.name == name)
        });
        if let Some(type_def) = own {
            let handle = TypeHandle(type_def.token().0);
            return self
                .type_descriptors()
                .into_iter()
                .find(|meta| meta.handle == handle);
        }
        let (ordinal, _, type_def) = self.find_reference_type("System", name)?;
        self.reference_type_meta(reference_handle(ordinal, type_def.token().0))
    }

    /// `System.String`'s canonical HANDLE for this build -- the identity, where
    /// [`string_type_meta`](Self::string_type_meta) is the description.
    ///
    /// The two are not the same question, and a self-contained build is where they come apart:
    /// [`string_type_meta`](Self::string_type_meta) answers only when a corlib is attached, because a
    /// description needs the owner's vtable to be read out of. An identity needs no owner. So on a
    /// tier that attaches no references -- the browser `.wasm`, which takes one assembly -- the meta
    /// is `None` while the handle is still perfectly well defined: it is the raw `TypeRef` token,
    /// which is the identity [`qualified_type_handle`](Self::qualified_type_handle) already mints
    /// there for every other consumer of the type.
    ///
    /// That is what makes a string LITERAL's header and a `string[]`'s `element_desc@16` name ONE
    /// descriptor. They reach the type by different routes -- a literal names it nowhere in the
    /// metadata at all -- so without one function answering for both, they name two, and a legal
    /// covariant store into a `string[]` compares a literal's identity against a different address
    /// and refuses.
    ///
    /// `None` only when the assembly neither declares nor references `System.String`, which is a
    /// program with no strings in it.
    #[must_use]
    pub fn string_type_handle(&self) -> Option<TypeHandle> {
        let own = self.assembly.type_defs().find(|type_def| {
            self.assembly
                .type_token_name(type_def.token())
                .is_some_and(|name| name.namespace == "System" && name.name == "String")
        });
        if let Some(type_def) = own {
            return Some(TypeHandle(type_def.token().0));
        }
        let type_ref = self.assembly.type_refs().find(|type_ref| {
            type_ref
                .name()
                .is_some_and(|name| name.namespace == "System" && name.name == "String")
        })?;
        Some(self.qualified_type_handle(type_ref.token()))
    }

    /// The identity this build gives a row-free `System` type (a primitive, `String` or `Object`):
    /// this assembly's definition, else the first reference's. Resolved own-assembly first, as
    /// [`resolve_value_type_def`] resolves a value type, because a body lowered out of the corlib is
    /// read against the corlib itself with no references attached. `None` when no assembly in the
    /// build defines the type.
    fn row_free_definition(&self, namespace: &str, name: &str) -> Option<TypeHandle> {
        self.assembly
            .find_type(namespace, name)
            .map(|type_def| TypeHandle(type_def.token().0))
            .or_else(|| {
                self.find_reference_type(namespace, name)
                    .map(|(ordinal, _, type_def)| reference_handle(ordinal, type_def.token().0))
            })
    }

    /// The description of a `string[]` that no instruction names, as the startup allocates for a
    /// program's `Main(string[] args)`: the same descriptor a `new string[n]` in the program names,
    /// so the array is a `string[]` and an `object[]` to every cast. `System.String`'s identity is
    /// its definition in the build ([`row_free_definition`](Self::row_free_definition)), else the
    /// one [`string_type_handle`](Self::string_type_handle) gives a build with no references. `None`
    /// when the build neither defines nor references `System.String`.
    pub(crate) fn string_array_element(&self) -> Option<ArrayElement> {
        let string = self
            .row_free_definition("System", "String")
            .or_else(|| self.string_type_handle())?;
        Some(row_free_array_element("System", "String", string))
    }

    /// The description of an array that a body makes of a type parameter, `new T[n]`, where the argument is the row-free `System` type
    /// `namespace.name` ([`row_free_element_name`]).
    ///
    /// The element is the type's definition in the build. A module that is built with no class library beside it has none, and the
    /// element is then the row by which the module names the type, the one that `new long[n]` names there. Where it has no such row
    /// either, the array names no element, and its own identity is all that a cast asks of its elements: their kind and their cast
    /// class.
    fn array_of_a_row_free_type(&self, namespace: &str, name: &str) -> ArrayElement {
        let named = || {
            let mut rows = self.assembly.type_refs();
            let row = rows.find(|row| row.name().is_some_and(|own| (own.namespace, own.name) == (namespace, name)))?;
            Some(self.qualified_type_handle(row.token()))
        };
        match self.row_free_definition(namespace, name).or_else(named) {
            Some(element) => row_free_array_element(namespace, name, element),
            None => {
                let described = row_free_array_element(namespace, name, TypeHandle(0));
                let of_these_elements = described.element_kind | described.element_cast_class << 8;
                ArrayElement {
                    handle: lamella_ir::synthetic_array_handle(of_these_elements),
                    element: None,
                    ..described
                }
            }
        }
    }

    /// `System.Array`'s own [`TypeMeta`] -- the vtable EVERY array type dispatches through.
    ///
    /// An array type has no metadata row, so it has no meta of its own to find; but every array IS a
    /// `System.Array`, and a `callvirt` on an array receiver resolves its slot in `System.Array`'s
    /// numbering ([`virtual_slot`](Self::virtual_slot) asks the DECLARING type). So the slots an array
    /// descriptor must carry are exactly these, and the two agree because they come from one place.
    ///
    /// Answers for both directions the emitter meets: this-assembly (building corlib itself, where
    /// `System.Array` is a TypeDef) and reference-owned (a program, where the slots are corlib's
    /// exported symbols reached across the link -- the same shape an inherited vtable slot already
    /// takes). `None` without a resolvable `System.Array`, which leaves arrays exactly as they were.
    #[must_use]
    pub fn system_array_meta(&self) -> Option<TypeMeta> {
        let own = self.assembly.type_defs().find(|type_def| {
            self.assembly
                .type_token_name(type_def.token())
                .is_some_and(|name| name.namespace == "System" && name.name == "Array")
        });
        if let Some(type_def) = own {
            let handle = TypeHandle(type_def.token().0);
            return self
                .type_descriptors()
                .into_iter()
                .find(|meta| meta.handle == handle);
        }
        let (ordinal, _, type_def) = self.find_reference_type("System", "Array")?;
        self.reference_type_meta(reference_handle(ordinal, type_def.token().0))
    }

    /// The descriptor for a REFERENCED-assembly (corlib) type the program ALLOCATES but does not
    /// declare -- e.g. `new StringBuilder()`. Its vtable is numbered ENTIRELY within the reference,
    /// each slot the corlib's exported extern symbol, so a `callvirt` on a program-allocated corlib
    /// object dispatches to the corlib's most-derived override (and the descriptor's vtable relocs
    /// keep those library methods alive through gc). `base` carries the owner's OWN base as a
    /// reference-owned handle (resolved across the attached references when the owner extends a
    /// type from one of ITS references), so a `castclass`/`isinst` chain scan crosses the
    /// assembly boundary, and its itable is the owner's own, built from the owner's `InterfaceImpl` rows.
    /// `None` without a reference, or if the handle is not a reference TypeDef.
    pub fn reference_type_meta(&self, handle: TypeHandle) -> Option<TypeMeta> {
        let (ordinal, token) = reference_handle_parts(handle)?;
        let reference = *self.references.get(ordinal)?;
        let type_def = reference.type_def(token & 0x00ff_ffff)?;
        // Reflection can name an open definition. Only its constructed types
        // have bodies to put in the dispatch tables.
        let open = is_generic_definition(reference, &type_def);
        let laid_by_owner = !open && self.is_below_a_constructed_type(reference, type_def);
        let vtable = if open {
            VirtualTable::default()
        } else {
            let slots = self.library_class_slots(reference, type_def);
            slot_entries(self, &slots, &|rid| Some(rid))?
        };
        let name = reference.type_token_name(type_def.token())?;
        let extends = type_def.extends();
        let base = if extends.row() == 0 {
            None
        } else if extends.table() == table::TYPE_DEF {
            Some(reference_handle(ordinal, extends.0))
        } else {
            self.reference_type_of(reference, extends)
                .map(|(base_ordinal, _, base_td)| reference_handle(base_ordinal, base_td.token().0))
        };
        Some(TypeMeta {
            handle,
            type_tag: reference.exception_tag(type_def.token()),
            full_name: dotnet_type_name(reference, type_def.token()),
            vtable: vtable.entries,
            finalizer_slot: vtable.finalizer_slot,
            itable: if open || laid_by_owner {
                Vec::new()
            } else {
                self.reference_itable(reference, type_def)
            },
            base,
            pointee: None,
            reflection_kind: reflection_kind(reference, type_def, self.references()),
            words: self
                .reference_layout_of(reference, type_def)
                .map(|layout| (layout.size, layout.reference_offsets))
                .or_else(|| {
                    primitive_value_size(name.namespace, name.name)
                        .or_else(|| native_int_size(name.namespace, name.name))
                        .map(|size| (size, Vec::new()))
                })
                .or_else(|| {
                    reference
                        .value_type_layout(type_def.token(), &TargetLayout::ilp32())
                        .ok()
                        .map(|layout| (layout.size, layout.reference_offsets))
                })
                .map(|(size, reference_offsets)| {
                    if name.namespace == "System" && name.name == "String" {
                        return string_descriptor_words(reference.exception_tag(type_def.token()))
                            .to_vec()
                            .into_boxed_slice();
                    }
                    let mut w = alloc::vec![
                        size,
                        reference_offsets.len() as u32,
                        reference.exception_tag(type_def.token()),
                        0
                    ];
                    w.extend(reference_offsets.iter().copied());
                    w.into_boxed_slice()
                }),
            exported: true,
            laid_by_owner,
        })
    }

    /// The itable of a REFERENCE-owned type -- [`itables`](Self::itables)' derivation run from the
    /// OWNER's metadata instead of this assembly's, so a program that allocates a library type
    /// (`new IfaceLib.Sensor()`, `new Rp2350I2cDriver()`) emits a descriptor that can dispatch an
    /// interface method on it. The program declares neither the interface nor the `InterfaceImpl`
    /// rows, so nothing about the map is visible here: every row is read from the assembly that
    /// DECLARES the link, and each interface `TypeRef` resolves across the attached references by
    /// name ([`Self::find_reference_type`] -- the one rule everywhere), which is what carries the
    /// 3-assembly BSP shape (interface in one library, implementor in another).
    ///
    /// The chain is walked with [`Self::cross_class_chain`], so an interface implemented on a BASE
    /// -- across a further assembly boundary -- is found too (`Rp2350I2cDriver` inheriting
    /// `I2cDriver`'s `IDisposable`, the `using (var d = new Rp2350I2cDriver())` shape). The
    /// implementations come from [`reference_vtable_slots`], which already resolves each interface
    /// method to its MOST-DERIVED override and names it by its stable extern symbol -- so every
    /// entry is an [`VtableEntry::Extern`] the linker resolves against the owning library object,
    /// the same reloc family an inherited vtable slot rides.
    ///
    /// An explicit implementation names the method in its declaring assembly. A public
    /// reimplementation selects a virtual slot whose numbering comes from that assembly.
    fn reference_itable(
        &self,
        reference: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
    ) -> Vec<(u32, VtableEntry)> {
        let impls = reference_vtable_slots(&self.references, &self.mono, reference, type_def);
        let mut entries = self.marker_entries(reference, type_def, &[]);
        let mut chain = self.cross_class_chain(reference, type_def, &[]);
        chain.reverse();
        for class in &chain {
            let ChainLink { assembly: link_assembly, type_def: link, .. } = class;
            let table = self.own_table(class);
            for iface_token in link.interfaces() {
                let Some((iface_assembly, iface, identity)) =
                    self.interface_link(link_assembly, iface_token, &[])
                else {
                    continue;
                };
                let iface_name = identity.type_name();
                let row_arguments = key_arguments(link_assembly, iface_token, &[]);
                for method in iface.methods() {
                    let Some(name) = method.name() else { continue };
                    let Some(signature) = decodable_signature(&method) else {
                        continue;
                    };
                    let returns = return_key(iface_assembly, &method, &row_arguments);
                    for (tag, key) in self.interface_method_keys(iface_assembly, &iface_name, name, &signature, &row_arguments) {
                        if entries.iter().any(|(t, _)| *t == tag) {
                            continue;
                        }
                        let place = implementing_slot(&table, name, &key, &returns);
                        let Some(slot) = place.and_then(|place| impls.get(place)) else {
                            continue;
                        };
                        if let Some(entry) = slot_entry(slot, &|rid| Some(rid)) {
                            entries.push((tag, entry));
                        }
                    }
                }
            }
        }
        self.fold_explicit_itable_entries(
            &chain,
            &|index| slot_entry(impls.get(index)?, &Some),
            &|links, body| {
                let link = links.last()?;
                reference_explicit_entry(link.assembly, link.type_def, body)
            },
            &mut entries,
        );
        entries
    }

    /// Each this-module type's immediate base, as `(handle, base_handle)`: a this-module TypeDef
    /// keeps its raw handle, and a TypeRef base that RESOLVES through the attached references
    /// becomes the reference-owned handle -- the cross-assembly base_ptr EDGE a
    /// `castclass`/`isinst` chain scan follows into the owner's descriptors. An UNRESOLVED
    /// TypeRef base (no references attached -- the single-assembly build) stays `None`, so the
    /// chain terminates at the assembly boundary exactly as before. The backend walks this to lay
    /// the TypeDesc base_ptr chain. Keyed by `TypeHandle(token.0)`, like
    /// [`type_tags`](Self::type_tags).
    #[must_use]
    pub fn base_handles(&self) -> Vec<(TypeHandle, Option<TypeHandle>)> {
        self.assembly
            .type_defs()
            .map(|type_def| {
                let base = self.base_edge(self.assembly, type_def.extends(), &[]);
                (TypeHandle(type_def.token().0), base)
            })
            .collect()
    }

    /// ONE PLACE A BASE-POINTER EDGE IS DECIDED, for a type whose `extends` is `base` read in
    /// `owner`'s world with `arguments` in force.
    ///
    /// **THE EMITTED CHAIN IS WHAT `castclass`'s SCAN WALKS**, and two readings of this rule would be
    /// two chains: [`Self::base_handles`] lays the edge for an ordinary TypeDef and
    /// [`Self::instantiation_descriptors`] for an instantiation, so both ask here rather than each
    /// deciding for itself.
    ///
    /// # A generic base's edge is the INSTANTIATION's, never the DEFINITION's
    ///
    /// `class Derived : Base<int>` spells its base as a `TypeSpec` (II.22.37 admits one), and the
    /// honest edge points at `` Base`1[System.Int32] ``'s descriptor. Pointing at `` Base`1 ``'s own
    /// would reach `System.Object` correctly and make `o is Base<string>` true for a `Derived :
    /// Base<int>` the day a constructed target reaches this scan -- **a collapse arriving through
    /// the chain rather than through the tag, and worse than the gap it closes.**
    ///
    /// # `None` terminates the chain, and that is the SAFE direction
    ///
    /// A short chain REFUSES a valid cast, which is loud and lands as `InvalidCastException`. A
    /// wrong edge ACCEPTS an invalid one, which is silent. So every case this cannot decide exactly
    /// -- a base whose instantiation is not in the plan and therefore has no descriptor to point at,
    /// an owner that is not among the references -- answers `None` rather than approximately.
    ///
    /// # A named base is a row of `owner`'s tables
    ///
    /// The definition of `` KeyValuePair`2 `` is the class library's, and so is the row that names
    /// `System.ValueType` as its base. The edge then names that type as every other handle of this build
    /// does, by the reference that declares it.
    fn base_edge(
        &self,
        owner: &'a Assembly<'a>,
        base: Token,
        arguments: &[SigType],
    ) -> Option<TypeHandle> {
        if base.row() == 0 {
            return None;
        }
        if base.table() == table::TYPE_DEF && core::ptr::eq(owner, self.assembly) {
            return Some(TypeHandle(base.0));
        }
        if base.table() == table::TYPE_SPEC {
            let signature = owner.type_spec_signature(base)?;
            let name = if arguments.is_empty() {
                crate::generics::spell_sig(owner, &signature)?
            } else {
                crate::generics::spell_sig_across(
                    owner,
                    self.argument_world(),
                    &signature,
                    arguments,
                )?
            };
            return self
                .mono
                .instantiations()
                .iter()
                .any(|(carried, _)| *carried == name)
                .then(|| crate::generics::instantiation_handle(&name));
        }
        if core::ptr::eq(owner, self.assembly) {
            let qualified = self.qualified_type_handle(base);
            return reference_handle_parts(qualified).is_some().then_some(qualified);
        }
        let (home, _, definition) = self.type_home(owner, base)?;
        let ordinal = match home {
            Some(ordinal) => ordinal,
            None => self.references.iter().position(|&reference| core::ptr::eq(reference, owner))?,
        };
        Some(reference_handle(ordinal, definition.token().0))
    }

    /// Every interface token `type_def` answers for, deduplicated, each paired with the type
    /// ARGUMENTS ITS OWN ROW MUST CLOSE UNDER: its own `InterfaceImpl` rows, its BASES' rows (a
    /// derived class inherits them), and the rows of each interface reached (an interface may extend
    /// others, and implementing IA implements what IA extends).
    ///
    /// **THE ARGUMENTS ARE PER-TOKEN BECAUSE A ROW IS SPELLED WHERE IT WAS DECLARED.**
    /// `` Bag`1<T> : IBox`1<!0> `` puts an OPEN signature in the row, and `!0` means the parameter of
    /// `Bag` -- not of whatever inherited it. Returning bare tokens forced the one caller to close
    /// every row under the arguments of the type it was BUILDING, which for `class IntBag : Bag<int>`
    /// is EMPTY: [`Self::interface_link`] declines what it cannot close, so the row was dropped and
    /// the derived type answered for no interface at all. The composition that closes it is the one
    /// [`assembly_base_chain`] already performs for slot binding, which is why this walks that chain
    /// rather than keeping a second one of its own.
    ///
    /// **AN INTERFACE EXTENDING A GENERIC INTERFACE IS NOT IN THE CLOSURE.** The drain follows only
    /// `TypeDef` entries, so the rows an `` IBox`1<T> : IOther`1<!0> `` declares are never read, and
    /// a caller must not read "every interface token" as covering that shape.
    ///
    /// **AND IT COSTS NOTHING, BECAUSE A C# COMPILER WRITES THE FLATTENED TRANSITIVE SET INTO THE
    /// IMPLEMENTING TYPE'S OWN ROWS.** A class reaching `IBase<int>` only through `IDerived<int>`
    /// still carries a row naming `IBase<int>` directly, so the closure never needs the extends
    /// edge. That is a property of the PRODUCER rather than of this walk: a producer that stopped
    /// flattening would make this limit reachable, and the failure is a `callvirt` finding no itable
    /// entry.
    ///
    /// Bounded against a malformed cyclic base or interface graph rather than trusting the metadata.
    ///
    /// `assembly` is the one `type_def`'s ROWS ARE WRITTEN IN, which is this module's for an
    /// ordinary type and the OWNER's for an instantiation of a definition declared next door. Every
    /// token read here -- a base row, an interface row -- indexes that assembly's tables and means
    /// nothing in any other, so it is a parameter rather than `self.assembly`.
    ///
    /// `arguments` are the ones in force at `type_def` itself -- an instantiation's, or empty for an
    /// ordinary type -- and seed the composition down the chain.
    ///
    /// The last part of each answer says which class lists the interface, or an interface that requires it: `type_def`
    /// itself is 0, and its base class 1. The nearest class's come first, because that class decides which
    /// of its methods implement the interface's ([`implementing_slot`]).
    fn interface_closure(
        &self,
        assembly: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
    ) -> Vec<(Token, Vec<SigType>, usize)> {
        let mut closed: Vec<(Token, Vec<SigType>, usize)> = Vec::new();
        let mut budget = 256;
        let chain = assembly_base_chain_under(assembly, type_def, arguments, &[]);
        for (listed, link) in chain.into_iter().enumerate() {
            let own = link.type_def.interfaces();
            let mut queue: Vec<(Token, Vec<SigType>)> = own.map(|token| (token, link.in_force.clone())).collect();
            let mut i = 0;
            while let Some((token, in_force)) = queue.get(i).cloned() {
                i += 1;
                budget -= 1;
                if budget == 0 {
                    return closed;
                }
                if closed
                    .iter()
                    .any(|(t, args, ..)| t.0 == token.0 && *args == in_force)
                {
                    continue;
                }
                if token.table() == table::TYPE_DEF
                    && let Some(iface) = assembly.type_def(token.row())
                {
                    queue.extend(iface.interfaces().map(|t| (t, Vec::new())));
                }
                closed.push((token, in_force, listed));
            }
        }
        closed
    }

    /// The INTERFACE a `MethodImpl` row's declaration column names and the dispatch TAGS it carries,
    /// or `None` if the row is not interface dispatch at all.
    ///
    /// The two travel together because a caller walking a base chain needs both and they come from one
    /// resolution: the tag keys the itable entry, and the interface name is what decides whether a more
    /// derived type has RE-IMPLEMENTED the mapping this row establishes.
    ///
    /// An ordinary method has one tag. A generic one has a tag for each list of type arguments that the assembly which declares the interface
    /// calls it with, as in [`Self::interface_method_keys`], and each stands beside what a slot's key ends with for the list ([`VSlot::at`]).
    ///
    /// `MethodImpl` covers BOTH explicit interface implementations and explicit overrides of a base
    /// CLASS's virtual, and only the first belongs in an itable -- a class virtual is a vtable SLOT, and
    /// putting it in the itable would key a slot by a tag no `callvirt` derives. So the declaring type
    /// must actually be an interface, checked in this assembly first and then across the references, and
    /// anything undecidable is DECLINED rather than guessed.
    ///
    /// `assembly` is the one the `MethodImpl` row and its declaration token are written in -- this
    /// module's for an ordinary type, the OWNER's for a type declared next door.
    fn explicit_interface_dispatch(
        &self,
        assembly: &'a Assembly<'a>,
        declaration: Token,
        arguments: &[SigType],
    ) -> Option<(String, Vec<InterfaceTag>)> {
        let declared = assembly.resolve_method(declaration)?;
        if declared.declaring_type.is_none() {
            return self.constructed_interface_dispatch(assembly, declaration, &declared, arguments);
        }
        let (_, home, interface_def) = self.method_home(assembly, declaration)?;
        if !interface_def.is_interface() {
            return None;
        }
        let interface = InterfaceIdentity::named(home, interface_def.token())?;
        let tags = self.interface_method_tags(assembly, &interface.type_name(), declared.name?, declared.signature.as_ref()?)?;
        Some((identified_type_name(home, interface_def.token())?, tags))
    }

    /// The tags of the interface method that a `MethodImpl` row of `assembly` names, by its interface, its name and the signature in the row.
    ///
    /// The lists of type arguments are those of the assembly's own plan. That has the calls of each library that the assembly references as well,
    /// where one of the assembly's types answers them.
    fn interface_method_tags(
        &self,
        assembly: &Assembly<'_>,
        interface: &TypeName,
        name: &str,
        signature: &MethodSig,
    ) -> Option<Vec<InterfaceTag>> {
        let parameters = &signature.parameters;
        if signature.generic_param_count == 0 {
            return Some(alloc::vec![(interface_method_tag(assembly, interface, name, parameters)?, String::new())]);
        }
        let Some(plan) = self.plan_of(assembly) else {
            return Some(Vec::new());
        };
        let lists = plan.virtual_method_instantiations(name, signature.generic_param_count, parameters);
        let tagged = lists.into_iter().filter_map(|of| {
            let tag = instantiated_interface_method_tag(assembly, interface, name, parameters, assembly, of)?;
            Some((tag, instantiated_slot_key(assembly, "", of)))
        });
        Some(tagged.collect())
    }

    /// Whether the program itself calls, through a generic interface such as
    /// `IList<int>`, a member that this library method implements explicitly.
    /// The MethodImpl rows of the method's class name that member (ECMA-335,
    /// II.22.27). The interface and the member's name are compared, not the
    /// type arguments and not the overload, so the answer can also be `true`
    /// for a method that the program does not call. The dispatch table below
    /// has no entry for such a method, so the linker cannot tell from it.
    #[cfg(feature = "riscv32")]
    pub(crate) fn references_constructed_override(&self, body: &crate::generics::MonoBody) -> bool {
        let crate::generics::BodyOwner::Reference(ordinal) = body.owner else { return false };
        let Some(&owner) = self.references.get(usize::from(ordinal)) else { return true };
        let method = Token::new(table::METHOD_DEF, body.rid);
        let Some(class) = owner.method_def_owner(method) else { return true };
        class.method_impls().any(|(implementation, declaration)| {
            if implementation != method || declaration.table() != table::MEMBER_REF {
                return false;
            }
            let Some(member) = owner.member_ref(declaration.row()) else { return true };
            let Some(interface) = generic_base_definition(owner, member.parent()) else { return false };
            self.assembly.member_refs().any(|call| {
                call.name() == member.name()
                    && generic_base_definition(self.assembly, call.parent()).is_some_and(|target| {
                        one_type(self.references(), (owner, interface), (self.assembly, target))
                    })
            })
        })
    }

    /// [`Self::explicit_interface_dispatch`]'s CONSTRUCTED-INTERFACE arm: the `MethodImpl`
    /// declaration for `int IBox<int>.Get()` is a `MemberRef` parented by a `TypeSpec`, and a
    /// `TypeSpec` carries a SIGNATURE rather than a name.
    ///
    /// **AN INTERFACE IDENTITY IS DERIVED IN THREE PLACES AND ALL THREE SPELL IT THE SAME WAY.**
    /// [`InterfaceIdentity`] names the other two -- the itable side closing an `InterfaceImpl`
    /// row, and the call site closing the `TypeSpec` its `MemberRef` is parented by -- and requires
    /// that they produce the same bytes. This is the `MethodImpl` side, and it reaches the identity
    /// through that same one speller, so the three agree by construction rather than by three
    /// implementations that match today.
    ///
    /// **DECLINED RATHER THAN GUESSED when the row is written in ANOTHER assembly**, because
    /// closing a spec reads THIS resolver's instantiation against THIS resolver's tables: a tag
    /// spelled out of the wrong world would be a WRONG entry where the bug being fixed is a MISSING
    /// one, and a wrong entry dispatches somewhere plausible instead of trapping.
    fn constructed_interface_dispatch(
        &self,
        assembly: &'a Assembly<'a>,
        declaration: Token,
        declared: &ResolvedMethod<'a>,
        arguments: &[SigType],
    ) -> Option<(String, Vec<InterfaceTag>)> {
        if !core::ptr::eq(assembly, self.assembly) || declaration.table() != table::MEMBER_REF {
            return None;
        }
        let parent = assembly.member_ref(declaration.row())?.parent();
        if parent.table() != table::TYPE_SPEC {
            return None;
        }
        let (_, interface, _) = self.instantiated_parent(parent)?;
        if !interface.is_interface() {
            return None;
        }
        let signature = assembly.type_spec_signature(parent)?;
        let closed = if arguments.is_empty() {
            signature
        } else {
            crate::generics::substitute_sig(&signature, arguments).unwrap_or(signature)
        };
        let identity = InterfaceIdentity::instantiated(self.assembly, &closed)?;
        let spelled = identity.type_name();
        let tags = self.interface_method_tags(assembly, &spelled, declared.name?, declared.signature.as_ref()?)?;
        Some((joined_full_name(&spelled), tags))
    }

    /// A derived class can replace an inherited explicit implementation one member at a time
    /// (ECMA-335 6th ed II.12.2). The most derived class that lists the interface again maps each
    /// of its members afresh, from itself toward its bases (ECMA-334 2nd ed 20.4.2 and 20.4.4): the
    /// first class there that declares a matching public instance virtual method implements the
    /// member, whether or not that class lists the interface itself, and when none does before the
    /// class with the explicit implementation, that implementation stays. The slot number stays
    /// fixed when a subclass hides the method.
    ///
    /// A generic method has a slot for each list of type arguments, and `at` says which is meant ([`VSlot::at`]). It is empty for any
    /// other method.
    fn reimplementation_slot(
        &self,
        nearer: &[ChainLink<'a>],
        base: &ChainLink<'a>,
        interface: &str,
        declaration: Token,
        at: &str,
    ) -> Option<usize> {
        let declared = base.assembly.resolve_method(declaration)?;
        let name = declared.name?;
        let signature = declared.signature?;
        let parent = match declaration.table() {
            table::MEMBER_REF => Some(base.assembly.member_ref(declaration.row())?.parent()),
            _ => None,
        };
        let arguments = match parent {
            Some(spec) if spec.table() == table::TYPE_SPEC => {
                composed_base_instantiation(base.assembly, spec, &base.arguments)?.1
            }
            _ => Vec::new(),
        };
        let types = implementation_types(base.assembly, &signature, &arguments)?;
        let lists_interface = |link: &ChainLink<'a>| {
            link.type_def.interfaces().any(|token| {
                let identity = if token.table() == table::TYPE_SPEC {
                    composed_base_instantiation(link.assembly, token, &link.arguments)
                        .map(|(name, _)| name)
                } else {
                    identified_type_name(link.assembly, token)
                };
                identity.as_deref() == Some(interface)
            })
        };
        let relisted = nearer.iter().position(lists_interface)?;
        nearer[relisted..].iter().find_map(|link| {
            let method = link.type_def.methods().find(|method| {
                method.name() == Some(name)
                    && method.is_virtual()
                    && !method.is_static()
                    && method.flags() & 0x7 == 0x6
                    && decodable_signature(method).is_some_and(|candidate| {
                        candidate.generic_param_count == signature.generic_param_count
                            && candidate.is_vararg == signature.is_vararg
                            && implementation_types(link.assembly, &candidate, &link.arguments)
                                .as_ref() == Some(&types)
                    })
            })?;
            if core::ptr::eq(link.assembly, self.assembly) || !at.is_empty() {
                let found = (link.assembly, method.rid());
                return self
                    .own_table(link)
                    .iter()
                    .position(|slot| slot.at == at && slot.own.iter().any(|&row| same_row(row, found)));
            }
            let entry = reference_explicit_entry(link.assembly, link.type_def, method.token())?;
            reference_vtable_slots(&self.references, &self.mono, link.assembly, link.type_def)
                .iter()
                .position(|slot| slot_entry(slot, &Some).as_ref() == Some(&entry))
        })
    }

    /// Visit the class chain from the receiver to its bases. The nearest `MethodImpl` for a
    /// member takes precedence, unless a nearer class declares a public reimplementation.
    /// `body_impl` gets the chain down to the class that declares the body. A generic method's body is
    /// the plan's, one for each list of type arguments ([`Self::explicit_generic_body`]).
    fn fold_explicit_itable_entries(
        &self,
        links: &[ChainLink<'a>],
        slot_impl: &dyn Fn(usize) -> Option<VtableEntry>,
        body_impl: &dyn Fn(&[ChainLink<'a>], Token) -> Option<VtableEntry>,
        entries: &mut Vec<(u32, VtableEntry)>,
    ) {
        let mut seen = alloc::collections::BTreeSet::new();
        for (depth, link) in links.iter().enumerate() {
            for (body, declaration) in link.type_def.method_impls() {
                let Some((interface, tags)) =
                    self.explicit_interface_dispatch(link.assembly, declaration, &link.arguments)
                else {
                    continue;
                };
                for (tag, at) in tags {
                    if !seen.insert(tag) {
                        continue;
                    }
                    let slot = if depth == 0 {
                        None
                    } else {
                        self.reimplementation_slot(&links[..depth], link, &interface, declaration, &at)
                    };
                    let implementation = match slot {
                        Some(index) => slot_impl(index),
                        None if at.is_empty() => body_impl(&links[..=depth], body),
                        None => self.explicit_generic_body(&links[..=depth], body, &at),
                    };
                    match implementation {
                        Some(entry) => match entries.iter_mut().find(|(other, _)| *other == tag) {
                            Some(slot) => slot.1 = entry,
                            None => entries.push((tag, entry)),
                        },
                        None => entries.retain(|(other, _)| *other != tag),
                    }
                }
            }
        }
    }

    /// The body, at the type arguments that `at` spells ([`VSlot::at`]), of the generic method `body` by which the last of `links`, a class,
    /// implements a method of an interface explicitly. `links` runs from the object's own class. A library's ordinary class has the body in the
    /// library's object. `None` where no plan has one.
    fn explicit_generic_body(&self, links: &[ChainLink<'a>], body: Token, at: &str) -> Option<VtableEntry> {
        let link = links.last()?;
        let MethodKind::Definition(rid) = link.assembly.resolve_method(body)?.kind else {
            return None;
        };
        let meant = |given: &[SigType]| instantiated_slot_key(link.assembly, "", given) == at;
        if core::ptr::eq(link.assembly, self.assembly) {
            let constructed = self.constructed_spelling(link.type_def, &link.arguments);
            return self.mono.own_method_body_meant(rid, constructed.as_deref(), &meant).map(VtableEntry::Func);
        }
        if link.arguments.is_empty() {
            let index = self.plan_of(link.assembly)?.own_method_body_meant(rid, None, &meant)?;
            return generic_body_symbol(link.assembly, index).map(VtableEntry::Extern);
        }
        if links.len() == 1 {
            let parameters = (0..link.arguments.len() as u32).map(SigType::Var).collect();
            let open = SigType::GenericInst { definition: Box::new(SigType::Class(link.type_def.token())), arguments: parameters };
            let name = crate::generics::spell_sig_across(link.assembly, self.argument_world(), &open, &link.arguments)?;
            return self.constructed_generic_body(&name, link, rid, at).map(VtableEntry::Func);
        }
        let method = link.type_def.methods().find(|method| method.rid() == rid)?;
        slot_impl_entry(self.constructed_base_body(links, &method, at)?)
    }

    /// The itable entry for `method`, an explicit implementation that the last of `links` declares, where
    /// the class before it names that base as a constructed type: `class Direct : Source<int>` takes the
    /// body of `Source<int>`, which only the plan holds. `links` runs from the object's own class.
    ///
    /// [`Self::constructed_base_body`] says what stands there when the plan does not hold the body.
    fn constructed_base_entry(&self, links: &[ChainLink<'a>], method: Token) -> Option<VtableEntry> {
        let link = links.last()?;
        let MethodKind::Definition(rid) = link.assembly.resolve_method(method)?.kind else {
            return None;
        };
        let method = link.type_def.methods().find(|candidate| candidate.rid() == rid)?;
        slot_impl_entry(self.constructed_base_body(links, &method, "")?)
    }

    /// The body of `method`, which the last of `links` declares, for the constructed type that this link
    /// is reached through. `None` where the class before it names an ordinary type, whose bodies its own
    /// assembly's object holds, and for a base that does not spell.
    ///
    /// A body that the plan does not hold is named by the constructed type and the method. No object
    /// defines that symbol, so a program that calls the member is refused at link.
    ///
    /// `at` is what the slot's key ends with ([`VSlot::at`]): the type arguments that the body of a generic method is for.
    fn constructed_base_body(
        &self,
        links: &[ChainLink<'a>],
        method: &lamella_metadata::Method<'a>,
        at: &str,
    ) -> Option<SlotImpl> {
        let base = self.constructed_base(links)?;
        let method_name = method.name()?;
        let signature = decodable_signature(method)?;
        if signature.generic_param_count > 0 {
            let link = links.last()?;
            if base.ours_first && let Some(index) = self.constructed_generic_body(&base.name, link, method.rid(), at) {
                return Some(SlotImpl::Mono(index));
            }
            let library = base.library?;
            let declaring = crate::generics::type_def_full_name(link.assembly, link.type_def.token())?;
            let meant = |given: &[SigType]| instantiated_slot_key(library, "", given) == at;
            let index = self.plan_of(library)?.constructed_method_body((&declaring, &base.name), method.rid(), &meant)?;
            return generic_body_symbol(library, index).map(SlotImpl::Extern);
        }
        if base.ours_first
            && let Some(index) =
                self.planned_member(&base.name, links.last()?.assembly, method_name, &signature)
        {
            return Some(SlotImpl::Mono(index));
        }
        let library = base.library.and_then(symbol_prefix);
        Some(SlotImpl::Extern(match library {
            Some(prefix) => instantiated_body_symbol(&prefix, &base.name, method_name, method.rid()),
            None => alloc::format!("{}::{method_name}", base.name),
        }))
    }

    /// The constructed type that the last of `links` is reached through: `` Source`1[System.Int32] `` for
    /// `class Direct : Source<int>`. `None` where the class before it names an ordinary type. `links` runs
    /// from the object's own class.
    ///
    /// Each base is read in the assembly whose class names it, and the type arguments go along as names,
    /// because they can come from another assembly than the base that is closed over them.
    fn constructed_base(&self, links: &[ChainLink<'a>]) -> Option<ConstructedBase<'a>> {
        use crate::generics::{TypeArg, sig_to_type_arg};
        let mut arguments = links
            .first()?
            .arguments
            .iter()
            .map(|argument| sig_to_type_arg(self.argument_world(), argument).ok())
            .collect::<Option<Vec<_>>>()?;
        let mut found: Option<ConstructedBase<'a>> = None;
        for derived in links.split_last()?.1 {
            let base = derived.type_def.extends();
            if base.table() != table::TYPE_SPEC {
                found = None;
                arguments.clear();
                continue;
            }
            let written = derived.assembly.type_spec_signature(base)?;
            let written = sig_to_type_arg(derived.assembly, &written).ok()?;
            let closed = written.substitute(&arguments, &[])?;
            let name = closed.name();
            let TypeArg::Instance { arguments: in_force, .. } = closed else {
                return None;
            };
            found = Some(if written.is_closed() {
                let library =
                    (!core::ptr::eq(derived.assembly, self.assembly)).then_some(derived.assembly);
                let below_is_ours = !arguments.is_empty()
                    && found.as_ref().is_none_or(|below| below.ours_first);
                ConstructedBase { name, library, ours_first: library.is_none() || below_is_ours }
            } else {
                let (library, ours_first) = found
                    .as_ref()
                    .map_or((None, true), |below| (below.library, below.ours_first));
                ConstructedBase { name, library, ours_first }
            });
            arguments = in_force;
        }
        found
    }

    /// One `InterfaceImpl` row's interface token resolved to the assembly that declares the
    /// interface, its `TypeDef`, and the [`InterfaceIdentity`] its tags fold.
    ///
    /// **THIS IS THE ONLY PLACE THAT DECIDES WHETHER AN INTERFACE'S TAG IDENTITY IS ITS SIMPLE NAME
    /// OR ITS CANONICAL INSTANTIATION SPELLING.** The itable side and the call site must derive the
    /// same value from different starting points, and the decision is the part that has to agree --
    /// so it is asked once here rather than at each site, where a fifth site would be free to reach
    /// a fourth answer.
    ///
    /// `arguments` are the INSTANTIATION's, and they matter only for a `TypeSpec` token:
    /// `class Box<T> : IBox<T>` records `` IBox`1<!0> `` in its row, and `Box<int>`'s itable has to
    /// key `` IBox`1[System.Int32] ``. An ordinary type passes an empty list, where substitution
    /// leaves a closed signature untouched -- which is what keeps every non-generic image on
    /// exactly the bytes it was on, and it is why `class C : IBox<int>` (a NON-generic type
    /// implementing a closed generic interface) resolves here too.
    ///
    /// `None` for a token this assembly cannot resolve, which SKIPS the interface rather than
    /// keying an entry by a fabricated identity.
    fn interface_link(
        &self,
        link_assembly: &'a Assembly<'a>,
        iface_token: Token,
        arguments: &[SigType],
    ) -> Option<(&'a Assembly<'a>, TypeDef<'a>, InterfaceIdentity<'a>)> {
        match iface_token.table() {
            table::TYPE_DEF => {
                let type_def = link_assembly.type_def(iface_token.row())?;
                Some((link_assembly, type_def, InterfaceIdentity::named(link_assembly, iface_token)?))
            }
            table::TYPE_REF => {
                let (_, owner, type_def) = self.reference_type_of(link_assembly, iface_token)?;
                Some((owner, type_def, InterfaceIdentity::named(owner, type_def.token())?))
            }
            table::TYPE_SPEC => {
                let signature = link_assembly.type_spec_signature(iface_token)?;
                let closed = crate::generics::substitute_sig(&signature, arguments)?;
                let SigType::GenericInst { definition, .. } = &closed else {
                    return None;
                };
                let definition_token = match definition.as_ref() {
                    SigType::Class(token) | SigType::ValueType(token) => *token,
                    _ => return None,
                };
                let (_, owner, type_def) = self.type_home(link_assembly, definition_token)?;
                let identity = InterfaceIdentity::instantiated(link_assembly, &closed)?;
                Some((owner, type_def, identity))
            }
            _ => None,
        }
    }

    /// The array enumerator implements IEnumerator<T>. The comparer used by
    /// Contains and IndexOf implements IEqualityComparer<T>. Both project the
    /// vector element unchanged. Read the interface definition in the core
    /// library and the element token in the program that supplied it.
    fn vector_support_interface(
        &self,
        owner: &'a Assembly<'a>,
        declared: TypeDef<'a>,
        token: Token,
        arguments: &[SigType],
    ) -> Option<(&'a Assembly<'a>, TypeDef<'a>, InterfaceIdentity<'a>)> {
        if token.table() != table::TYPE_SPEC || arguments.len() != 1 || core::ptr::eq(owner, self.assembly) {
            return None;
        }
        let name = declared.name()?;
        let expected = match (name.namespace, name.name) {
            ("System", "SZGenericArrayEnumerator`1") => "IEnumerator`1",
            ("System.Collections.Generic", "EqualityComparer`1" | "ObjectEqualityComparer`1") => "IEqualityComparer`1",
            _ => return None,
        };
        let open = owner.type_spec_signature(token)?;
        let SigType::GenericInst { definition, arguments: parameters } = &open else { return None };
        let SigType::Class(class) = **definition else { return None };
        let interface = owner.find_type("System.Collections.Generic", expected)?;
        if interface.token() != class || parameters.as_slice() != [SigType::Var(0)] || !owner.is_core_library() {
            return None;
        }
        let spelling = crate::generics::spell_sig_across(owner, self.assembly, &open, arguments)?;
        Some((owner, interface, InterfaceIdentity::Spelled(spelling)))
    }

    /// The per-type INTERFACE dispatch map: for each this-module type, the `(interface_method_tag,
    /// implementation function index)` pairs for every interface method it implements. The backend emits
    /// these as the type's itable; a `callvirt` on an interface method matches the tag in the receiver's
    /// itable to find the implementation. Implicit implementations only -- the implementing method is
    /// found by name + signature through the base chain ([`vtable_methods`](Self::vtable_methods), which
    /// already collects the virtual methods overrides included). Explicit (MethodImpl) and
    /// external-interface dispatch are unsupported.
    #[must_use]
    pub fn itables(&self) -> Vec<(TypeHandle, Vec<(u32, VtableEntry)>)> {
        let mut result = Vec::new();
        for type_def in self.descriptor_type_defs() {
            let impls = self.vtable_methods(type_def);
            let entries = self.interface_entries(self.assembly, type_def, &impls, &[], &|rid| {
                self.function_index(rid)
            });
            if !entries.is_empty() {
                result.push((TypeHandle(type_def.token().0), entries));
            }
        }
        result
    }

    /// ONE type's itable entries: `(interface_method_tag, implementation)` for every interface
    /// method it answers for, implicit and explicit alike, with `impls` its vtable slots as
    /// [`vtable_methods`](Self::vtable_methods) numbered them.
    ///
    /// **`resolve` MAPS A `MethodDef` RID TO THE FUNCTION INDEX THAT IMPLEMENTS IT, AND IT IS A
    /// PARAMETER BECAUSE THAT IS THE ONLY THING AN INSTANTIATION DOES DIFFERENTLY.** An ordinary
    /// type's slot is its own [`function_index`](Self::function_index); an instantiation's is the
    /// MONOMORPHIZED body the plan emits for `(this instantiation, this method)`. Everything else --
    /// the interface closure, the by-name tag, the `MethodImpl` override -- is one rule, so a
    /// correction to it reaches both callers instead of one.
    ///
    /// `arguments` are the instantiation's, forwarded to [`Self::interface_link`] so a GENERIC
    /// interface keys by the spelling of its own closed instantiation. An ordinary type passes an
    /// empty list.
    ///
    /// `assembly` IS THE ONE `type_def`'s ROWS LIVE IN, and it is a parameter for the same reason
    /// `resolve` is: an instantiation of a definition declared in a REFERENCED assembly reads its
    /// `InterfaceImpl` rows, its `MethodImpl` rows and its method names out of the OWNER's tables,
    /// because that is the only assembly those rows index. Passing `self.assembly` for such a type
    /// would read whatever happens to sit at those row numbers here -- a real, unrelated, plausible
    /// interface.
    /// Every `(dispatch tag, implementing slot key)` ONE interface method contributes: a single pair
    /// for an ordinary method, and one PER INSTANTIATION for a generic one.
    ///
    /// # The two halves are derived side by side because they must agree pairwise
    ///
    /// The tag is what a `callvirt` puts in the emitted itable scan; the key is what finds the
    /// implementing vtable slot. Building the two lists in separate loops is how entry *i*'s tag
    /// comes to sit beside entry *j*'s implementation -- a dispatch that resolves, links, runs, and
    /// calls `Tag<string>`'s body for `Tag<int>`.
    ///
    /// # Which assembly reads which, and why they differ
    ///
    /// The PARAMETERS are read against the interface's own assembly, so the interface's signature
    /// and the implementor's compare equal across a boundary -- `param_key`'s existing rule. The
    /// ARGUMENTS are the interface's assembly's too. Only that one calls the interface's generic methods
    /// ([`Self::virtual_generic_dispatch`]), so its plan has the lists, and its rows write them.
    ///
    /// The KEY is the implementing method's, so it reads the interface's type parameters as the
    /// implementing type's `InterfaceImpl` row gives them: `row_arguments` has their spellings
    /// ([`key_arguments`]). The TAG is the call site's, which
    /// names the interface method by its own signature, so it keeps the parameters as declared.
    fn interface_method_keys(
        &self,
        iface_assembly: &Assembly<'_>,
        iface_name: &TypeName,
        name: &str,
        signature: &lamella_metadata::MethodSig,
        row_arguments: &[String],
    ) -> Vec<(u32, String)> {
        let params = &signature.parameters;
        let base = param_key_under(
            iface_assembly,
            signature.generic_param_count,
            params,
            row_arguments,
        );
        if signature.generic_param_count == 0 {
            return match interface_method_tag(iface_assembly, iface_name, name, params) {
                Some(tag) => alloc::vec![(tag, base)],
                None => Vec::new(),
            };
        }
        let Some(plan) = self.plan_of(iface_assembly) else {
            return Vec::new();
        };
        plan.virtual_method_instantiations(name, signature.generic_param_count, params)
            .into_iter()
            .filter_map(|arguments| {
                let tag = instantiated_interface_method_tag(
                    iface_assembly,
                    iface_name,
                    name,
                    params,
                    iface_assembly,
                    arguments,
                )?;
                Some((tag, instantiated_slot_key(iface_assembly, &base, arguments)))
            })
            .collect()
    }

    /// Follow base types and interfaces with their closed arguments to record membership
    /// where a dispatch slot cannot identify the interface (ECMA-335 6th ed II.12.1).
    fn marker_entries(
        &self,
        assembly: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
    ) -> Vec<(u32, VtableEntry)> {
        use crate::generics::{TypeArg, sig_to_type_arg, type_def_full_name};
        let Some(arguments) = arguments.iter()
            .map(|arg| sig_to_type_arg(self.argument_world(), arg).ok())
            .collect::<Option<Vec<_>>>()
        else { return Vec::new() };
        let mut entries = Vec::new();
        let mut seen = alloc::collections::BTreeSet::new();
        let mut pending = alloc::vec![(assembly, type_def, arguments, Vec::new())];
        while let Some((owner, current, arguments, mut ancestors)) = pending.pop() {
            let id = (core::ptr::from_ref(owner), current.token().0);
            if ancestors.contains(&id) || !seen.insert((id, arguments.clone())) {
                continue;
            }
            ancestors.push(id);
            if current.is_interface()
                && needs_membership_tag(current)
                && let Some(name) = type_def_full_name(owner, current.token())
            {
                let spelling = if arguments.is_empty() {
                    name
                } else {
                    TypeArg::Instance {
                        definition: name.into(), value_type: false, arguments: arguments.clone(),
                    }.name()
                };
                if let Some(tag) = marker_interface_tag(owner, &spelling) {
                    entries.push((tag, VtableEntry::Membership));
                }
            }
            for edge in current.interfaces().chain(core::iter::once(current.extends())) {
                let (definition, closed) = if edge.table() == table::TYPE_SPEC {
                    let Some(SigType::GenericInst { definition, arguments: open }) =
                        owner.type_spec_signature(edge) else { continue };
                    let (SigType::Class(definition) | SigType::ValueType(definition)) =
                        *definition else { continue };
                    let Some(closed) = open.iter().map(|arg| {
                        sig_to_type_arg(owner, arg).ok()?.substitute(&arguments, &[])
                    }).collect::<Option<Vec<_>>>() else { continue };
                    (definition, closed)
                } else {
                    (edge, Vec::new())
                };
                if let Some((_, home, next)) = self.type_home(owner, definition) {
                    pending.push((home, next, closed, ancestors.clone()));
                }
            }
        }
        entries
    }

    fn interface_entries(
        &self,
        assembly: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        impls: &[VSlot<'a>],
        arguments: &[SigType],
        resolve: &dyn Fn(u32) -> Option<u32>,
    ) -> Vec<(u32, VtableEntry)> {
        {
            let mut entries = self.marker_entries(assembly, type_def, arguments);
            // An interface's own descriptor answers for every interface it requires, directly or
            // through another (ECMA-335 6th ed II.12.1), and a type test reads it there when an
            // array's element type is an interface: an `ISubAct[]` is an `IAct[]` when ISubAct
            // requires IAct (I.8.7.1). Each required interface with methods is recorded as a
            // membership, as a methodless one already is; no object's exact type is an interface,
            // so no dispatch reads these entries.
            if type_def.is_interface() {
                for (iface_token, in_force, ..) in self.interface_closure(assembly, type_def, arguments) {
                    let Some((iface_assembly, iface, identity)) =
                        self.interface_link(assembly, iface_token, &in_force)
                    else {
                        continue;
                    };
                    if iface.methods().next().is_none() {
                        continue;
                    }
                    if let Some(tag) = interface_type_tag(iface_assembly, &identity.type_name(), iface)
                        && !entries.iter().any(|(t, _)| *t == tag)
                    {
                        entries.push((tag, VtableEntry::Membership));
                    }
                }
            }
            let mut classes = self.cross_class_chain(assembly, type_def, arguments);
            classes.reverse();
            let mut listing: (usize, Vec<VSlot<'a>>) = (0, Vec::new());
            for (iface_token, in_force, listed) in self.interface_closure(assembly, type_def, arguments) {
                let Some((iface_assembly, iface, identity)) =
                    self.vector_support_interface(assembly, type_def, iface_token, &in_force)
                        .or_else(|| self.interface_link(assembly, iface_token, &in_force))
                else {
                    continue;
                };
                let iface_name = identity.type_name();
                let row_arguments = key_arguments(assembly, iface_token, &[]);
                if listed != listing.0 {
                    listing = (listed, self.own_table(&classes[listed]));
                }
                let table = if listed == 0 { impls } else { &listing.1 };
                for method in iface.methods() {
                    let Some(name) = method.name() else { continue };
                    let Some(signature) = decodable_signature(&method) else {
                        continue;
                    };
                    for (tag, key) in self.interface_method_keys(
                        iface_assembly,
                        &iface_name,
                        name,
                        &signature,
                        &row_arguments,
                    ) {
                        if entries.iter().any(|(t, _)| *t == tag) {
                            continue;
                        }
                        let returns = return_key(iface_assembly, &method, &row_arguments);
                        let place = implementing_slot(table, name, &key, &returns);
                        let Some(slot) = place.and_then(|place| impls.get(place)) else {
                            continue;
                        };
                        if let Some(entry) = slot_entry(slot, resolve) {
                            entries.push((tag, entry));
                        }
                    }
                }
            }
            for link in &classes {
                if core::ptr::eq(link.assembly, assembly) {
                    continue;
                }
                let table = self.own_table(link);
                for iface_token in link.type_def.interfaces() {
                    let Some((iface_assembly, iface, identity)) =
                        self.interface_link(link.assembly, iface_token, &link.arguments)
                    else {
                        continue;
                    };
                    let iface_name = identity.type_name();
                    let row_arguments = key_arguments(link.assembly, iface_token, &[]);
                    for method in iface.methods() {
                        let Some(name) = method.name() else { continue };
                        let Some(signature) = decodable_signature(&method) else {
                            continue;
                        };
                        for (tag, key) in self.interface_method_keys(
                            iface_assembly,
                            &iface_name,
                            name,
                            &signature,
                            &row_arguments,
                        ) {
                            if entries.iter().any(|(t, _)| *t == tag) {
                                continue;
                            }
                            let returns = return_key(iface_assembly, &method, &row_arguments);
                            let place = implementing_slot(&table, name, &key, &returns);
                            let Some(slot) = place.and_then(|place| impls.get(place)) else {
                                continue;
                            };
                            if let Some(entry) = slot_entry(slot, resolve) {
                                entries.push((tag, entry));
                            }
                        }
                    }
                }
            }
            let mut chain: Vec<_> = assembly_base_chain_under(assembly, type_def, arguments, &[])
                .into_iter()
                .map(|link| ChainLink { assembly, type_def: link.type_def, arguments: link.in_force })
                .collect();
            chain.extend(
                self.cross_class_chain(assembly, type_def, arguments)
                    .into_iter()
                    .rev()
                    .filter(|link| !core::ptr::eq(link.assembly, assembly)),
            );
            self.fold_explicit_itable_entries(
                &chain,
                &|index| slot_entry(impls.get(index)?, resolve),
                &|links, body| {
                    let (link, nearer) = links.split_last()?;
                    let base = nearer.last().map(|derived| derived.type_def.extends());
                    if base.is_some_and(|base| base.table() == table::TYPE_SPEC) {
                        return self.constructed_base_entry(links, body);
                    }
                    if !core::ptr::eq(link.assembly, assembly) {
                        return reference_explicit_entry(link.assembly, link.type_def, body);
                    }
                    let MethodKind::Definition(rid) = link.assembly.resolve_method(body)?.kind else {
                        return None;
                    };
                    Some(VtableEntry::Func(resolve(rid)?))
                },
                &mut entries,
            );
            entries
        }
    }
}

/// The identity an interface contributes to an [`interface_method_tag`], in the one canonical form.
///
/// **A NON-GENERIC interface contributes its `(namespace, simple name)` pair, byte for byte as it
/// always has.** A GENERIC one contributes its whole canonical instantiation spelling in the NAME
/// half with the namespace EMPTY.
///
/// **THE EMPTY NAMESPACE IS LOAD-BEARING RATHER THAN TIDY.** A spelled instantiation already
/// carries the full dotted name of every part -- `System.Collections.Generic.IList`1[System.Int32]`
/// -- because [`crate::generics::spell_sig`] names each argument through the definition's full
/// name. Folding the definition's namespace in FRONT of that spells one identity twice, and the
/// result would still be injective, which is exactly what makes it worth refusing explicitly: it
/// would be a second spelling of an identity that is baked into emitted code.
///
/// The two populations cannot collide for a structural reason rather than a probabilistic one:
/// neither a namespace nor a compiler-produced type name can contain a `[`, so a generic tag's
/// byte stream is distinguishable from every non-generic one by inspection.
enum InterfaceIdentity<'a> {
    /// The `(namespace, name)` pair of an interface named directly by a `TypeDef` or `TypeRef`.
    Named(TypeName<'a>),
    /// The canonical spelling of a generic interface's own instantiation, or the full name of an interface that is nested in another
    /// type, or that the build calls by its assembly as well ([`Assembly::qualifier`]).
    Spelled(String),
}

impl<'a> InterfaceIdentity<'a> {
    /// The identity of the interface that is not generic at `token`, a `TypeDef` row of `declaring`, the assembly that declares it.
    fn named(declaring: &Assembly<'a>, token: Token) -> Option<Self> {
        let is_nested = declaring.enclosing_token(token).is_some();
        if is_nested || declaring.qualifier(token).is_some() {
            return crate::generics::type_def_full_name(declaring, token).map(Self::Spelled);
        }
        declaring.type_token_name(token).map(Self::Named)
    }
}

impl InterfaceIdentity<'_> {
    /// The identity of a GENERIC interface named by a CLOSED instantiation signature.
    ///
    /// **BOTH HALVES OF DISPATCH COME THROUGH HERE**, from opposite directions: the itable side
    /// closes an `InterfaceImpl` row's signature with the implementing instantiation's arguments,
    /// and the call site closes the `TypeSpec` its `MemberRef` is parented by. They must produce
    /// the same bytes, so they spell through one function rather than two that agree today.
    ///
    /// `None` when the signature names a type this assembly cannot name, which REFUSES the tag --
    /// a caller must skip the member rather than key it by a fabricated identity.
    fn instantiated(assembly: &Assembly<'_>, closed: &SigType) -> Option<Self> {
        crate::generics::spell_sig(assembly, closed).map(Self::Spelled)
    }

    /// The pair [`interface_method_tag`] folds.
    fn type_name(&self) -> TypeName<'_> {
        match self {
            Self::Named(name) => *name,
            Self::Spelled(spelled) => TypeName {
                namespace: "",
                name: spelled,
            },
        }
    }
}

/// The dispatch tag of an interface's method, and what the key of a slot that answers it ends with where the method is a generic one
/// ([`VSlot::at`]): the type arguments that the tag is for. That is empty for any other method.
type InterfaceTag = (u32, String);

/// How a `callvirt` on a VIRTUAL GENERIC METHOD reaches the body that runs: through a vtable slot
/// keyed by the call site's type arguments.
///
/// It is an enum with one variant today and that is deliberate rather than premature. A method
/// declared on an INTERFACE dispatches through the itable by TAG and not by slot -- a different
/// emitted instruction, not a different number -- and the shape is cut and gated (`genvgeniface`).
/// Naming the axis now is what makes the interface arm a variant added to one judgement rather than
/// a second judgement written beside it, which is this tree's most-cited defect.
enum GenericDispatch {
    /// The receiver's vtable slot index -- a method declared on a CLASS.
    Slot(usize),
    /// The itable tag the receiver is scanned for -- a method declared on an INTERFACE, which
    /// occupies no vtable slot on the types that implement it.
    Tag(u32),
}

#[derive(Clone, Default)]
struct VirtualTable {
    entries: Vec<VtableEntry>,
    finalizer_slot: Option<usize>,
}

/// A type's vtable SLOTS as the ENTRIES a descriptor carries: each slot's implementation resolved
/// to a function index by `resolve`, an inherited referenced-assembly slot kept as its extern
/// symbol.
///
/// **`None` WHEN ANY SLOT DOES NOT RESOLVE, AND THE ALL-OR-NOTHING IS THE POINT.** A vtable with a
/// slot left out is not a smaller vtable -- every slot after it shifts, so a `callvirt` computed
/// against the numbering lands on a different method. The caller emits the whole table or none of
/// it.
fn slot_entries<'a>(
    resolver: &MetadataResolver<'a>,
    slots: &[VSlot<'a>],
    resolve: &dyn Fn(u32) -> Option<u32>,
) -> Option<VirtualTable> {
    Some(VirtualTable {
        entries: slots.iter().map(|slot| slot_entry(slot, resolve)).collect::<Option<_>>()?,
        finalizer_slot: slots.iter().position(|slot| {
            slot.finalizes
                && !same_row(slot.filled, slot.own[0])
                && !empty_finalizer::is_empty(resolver, slots, slot.filled)
        }),
    })
}

/// ONE slot as the entry a descriptor carries.
///
/// **EVERY SITE THAT TURNS A [`VSlot`] INTO A [`VtableEntry`] GOES THROUGH HERE**, because the
/// mapping is exactly where a new [`SlotImpl`] variant gets its case in one implementation and not
/// in the others -- and a slot silently mapped by a stale arm is a table entry naming the wrong
/// function, which links.
fn slot_entry(slot: &VSlot<'_>, resolve: &dyn Fn(u32) -> Option<u32>) -> Option<VtableEntry> {
    match &slot.impl_ {
        SlotImpl::Rid(rid) => resolve(*rid).map(VtableEntry::Func),
        SlotImpl::Extern(symbol) => Some(VtableEntry::Extern(symbol.clone())),
        SlotImpl::Mono(index) => Some(VtableEntry::Func(*index)),
    }
}

/// The itable entry a referenced link's explicit interface implementation contributes: the extern symbol
/// of the method its `MethodImpl` row names, so the entry links against the owning assembly's object.
///
/// The method is named from the row itself rather than found by name among the type's slots: an explicit
/// implementation is emitted `newslot`, so a base and a type that re-implements the same interface
/// contribute two slots that are identical under name and parameter key.
fn reference_explicit_entry<'x>(
    link: &'x Assembly<'x>,
    link_type: TypeDef<'x>,
    body: Token,
) -> Option<VtableEntry> {
    let MethodKind::Definition(rid) = link.resolve_method(body)?.kind else {
        return None;
    };
    let method = link_type.methods().find(|method| method.rid() == rid)?;
    if !method.is_virtual() {
        return None;
    }
    let declaring = symbol_type_name(link, link_type.token());
    Some(VtableEntry::Extern(reference_method_symbol(link, &declaring, &method)))
}

/// One vtable slot during numbering: the method name, its assembly-independent parameter identity
/// ([`param_key_under`], which names each type, so signatures from two assemblies compare), and
/// where the most-derived implementation lives.
struct VSlot<'a> {
    name: Option<&'a str>,
    key: String,
    /// The type that the method returns, spelled as `key` spells its parameters. An override and an
    /// interface's method have it in common with the slot (ECMA-335 6th ed II.9.9 and II.12.2): in a
    /// class below `Base<int>`, `string Show(T)` and `int Show(int)` differ in it alone. A call names the
    /// method by the declaring class's own signature, so it finds its slot without it.
    returns: String,
    /// Whether the method is public, so that it can implement an interface's (II.12.2).
    public: bool,
    /// The method that fills the slot. The symbol in `impl_` cannot say which it is, because it spells
    /// every type parameter alike: `Take(A)` and `Take(B)` of `Couple<A, B>` have one symbol.
    filled: DeclaredRow<'a>,
    impl_: SlotImpl,
    /// The methods whose own slot this is: the one that opened it, and each that overrides one of them by its name and
    /// signature. A method that replaces another one has a slot of its own beside the ones that it takes ([`replace_methods`]).
    own: Vec<DeclaredRow<'a>>,
    /// The type arguments that the slot is for, as its key ends with them, when its method is a generic one. Empty otherwise.
    at: String,
    /// Whether an override of the method that fills this slot runs in the method's other slots too ([`replace_methods`]).
    together: bool,
    /// Whether `Object.Finalize` opened the slot. A class below `object` that fills it gives its objects a finalizer.
    finalizes: bool,
}

/// Whether `method` of `class` is `Object.Finalize`, the method that an instance finalizer overrides
/// (ECMA-335 1st ed II.9.5.2, Instance Finalizer). A class can have a virtual method of that name besides,
/// with a slot of its own, and what fills that slot is no finalizer.
fn is_object_finalize(class: TypeDef<'_>, method: &Method<'_>) -> bool {
    method.name() == Some("Finalize")
        && class.extends().row() == 0
        && !class.is_interface()
        && class.name().is_some_and(|name| (name.namespace, name.name) == ("System", "Object"))
        && decodable_signature(method).is_some_and(|signature| finalizer_signature(&signature))
}

fn finalizer_signature(sig: &MethodSig) -> bool {
    sig.has_this
        && !sig.explicit_this
        && !sig.is_vararg
        && sig.generic_param_count == 0
        && sig.parameters.is_empty()
        && sig.return_type == SigType::Void
        && sig.required_modifiers.is_empty()
}

/// A type or a method: the assembly that declares it, and its row there.
type DeclaredRow<'a> = (&'a Assembly<'a>, u32);

/// Whether two rows are one row of one assembly.
fn same_row(one: DeclaredRow<'_>, other: DeclaredRow<'_>) -> bool {
    core::ptr::eq(one.0, other.0) && one.1 == other.1
}

/// The method that `method`, a `MethodDef` or `MemberRef` row of `assembly`, names. A member of a constructed type is the
/// definition's (ECMA-335 6th ed II.9.8). `None` for a method that no given assembly declares.
fn declared_method<'x>(
    references: &[&'x Assembly<'x>],
    assembly: &'x Assembly<'x>,
    method: Token,
) -> Option<DeclaredRow<'x>> {
    if method.table() == table::METHOD_DEF {
        return Some((assembly, method.row()));
    }
    if method.table() != table::MEMBER_REF {
        return None;
    }
    let member = assembly.member_ref(method.row())?;
    let parent = member.parent();
    let definition = generic_base_definition(assembly, parent).unwrap_or(parent);
    let (owner, type_def) = match definition.table() {
        table::TYPE_DEF => (assembly, assembly.type_def(definition.row())?),
        _ => referenced_definition(references, assembly, definition)?,
    };
    let signature = member.method_signature()?;
    let same = |one, other| one_type(references, (assembly, one), (owner, other));
    let found = crate::generics::member_named(owner, &type_def, assembly, member.name()?, &signature, &same)?;
    Some((owner, found.rid()))
}

/// Whether two type rows, each of its own assembly, name one type: one definition of one assembly.
fn one_type(references: &[&Assembly<'_>], one: (&Assembly<'_>, Token), other: (&Assembly<'_>, Token)) -> bool {
    let home = |(assembly, token): (&Assembly<'_>, Token)| match token.table() {
        table::TYPE_DEF => Some((assembly.assembly_name().map(String::from), token.row())),
        _ => {
            let (ordinal, named) = assembly.referenced_type(token, references)?;
            Some((references[ordinal].assembly_name().map(String::from), named.token().row()))
        }
    };
    home(one) == home(other)
}

/// Puts the methods of `class`, a class of `assembly`, into the slots of the methods that they replace. `slots` are the class's, with
/// what its methods open and override by name and signature already done, and `before` is what filled the slots that it inherits.
///
/// **A `MethodImpl` ROW LETS A METHOD RUN WHERE THE ONE IT NAMES WOULD** (ECMA-335 6th ed II.10.3.2 and II.22.27). C# 9.0 writes one for an
/// override that returns a more derived class: `Dog Make()` opens a slot, and the row puts it in that of `Animal Make()` as well.
///
/// **FROM THERE ON THE TWO SLOTS RUN ONE METHOD.** What a class below puts in one of them runs in the other too, when the method that
/// replaced has `PreserveBaseOverridesAttribute`, as C#'s compiler gives it (.NET's augments to ECMA-335, II.10.3.4, Impact of overrides on
/// derived classes).
fn replace_methods<'x>(
    slots: &mut [VSlot<'x>],
    before: &[DeclaredRow<'x>],
    references: &[&'x Assembly<'x>],
    assembly: &'x Assembly<'x>,
    class: TypeDef<'x>,
) {
    let is_own = |slot: &VSlot<'x>, method| slot.own.iter().any(|&row| same_row(row, method));
    let rows: Vec<(Token, Token)> = class.method_impls().collect();
    let interfaces: Vec<Token> = if rows.is_empty() { Vec::new() } else { class.interfaces().collect() };
    // An explicit implementation names a method of an interface that the class lists, and no slot is that method's.
    let implements = |declaration: Token| match assembly.member_ref(declaration.row()) {
        Some(member) if declaration.table() == table::MEMBER_REF => interfaces.contains(&member.parent()),
        _ => interfaces
            .iter()
            .filter(|interface| interface.table() == table::TYPE_DEF)
            .filter_map(|interface| assembly.type_def(interface.row()))
            .any(|interface| interface.methods().any(|method| method.token() == declaration)),
    };
    for (body, declaration) in rows {
        if implements(declaration) {
            continue;
        }
        let named = |method| declared_method(references, assembly, method);
        let (Some(body), Some(replaced)) = (named(body), named(declaration)) else {
            continue;
        };
        for place in 0..slots.len() {
            if !is_own(&slots[place], replaced) {
                continue;
            }
            let own = slots.iter().position(|slot| is_own(slot, body) && slot.at == slots[place].at);
            let Some(own) = own else { continue };
            let together = body.0.has_attribute(
                Token::new(table::METHOD_DEF, body.1),
                "System.Runtime.CompilerServices",
                "PreserveBaseOverridesAttribute",
            );
            slots[own].together |= together;
            slots[place].together |= together;
            slots[place].impl_ = slots[own].impl_.clone();
            slots[place].filled = slots[own].filled;
        }
    }
    for (place, &old) in before.iter().enumerate() {
        if !slots[place].together || same_row(slots[place].filled, old) {
            continue;
        }
        for (other, &filled) in before.iter().enumerate() {
            if same_row(filled, old) && same_row(slots[other].filled, old) && slots[other].at == slots[place].at {
                slots[other].impl_ = slots[place].impl_.clone();
                slots[other].filled = slots[place].filled;
            }
        }
    }
}

/// The place of the slot that implements an interface's method with this name, key and return type.
/// `table` is that of the nearest class that lists the interface, or that lists one which requires it, and
/// the two keys are written in that class's own type parameters.
///
/// That class maps each method of the interface, on its open form, to the last one in its table that is
/// public and has the name and the signature. A class below it that does not list the interface inherits
/// the mapping, and changes it by overriding the method and not by adding another (ECMA-335 6th ed
/// II.12.2; ECMA-334 4th ed 20.4.2 to 20.4.4). The table of a class below begins with the slots of this
/// one, so the place is the same in both.
fn implementing_slot(table: &[VSlot<'_>], name: &str, key: &str, returns: &str) -> Option<usize> {
    table.iter().rposition(|slot| {
        slot.public && slot.name == Some(name) && slot.key == key && slot.returns == returns
    })
}

/// Rewrites the slots that a class inherits from `` Base`1<...> `` in the class's own type parameters.
/// `arguments` are the ones that the class names the base with, as its own keys spell them
/// ([`key_arguments`]); there are none for a base that is not constructed, whose slots name no parameter.
///
/// Which slot an override takes is settled in the class that declares it, by the signatures as they read
/// there (ECMA-335 6th ed II.9.9): `F(T)` of `Mid<T> : Base<T>` overrides `F(T)` and not `F(int)`, though a
/// class below `Mid<int>` reads the two alike. So the slots go down the chain one class at a time.
fn read_in_the_class_below(slots: &mut [VSlot<'_>], arguments: &[String]) {
    if arguments.is_empty() {
        return;
    }
    for slot in slots {
        slot.key = with_arguments(&slot.key, arguments);
        slot.returns = with_arguments(&slot.returns, arguments);
    }
}

/// `key` with each type parameter of the class it was written for, `!0;`, read as its argument.
fn with_arguments(key: &str, arguments: &[String]) -> String {
    let mut read = String::with_capacity(key.len());
    let mut rest = key;
    while let Some(at) = rest.find('!') {
        read.push_str(&rest[..at]);
        let mark = &rest[at..];
        let end = mark.find(';').map_or(mark.len(), |end| end + 1);
        let number = mark[..end].trim_matches(['!', ';']).parse::<usize>();
        match number.ok().and_then(|number| arguments.get(number)) {
            Some(argument) => read.push_str(argument),
            None => read.push_str(&mark[..end]),
        }
        rest = &mark[end..];
    }
    read.push_str(rest);
    read
}

/// Whether `method` is public (ECMA-335 6th ed II.23.1.10, `MemberAccessMask`).
fn is_public(method: &lamella_metadata::Method<'_>) -> bool {
    method.flags() & 0x7 == 0x6
}

/// Where a vtable slot's most-derived implementation lives: a this-assembly `MethodDef` rid (a
/// module function), a referenced-assembly method named by its stable extern symbol, or a
/// MONOMORPHIZED body the plan already numbered.
#[derive(Clone)]
enum SlotImpl {
    Rid(u32),
    Extern(String),
    /// A FUNCTION INDEX, already resolved -- never a rid.
    ///
    /// **THE DISTINCTION IS THE WHOLE REASON THIS IS A THIRD VARIANT AND NOT A `Rid`.** A virtual
    /// generic method's body is planned past `max_rid` in the index space, so the number it carries
    /// is not a `MethodDef` row and must not be mapped through `function_index` -- doing so would
    /// look the index up in a rid table where it means nothing, and on the arms that fall back to
    /// the identity mapping it would silently name a different function that LINKS.
    Mono(u32),
}

/// A method's decoded parameter list, or `None` when its signature CANNOT BE DECODED -- today that
/// means a generic one. [`lamella_metadata::parse_method`] refuses those deliberately, because a
/// generic signature carries an extra leading `GenParamCount` and reading past it would yield a
/// plausible and WRONG `MethodSig` with no error at all.
///
/// **THE WHOLE VALUE OF THIS FUNCTION IS THAT IT HAS NO DEFAULT.** The reader maps that refusal to
/// `None`, and turning that `None` into an EMPTY parameter list admits an undecodable method with a
/// fabricated arity of zero. That is not cosmetic. The list feeds [`extern_method_symbol`], a
/// CROSS-ASSEMBLY symbol name, so two overloads collapse onto one; it feeds [`param_key`], so a
/// generic `M<T>()` can be selected as the override for `M()`; and [`interface_method_tag`], a value
/// no later build may re-spell, is computed from the same shape.
///
/// **A caller must SKIP the member, never substitute.** Present-but-unreadable is not absent, and it
/// is certainly not nullary. Undecodable methods are the ORDINARY case for a real csc-produced
/// assembly rather than an exotic one -- in .NET's own reference assemblies, `System.Linq` most of
/// all.
///
/// The sibling handling in `lamella-binder` (`LAM0002`) does NOT cover this crate:
/// `lamella-aot` has no dependency on `lamella-binder`, direct or transitive, and reaches
/// `lamella-metadata` itself.
#[must_use]
pub fn decodable_params(method: &lamella_metadata::Method<'_>) -> Option<Vec<SigType>> {
    decodable_signature(method).map(|sig| sig.parameters)
}

/// A method's decoded SIGNATURE, on the same terms [`decodable_params`] documents: `None` when the
/// signature cannot be decoded, and a caller SKIPS the member rather than substituting a default.
/// [`extern_method_symbol`] needs the return type as well as the parameters -- the return type is part
/// of the CLI signature, and conversion operators overload on it -- so a caller that wants both takes
/// them from one decode instead of asking twice.
#[must_use]
pub fn decodable_signature(
    method: &lamella_metadata::Method<'_>,
) -> Option<lamella_metadata::MethodSig> {
    method.signature()
}

/// The assembly-independent identity of a method's signature for DISPATCH MATCHING: its generic
/// ARITY, then each parameter's extern-symbol encoding (a primitive one char, a class/value type its
/// FULL NAME), so a referenced base's signature and a this-assembly override's compare equal even
/// though their `SigType` tokens index different metadata tables.
///
/// # THE ARITY IS REQUIRED, AND IT IS A PARAMETER SO THAT THE COMPILER ENUMERATES THE SITES
///
/// `int Tag()` and `int Tag<T>()` are a LEGAL C# overload pair with the same name and the same
/// (empty) parameter list. Keyed on parameters alone they encode identically, so the numbering walk
/// selects `Tag<T>`'s override as the implementation of `Tag`'s slot and a plain `b.Tag()` runs the
/// generic body. **That is a wrong answer with no error and no violation, in ORDINARY virtual
/// dispatch, reachable by a program whose only use of generics is declaring a method nobody calls.**
/// Both tiers reached the collision from the same direction, so the arity is part of the key in both.
///
/// ```text
/// ECMA-334 14.4.2   overload resolution considers generic arity as well as parameter types
/// ECMA-335 II.9.9   the number of generic parameters shall match exactly when overriding
/// ```
///
/// **BOTH SIDES OF A DISPATCH MUST COMPUTE THE SAME KEY**, and the two call sites reach it from
/// opposite directions -- a slot's declaring method, and an interface method being matched to its
/// implementation. A site that could not reach the arity and passed `0` to compile would keep the
/// collision on that path alone, invisible because the other looked fixed. Making it required
/// rather than defaulted is what turns that into a compile error instead of a silent one; both
/// sites hold a decoded [`MethodSig`], which carries `generic_param_count` from II.23.2.1's
/// `GENERIC` convention, so both can answer.
///
/// **THIS IS A COMPARISON KEY AND NOT AN ABI, AND THAT IS MEASURED RATHER THAN ARGUED.** It is never
/// serialized: the link name is [`extern_method_symbol`] and the interface dispatch tag is
/// [`interface_method_tag`], both of which a later build must reproduce byte for byte. Neither is
/// computed from this.
///
/// The measurement is a comparison-preserving perturbation, which is the only kind that separates
/// "not serialized" from "serialized but stable": prefixing every key with a constant changes every
/// key STRING while preserving every equality, so a key that reached a symbol or a tag would move
/// image bytes, and one that does not cannot.
///
/// **The key may therefore GAIN A COMPONENT without touching the frozen encoding.** What has to
/// agree between two implementations of a dispatch is the resulting slot ORDER, which follows from
/// both including a component at all -- never from spelling it alike.
pub(crate) fn param_key(assembly: &Assembly, generic_arity: u32, params: &[SigType]) -> String {
    param_key_under(assembly, generic_arity, params, &[])
}

/// [`param_key`] for a method that another class reaches through type arguments. For
/// `class Sum : Folder<int>` the method `Add(T)` of `Folder<T>` is `Add(int)`, so a method `Add(int)`
/// of `Sum` overrides it (ECMA-335 6th ed II.9.9, Inheritance and overriding).
///
/// `arguments` has the spelling of each type argument, from [`key_arguments`]. A method of a base
/// class gets the arguments that the derived class reaches it with, and an interface method gets
/// those of the implementing class's `InterfaceImpl` row (II.12.2). Without an argument a type
/// parameter is spelled by its number, so a generic class's own methods and the calls that name
/// them have one spelling.
fn param_key_under(
    assembly: &Assembly,
    generic_arity: u32,
    params: &[SigType],
    arguments: &[String],
) -> String {
    let mut key = alloc::format!("{generic_arity}#");
    for p in params {
        encode_key_type(p, assembly, arguments, &mut key);
    }
    key
}

/// Appends the spelling of one parameter type to a dispatch key. A constructed type is spelled whole,
/// so that `Handle(List<int>)` and `Handle(List<string>)` are two methods. A type parameter of the
/// method's class is spelled as its argument, or by its number where `arguments` has none; a type
/// parameter of the method itself is always spelled by its number.
fn encode_key_type(sig: &SigType, assembly: &Assembly, arguments: &[String], out: &mut String) {
    match sig {
        SigType::Var(number) => match arguments.get(*number as usize) {
            Some(argument) => out.push_str(argument),
            None => out.push_str(&alloc::format!("!{number};")),
        },
        SigType::MVar(number) => out.push_str(&alloc::format!("m{number};")),
        SigType::GenericInst {
            definition,
            arguments: written,
        } => {
            out.push('g');
            encode_key_type(definition, assembly, arguments, out);
            for argument in written {
                encode_key_type(argument, assembly, arguments, out);
            }
            out.push('>');
        }
        SigType::SzArray(element) => {
            out.push('a');
            encode_key_type(element, assembly, arguments, out);
        }
        SigType::Array { element, rank } => {
            out.push_str(&alloc::format!("A{rank}"));
            encode_key_type(element, assembly, arguments, out);
        }
        SigType::Pointer(element) => {
            out.push('p');
            encode_key_type(element, assembly, arguments, out);
        }
        SigType::ByRef(element) => {
            out.push('r');
            encode_key_type(element, assembly, arguments, out);
        }
        other => encode_type(other, &|token| identified_type_name(assembly, token), out),
    }
}

/// The type arguments that the row `constructed` of `assembly` writes, each as a dispatch key spells
/// it: one for `int` where `class Sum : Folder<int>` names its base, and what `arguments` has for `T`
/// where `class Twice<T> : Folder<T>` does. The row can name a base class or an interface. There are
/// none for a type that is not constructed.
fn key_arguments(assembly: &Assembly<'_>, constructed: Token, arguments: &[String]) -> Vec<String> {
    let Some(SigType::GenericInst {
        arguments: written, ..
    }) = assembly.type_spec_signature(constructed)
    else {
        return Vec::new();
    };
    written
        .iter()
        .map(|argument| {
            let mut spelled = String::new();
            encode_key_type(argument, assembly, arguments, &mut spelled);
            spelled
        })
        .collect()
}

/// A virtual method's slot key: its [`param_key`], or -- when the signature does not decode -- a key
/// **nothing else can match**.
///
/// # Why neither a skip nor an empty list
///
/// A vtable is POSITIONAL. **Skipping an undecodable method removes a SLOT and slides every later
/// index down**, so a `callvirt` compiled against one numbering lands on a different body under the
/// other; that is the one outcome worse than the defect. And a defaulted EMPTY parameter list is the
/// defect: a nullary `M()` and an undecodable `M(List<int>)` would key IDENTICALLY, so the second is
/// selected as the override for the first -- the wrong-bind [`decodable_params`] exists to prevent,
/// reached through a different door.
///
/// **So the method keeps its slot and matches nothing.** `#<rid>` cannot be a real key: a decoded one
/// begins with its ARITY, hence with a digit, and this begins with `#`. It does not match the same
/// method read from another assembly either, which is correct rather than unfortunate -- **a
/// signature we cannot read is not one we can pair across a boundary**, and pairing it by name alone
/// is exactly how two overloads collapse.
///
/// **THE ARM IS UNREACHABLE OVER WELL-FORMED METADATA AND THE GUARD IS STILL RIGHT.** Generic
/// signatures decode, as every other well-formed signature does. What this covers is a TRUNCATED
/// OR MALFORMED signature blob, which still refuses.
/// A virtual GENERIC method's slot key at one instantiation: its ordinary [`param_key`] with the
/// call site's type arguments appended.
///
/// **ONE FUNCTION BECAUSE THE TWO SIDES OF A DISPATCH MEET HERE.** The numbering walk builds the
/// key while laying the table; the `callvirt` builds it again while computing the index to jump
/// through. Spelling it in two places is how the two come to disagree, and a disagreement here is
/// not an error -- it is a `callvirt` that finds no slot and silently falls back to a direct call
/// on the BASE's body, which links, runs and answers a plausible wrong number.
///
/// The arguments go through [`crate::generics::spell_sig`], this tree's ONE speller, for the same
/// reason: a second encoding of a type argument is a second answer to "are these the same
/// instantiation". An argument that will not spell folds to `?`, which cannot collide with a real
/// spelling and makes the two sides agree that this instantiation has no slot.
fn instantiated_slot_key(assembly: &Assembly, key: &str, arguments: &[SigType]) -> String {
    let spelled: Vec<String> = arguments
        .iter()
        .map(|argument| {
            crate::generics::spell_sig(assembly, argument).unwrap_or_else(|| String::from("?"))
        })
        .collect();
    alloc::format!("{key}<{}>", spelled.join(","))
}

/// The stable EXTERN SYMBOL a referenced assembly's object exports for `method`, declared on the type
/// that [`symbol_type_name`] calls `declaring`.
///
/// **ONE SPELLING, BECAUSE TWO CONSUMERS HAVE TO AGREE ON IT EXACTLY AND NEITHER CAN CHECK THE
/// OTHER.** [`reference_vtable_slots_seeded`] mints it into a vtable slot and the itable's explicit
/// fold has to name the same string for the same method; they are in different functions, and a
/// symbol that differs by one character is a LINK error at best and a silently different function at
/// worst. Spelled here so a change reaches both.
///
fn reference_method_symbol(assembly: &Assembly, declaring: &str, method: &lamella_metadata::Method<'_>) -> String {
    let sig = decodable_signature(method);
    let params = sig
        .as_ref()
        .map(|sig| sig.parameters.clone())
        .unwrap_or_default();
    let return_type = sig.map(|sig| sig.return_type).unwrap_or(SigType::Void);
    method_symbol(declaring, assembly, method.name().unwrap_or(""), &params, &return_type)
}

/// The spelling of the type that `method` returns, as a slot's key spells a parameter's type
/// ([`VSlot::returns`]). Empty for a signature that does not decode, whose key matches no other.
fn return_key(assembly: &Assembly, method: &lamella_metadata::Method<'_>, arguments: &[String]) -> String {
    let mut spelled = String::new();
    if let Some(signature) = decodable_signature(method) {
        encode_key_type(&signature.return_type, assembly, arguments, &mut spelled);
    }
    spelled
}

fn slot_key(assembly: &Assembly, method: &lamella_metadata::Method<'_>, arguments: &[String]) -> String {
    match decodable_signature(method) {
        Some(sig) => param_key_under(assembly, sig.generic_param_count, &sig.parameters, arguments),
        None => alloc::format!("#{}", method.rid()),
    }
}

/// The `extends` chain of `type_def` WITHIN `assembly`, derived-first (self at index 0), stopping at
/// a base this assembly does not declare (nil for `System.Object`, or a TypeRef into another
/// assembly). Bounded against a malformed cyclic `extends`.
///
/// # A `TypeSpec` base continues the chain, with its arguments
///
/// `class Derived<T> : Base<T>` spells its base as an instantiation, and this walk exists to number
/// slots. The numbering reads the methods of the base's definition, and it needs the arguments too:
/// `Base<T>.M(T)` is `M(int)` for a class below `Base<int>`, and that class overrides it with a
/// method `M(int)` (ECMA-335 6th ed II.9.9). Each link carries them as a dispatch key spells them
/// ([`BaseLink::key_arguments`]).
///
/// **A CHAIN THAT STOPS EARLY IS NOT A SHORTER ANSWER, IT IS A WRONG ONE REPORTED AS COMPLETE.**
/// Every caller numbers against what this returns, so a base left out is a table missing every slot
/// that base declares -- and a `callvirt` through a `Base<int>`-typed reference computes its index
/// in the base's numbering and lands past the end of the derived type's table. There is no
/// signal: the walk cannot distinguish "reached the top" from "could not go further", which is why
/// an unfollowable base ends it rather than being skipped over.
fn assembly_base_chain<'x>(assembly: &'x Assembly<'x>, type_def: TypeDef<'x>) -> Vec<BaseLink<'x>> {
    assembly_base_chain_under(assembly, type_def, &[], &[])
}

/// [`assembly_base_chain`] with the arguments in force AT `type_def` supplied, for a caller building
/// an INSTANTIATION rather than an ordinary type.
///
/// **THE SEED IS WHAT MAKES THE HEAD'S OWN ROWS CLOSABLE, AND IT COMPOSES DOWN FROM THERE.**
/// A caller building `` Bag`1[System.Int32] `` reads rows spelled in `` Bag`1 ``'s token space -- an
/// `` IBox`1<!0> `` interface row, a `` Mid`1<!0> `` base -- and neither closes under an empty list.
/// Seeding `[System.Int32]` closes the head's rows and, because the walk already composes each link
/// through the last, every link below it as well. `&[]` is the ordinary type's answer and is what
/// [`assembly_base_chain`] passes.
/// The canonical spelling and CLOSED arguments of a constructed base, composed under the arguments
/// in force at the link that spells it: `` Derived : Base<int> : Mid`1<!0> `` writes its far edge
/// open, and it closes only under what the near link supplied.
///
/// **ONE SPELLER, BECAUSE THE RESULT IS A LOOKUP KEY INTO THE PLAN.** Both callers -- the base-chain
/// walk that records what reached a link, and `vtable_methods`' seed for a base declared next door
/// -- need the string a `MonoBody` carries, and two spellings that must agree is the bug class this
/// backend keeps paying for. A spec whose arguments do not close spells nothing, and each caller
/// then treats the link exactly as it treats a plain `TypeDef` edge, which is the safe answer.
fn composed_base_instantiation(
    assembly: &Assembly<'_>,
    base: Token,
    in_force: &[SigType],
) -> Option<(String, Vec<SigType>)> {
    let SigType::GenericInst {
        definition,
        arguments,
    } = assembly.type_spec_signature(base)?
    else {
        return None;
    };
    let closed: Vec<SigType> = arguments
        .iter()
        .map(|argument| crate::generics::substitute_sig(argument, in_force))
        .collect::<Option<_>>()?;
    let spelled = crate::generics::spell_sig(
        assembly,
        &SigType::GenericInst {
            definition,
            arguments: closed.clone(),
        },
    )?;
    Some((spelled, closed))
}

fn assembly_base_chain_under<'x>(
    assembly: &'x Assembly<'x>,
    type_def: TypeDef<'x>,
    arguments: &[SigType],
    spelled: &[String],
) -> Vec<BaseLink<'x>> {
    let mut chain = Vec::new();
    let mut current = Some(type_def);
    let mut through: Option<String> = None;
    let mut in_force: Vec<SigType> = arguments.to_vec();
    let mut key_spelled = spelled.to_vec();
    for _ in 0..64 {
        let Some(td) = current else {
            break;
        };
        chain.push(BaseLink {
            type_def: td,
            through: through.take(),
            in_force: in_force.clone(),
            key_arguments: key_spelled.clone(),
        });
        let base = td.extends();
        key_spelled = key_arguments(assembly, base, &key_spelled);
        current = match base.table() {
            table::TYPE_DEF if base.row() != 0 => {
                in_force = Vec::new();
                assembly.type_def(base.row())
            }
            table::TYPE_SPEC => {
                let composed = composed_base_instantiation(assembly, base, &in_force);
                match composed {
                    Some((spelled, closed)) => {
                        through = Some(spelled);
                        in_force = closed;
                    }
                    None => {
                        through = None;
                        in_force = Vec::new();
                    }
                }
                generic_base_definition(assembly, base)
                    .filter(|token| token.table() == table::TYPE_DEF)
                    .and_then(|token| assembly.type_def(token.row()))
            }
            _ => None,
        };
    }
    chain
}

/// ONE LINK OF AN `extends` CHAIN, and the instantiation that REACHED it.
///
/// A generic base is several facts, and a walk needs them all. `class Derived : Base<int>` reaches
/// the definition `` Base`1 ``, whose rows declare the methods. The implementation that belongs in
/// an inherited slot is the body for `` Base`1[System.Int32] ``, which only the closed spelling
/// names. And the slot's key reads each `T` as `int`, so that an override in `Derived` finds it.
struct BaseLink<'x> {
    type_def: TypeDef<'x>,
    /// The CLOSED spelling of the `TypeSpec` this link was reached through, or `None` for a plain
    /// `TypeDef` edge, for the chain's own head, and for a spec that does not spell exactly.
    through: Option<String>,
    /// The type ARGUMENTS in force AT this link -- what a signature written in THIS link's token
    /// space substitutes under. EMPTY for a non-generic link.
    ///
    /// **A LINK'S OWN ROWS ARE SPELLED IN ITS OWN TOKEN SPACE, WHICH IS NOT THE DERIVED TYPE'S.**
    /// `` Bag`1<T> : IBox`1<!0> `` writes `!0` meaning `Bag`'s parameter; a consumer holding only
    /// the arguments of the type it is BUILDING closes that under `IntBag`'s -- which is empty,
    /// because `IntBag` is not generic -- and the row is declined. The spelling in `through` answers
    /// "which body", and this answers "under what"; the two are different questions about one link
    /// and both are computed by the same composition, so both travel.
    in_force: Vec<SigType>,
    /// The same arguments as the dispatch keys of the class at the chain's head spell them
    /// ([`key_arguments`]). They are written in that class's own type parameters, so the slots of a
    /// generic class are numbered once for all of its instantiations.
    key_arguments: Vec<String>,
}

/// Whether `class`, a class of `assembly`, is `System.Exception` or below it, whatever the type parameters of a generic one stand for.
fn is_below_exception<'x>(references: &[&'x Assembly<'x>], assembly: &'x Assembly<'x>, class: TypeDef<'x>) -> bool {
    let (mut assembly, mut class) = (assembly, class);
    for _ in 0..64 {
        if class.name().is_some_and(|name| (name.namespace, name.name) == ("System", "Exception")) {
            return true;
        }
        let base = class.extends();
        let definition = generic_base_definition(assembly, base).unwrap_or(base);
        let above = match definition.table() {
            table::TYPE_DEF => assembly.type_def(definition.row()).map(|class| (assembly, class)),
            _ => referenced_definition(references, assembly, definition),
        };
        let Some(above) = above else {
            return false;
        };
        (assembly, class) = above;
    }
    false
}

/// Whether a later build can have a type below `class`, a class of `declaring`, that the build of `declaring` does not know. Another
/// assembly derives from the class where it sees it. And it closes a generic class of `declaring` that is below `class`, through any method
/// or type that it does see, whether it sees `class` or not.
fn has_types_below_elsewhere(declaring: &Assembly<'_>, class: TypeDef<'_>) -> bool {
    if class.is_sealed() {
        return false;
    }
    if class.is_public() || class.is_nested() || !declaring.friend_assemblies().is_empty() {
        return true;
    }
    let generic = declaring.type_parameter_names();
    generic.keys().filter_map(|&row| declaring.type_def(row)).any(|below| {
        assembly_base_chain(declaring, below).iter().skip(1).any(|link| link.type_def.token() == class.token())
    })
}

/// Whether a CLOSED signature denotes a REFERENCE type -- decided from the signature's own element
/// encoding and never from a fallback.
///
/// **THE ENCODING ITSELF ANSWERS THIS, WHICH IS THE ONLY REASON IT IS SAFE TO ASK.** ECMA-335
/// II.23.1.16 gives `ELEMENT_TYPE_CLASS` and `ELEMENT_TYPE_VALUETYPE` distinct bytes, so a `Class`
/// is a reference type by construction rather than by resolving the token and finding no value-type
/// layout. That distinction matters because the two failure directions are not symmetric: judging a
/// reference type a VALUE type boxes a pointer into a fresh object -- wrong, and loud when the cast
/// back fails -- while judging a value type a REFERENCE type skips the allocation and leaves raw
/// bytes where an object reference is expected, which is a memory-safety defect. Anything this
/// cannot prove is a reference type therefore answers `false`.
fn is_reference_signature(sig: &SigType) -> bool {
    match sig {
        SigType::Class(_) | SigType::String | SigType::Object | SigType::SzArray(_) => true,
        SigType::Array { .. } => true,
        SigType::GenericInst { definition, .. } => {
            matches!(definition.as_ref(), SigType::Class(_))
        }
        _ => false,
    }
}

/// ONE link of a class chain: the assembly its rows live in, the type, and the type ARGUMENTS in
/// force for it.
///
/// **THE ARGUMENTS ARE PER-LINK BECAUSE A GENERIC BASE HAS ITS OWN.** `Derived<int> : Base<T>` lays
/// `Base`'s block under `[int]` and `Derived`'s under `[int]` too, but `Derived<int> : Base<string>`
/// is legal and lays them under different lists -- so one argument list for the whole chain is a
/// shape that happens to be right for the common case and silently wrong for the general one.
/// EMPTY means the link is not generic and lays out the ordinary way.
struct ChainLink<'a> {
    assembly: &'a Assembly<'a>,
    type_def: TypeDef<'a>,
    arguments: Vec<SigType>,
}

/// The entry of an interface table for `body`, which this build has at an index or another object under a symbol.
fn slot_impl_entry(body: SlotImpl) -> Option<VtableEntry> {
    Some(match body {
        SlotImpl::Rid(index) | SlotImpl::Mono(index) => VtableEntry::Func(index),
        SlotImpl::Extern(symbol) => VtableEntry::Extern(symbol),
    })
}

/// A constructed type among an object's base classes, and the build whose object has its bodies.
struct ConstructedBase<'a> {
    /// The closed spelling, which is the name its bodies have in a plan: `` Shelf`1[System.Int32] ``.
    name: String,
    /// The library whose object has the bodies, because one of its rows names the type closed: the library
    /// of `class Ints : Case<int>`, for `Case<int>` and for the `Shelf<int>` above it. `None` where this
    /// build's plan alone can have them.
    library: Option<&'a Assembly<'a>>,
    /// Whether a body of this build's plan comes before the library's. A base of a library's ordinary class
    /// takes the library's: the class's constructors run the library's bodies, and those write the static
    /// fields that the library's object has for the type.
    ours_first: bool,
}

/// The return and parameter types of an implementation with its declaring class's arguments
/// in scope. Type names allow signatures from different assemblies to compare across a base edge.
fn implementation_types(
    assembly: &Assembly<'_>,
    signature: &MethodSig,
    arguments: &[SigType],
) -> Option<Vec<crate::generics::TypeArg>> {
    use crate::generics::sig_to_type_arg;
    let arguments = arguments.iter()
        .map(|ty| sig_to_type_arg(assembly, ty).ok())
        .collect::<Option<Vec<_>>>()?;
    core::iter::once(&signature.return_type)
        .chain(&signature.parameters)
        .map(|ty| {
            let ty = sig_to_type_arg(assembly, ty).ok()?;
            if arguments.is_empty() {
                Some(ty)
            } else {
                ty.substitute(&arguments, &[])
            }
        })
        .collect()
}

/// The chain in the order every caller reads it: BASE-FIRST, `System.Object`-most ancestor at index
/// 0 and the type itself last. One function so an early stop and a completed walk cannot differ in
/// their ordering -- a reversed partial chain lays the blocks in the wrong order rather than
/// omitting them, which is a wrong offset instead of a missing field.
fn finish(mut chain: Vec<ChainLink<'_>>) -> Vec<ChainLink<'_>> {
    chain.reverse();
    chain
}

/// The DEFINITION token a `TypeSpec` base names -- `` Base`1 `` for a base spelled `Base<T>`.
///
/// `None` for a `TypeSpec` that is not a generic instantiation at all (an array or pointer base is
/// not expressible in `extends`, but the signature reader does not owe us that) and for one whose
/// definition is not a type token. Shared by the numbering walk and the layout walk so the two
/// cannot disagree about which type a generic base IS.
fn generic_base_definition(assembly: &Assembly<'_>, base: Token) -> Option<Token> {
    let SigType::GenericInst { definition, .. } = assembly.type_spec_signature(base)? else {
        return None;
    };
    match definition.as_ref() {
        SigType::Class(token) | SigType::ValueType(token) => Some(*token),
        _ => None,
    }
}

/// `type_def`'s vtable slots as `assembly` numbers them, INCLUDING inherited virtuals from a base
/// declared in a FURTHER referenced assembly. Same root-first newslot/override walk as
/// [`MetadataResolver::vtable_methods`], and -- the fix a 3-assembly inheritance chain forced -- the
/// SAME cross-assembly base-seed: when the chain's root `extends` a type in ANOTHER assembly, that
/// base's slots are numbered FIRST (recursively, resolved through `references`), so a referenced type
/// whose own base is itself a reference -- e.g. `[System.Device]AdcDriver : [corlib]Object` -- lays
/// Object's inherited virtuals as a prefix, exactly as the caller (which seeds via `vtable_methods`)
/// numbers them. Omitting that prefix under-numbered the type by its cross-assembly base's virtual
/// count, so a `callvirt` from the base's own assembly (numbered WITH the prefix) indexed a slot the
/// derived assembly laid LOWER -- the silent cross-assembly mis-dispatch a BSP driver
/// (`Rp2350AdcDriver : AdcDriver : Object`) hit only on real MMIO, where the wrong slot returned a
/// constant. Each slot's implementation is its stable extern symbol (what the owning library object
/// exports it as), ready to seed a derived type's numbering or answer a `MemberRef`'s slot. The base
/// walk is bounded like every other so a malformed cross-assembly cycle cannot loop.
///
/// `plan` is that of the module which the references are those of. It has the plan of each library with a virtual generic method, whose places
/// in a table are those that the library's own calls need. A module without a plan has none, and the plans are made here.
fn reference_vtable_slots<'x>(
    references: &[&'x Assembly<'x>],
    plan: &crate::generics::MonoPlan,
    assembly: &'x Assembly<'x>,
    type_def: TypeDef<'x>,
) -> Vec<VSlot<'x>> {
    reference_vtable_slots_seeded(references, plan, assembly, type_def, 0)
}

fn reference_vtable_slots_seeded<'x>(
    references: &[&'x Assembly<'x>],
    plan: &crate::generics::MonoPlan,
    assembly: &'x Assembly<'x>,
    type_def: TypeDef<'x>,
    depth: u32,
) -> Vec<VSlot<'x>> {
    let chain = assembly_base_chain(assembly, type_def);
    let mut slots: Vec<VSlot<'x>> = Vec::new();
    if depth < 64 {
        if let Some(root) = chain.last() {
            let base = root.type_def.extends();
            if base.row() != 0 && base.table() != table::TYPE_DEF {
                let definition = generic_base_definition(assembly, base).unwrap_or(base);
                if let Some((owner, base_td)) = referenced_definition(references, assembly, definition) {
                    slots = reference_vtable_slots_seeded(references, plan, owner, base_td, depth + 1);
                    read_in_the_class_below(&mut slots, &key_arguments(assembly, base, &[]));
                }
            }
        }
    }
    // Number generic virtuals from the library's own calls. A program
    // that makes none of those calls still needs the next slot and the
    // start of the descriptor words at the same offsets. Only a generic
    // virtual needs the library's plan.
    let position = references.iter().position(|reference| core::ptr::eq(*reference, assembly));
    let made = core::cell::OnceCell::new();
    let its_plan = || match position.and_then(|position| plan.library(position)) {
        Some(plan) => plan,
        None => &**made.get_or_init(|| {
            let mut plans = crate::generics::MonoPlan::of_libraries(references);
            position.and_then(|position| plans.swap_remove(position)).unwrap_or_default()
        }),
    };
    for (place, link) in chain.iter().enumerate().rev() {
        let td = link.type_def;
        let declaring = symbol_type_name(assembly, td.token());
        let before: Vec<DeclaredRow<'x>> = slots.iter().map(|slot| slot.filled).collect();
        for method in td.methods() {
            if !method.is_virtual() {
                continue;
            }
            let name = method.name();
            let method_key = slot_key(assembly, &method, &[]);
            let returns = return_key(assembly, &method, &[]);
            let filled = (assembly, method.rid());
            let symbol = reference_method_symbol(assembly, &declaring, &method);
            let newslot = method.flags() & 0x0100 != 0;
            for (at, body) in MetadataResolver::slots_for(assembly, its_plan, &method, link.through.as_deref()) {
                let key = alloc::format!("{method_key}{at}");
                let symbol = match body {
                    SlotImpl::Mono(index) => generic_body_symbol(assembly, index).unwrap_or_else(|| symbol.clone()),
                    _ => symbol.clone(),
                };
                if !newslot
                    && let Some(index) = lamella_metadata::overridden_slot(&slots, |slot| {
                        slot.name == name && slot.key == key && slot.returns == returns
                    })
                {
                    slots[index].impl_ = SlotImpl::Extern(symbol);
                    slots[index].filled = filled;
                    slots[index].own.push(filled);
                    continue;
                }
                slots.push(VSlot {
                    name,
                    key,
                    returns: returns.clone(),
                    public: is_public(&method),
                    filled,
                    impl_: SlotImpl::Extern(symbol),
                    own: alloc::vec![filled],
                    at,
                    together: false,
                    finalizes: is_object_finalize(td, &method),
                });
            }
        }
        replace_methods(&mut slots, &before, references, assembly, td);
        if let Some(below) = place.checked_sub(1) {
            let base = chain[below].type_def.extends();
            read_in_the_class_below(&mut slots, &key_arguments(assembly, base, &[]));
        }
    }
    slots
}

/// The vtable slot a `callvirt` dispatches through, for a call naming `name` with the parameter
/// `key` on a type whose laid-out slots are `slots`: the slot of the declaration the call names.
///
/// That declaration is the most-derived one at or above the named type (ECMA-335 III.4.2), and
/// `declared_virtual` says whether it is virtual. A non-virtual declaration hides every inherited
/// virtual method with its signature, so the call is direct and has no slot. A virtual one owns the
/// LAST slot with its name and key: a `newslot` declaration appends its slot after every inherited
/// one, an override takes the most-derived inherited slot with its signature
/// ([`lamella_metadata::overridden_slot`]), and no type between the declaration and the named type
/// declares the member again. The FIRST matching slot belongs to a hidden method whenever a class in
/// the chain re-declares the member with `new virtual`.
///
/// `None` for `declared_virtual` means no class in the chain declares the member; the slots are laid
/// over the same chain, so none of them matches either.
fn call_site_slot(
    slots: &[VSlot<'_>],
    name: &str,
    key: &str,
    declared_virtual: Option<bool>,
) -> Option<usize> {
    if declared_virtual == Some(false) {
        return None;
    }
    slots
        .iter()
        .rposition(|slot| slot.name == Some(name) && slot.key == key)
}

/// Whether the most-derived declaration of `name` with the parameter `key` along `chain` is virtual,
/// or `None` when no link declares that member. `chain` is derived-first and within `assembly`.
fn declared_virtual_in(
    assembly: &Assembly<'_>,
    chain: &[BaseLink<'_>],
    name: &str,
    key: &str,
) -> Option<bool> {
    chain.iter().find_map(|link| {
        link.type_def
            .methods()
            .find(|method| {
                method.name() == Some(name) && slot_key(assembly, method, &link.key_arguments) == key
            })
            .map(|method| method.is_virtual())
    })
}

/// [`MetadataResolver::declared_virtual`] for a type a referenced assembly declares, over the chain
/// and the cross-assembly base that [`reference_vtable_slots_seeded`] numbers the type's slots with.
fn reference_declared_virtual<'x>(
    references: &[&'x Assembly<'x>],
    assembly: &'x Assembly<'x>,
    type_def: TypeDef<'x>,
    name: &str,
    key: &str,
    depth: u32,
    arguments: &[String],
) -> Option<bool> {
    let chain = assembly_base_chain_under(assembly, type_def, &[], arguments);
    if let Some(declared) = declared_virtual_in(assembly, &chain, name, key) {
        return Some(declared);
    }
    if depth >= 64 {
        return None;
    }
    let base = chain.last()?.type_def.extends();
    if base.row() == 0 || base.table() == table::TYPE_DEF {
        return None;
    }
    let definition = generic_base_definition(assembly, base).unwrap_or(base);
    let (owner, base_td) = referenced_definition(references, assembly, definition)?;
    let reached = key_arguments(assembly, base, &chain.last()?.key_arguments);
    reference_declared_virtual(references, owner, base_td, name, key, depth + 1, &reached)
}

/// The definition of the type the `TypeRef` `type_ref`, a row of `assembly`'s tables, names, with the one of
/// `references` that declares it ([`Assembly::referenced_type`]). `None` for a token that is not a `TypeRef`, or one
/// no reference declares.
///
/// The free-standing form of [`MetadataResolver::reference_type_of`], for the walks that hold a
/// reference list and no resolver: both reference-side chain walks, so a base's slots and the search
/// for a declaration along it read one table, and the value-type resolution.
fn referenced_definition<'x>(
    references: &[&'x Assembly<'x>],
    assembly: &Assembly<'_>,
    type_ref: Token,
) -> Option<(&'x Assembly<'x>, TypeDef<'x>)> {
    let (ordinal, type_def) = assembly.referenced_type(type_ref, references)?;
    Some((*references.get(ordinal)?, type_def))
}

/// Where a dispatched method's implementation lives -- a vtable slot's or an itable entry's emitted
/// form: a module FUNCTION INDEX (this-assembly implementation), or the stable extern symbol of a
/// referenced-assembly implementation the linker resolves cross-object (an inherited,
/// not-overridden base virtual -- e.g. `System.Object.ToString.` for a program type that never
/// overrides `ToString` -- or a library type's interface implementation, reached when the PROGRAM
/// allocates that type and dispatches through the interface).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtableEntry {
    /// A module function index (the this-assembly implementation).
    Func(u32),
    /// A referenced-assembly implementation, by its stable extern symbol.
    Extern(String),
    /// A marker interface's entry in the interface table. Its target word is zero.
    Membership,
}


/// Marks a descriptor as describing an ARRAY rather than a class, in the high bits of word 0; the
/// low bits carry the rank (1 = szarray). No real `payload_size` can collide: payloads are object
/// byte sizes, far below this.
pub const ARRAY_DESC_MARK: u32 = 0xA500_0000;

/// Whether this build stores string BYTES (either UTF-8 tier) rather than UTF-16 units -- the one
/// question the storage encoding asks, answered in ONE place and read by both the blob emission and
/// the descriptor below.
///
/// `cfg!` rather than `#[cfg]` so every backend compiles BOTH arms and only the value changes: a tier
/// switched on but never compiled is how a declared-and-unread storage feature came about, and how
/// the UTF-8 tiers came to be honored by one backend out of three.
pub const STORAGE_IS_BYTES: bool =
    cfg!(any(feature = "string-utf8", feature = "string-utf8-wtf8"));

/// `System.String`'s descriptor HEADER WORDS -- the ratified ARRAY form, conditioned on the storage
/// tier.
///
/// In UTF-16 storage the payload holds the character count, the code units and a terminating zero.
/// The string element kind tells the collector to include that final unit in the object's size.
///
/// Under `string-utf8` / `string-utf8-wtf8` IT CANNOT BE, and no element width fixes it: the blob is
/// `[unit_count][byte_len][bytes]`, so the first payload word is a UNIT count while the storage is
/// BYTES, and there is a second header word besides. The array form would compute
/// `4 + unit_count * width` and be wrong in both directions. So the kind is `ELEMENT_KIND_OPAQUE`,
/// which is the format's existing "I cannot stride this" -- the same answer a struct element gives.
/// A collector must REFUSE to size it rather than guess, because a wrong footprint does not corrupt
/// one object, it desynchronizes the walk over every object above it.
///
/// The DISPATCH half is unaffected by the tier: word 2 and the vtable laid before the words are what
/// `s.ToString()` and `o is string` read, and those are right in all three tiers.
#[must_use]
pub fn string_descriptor_words(type_tag: u32) -> [u32; ARRAY_DESC_WORDS] {
    let element_kind = if STORAGE_IS_BYTES {
        ELEMENT_KIND_OPAQUE
    } else {
        ELEMENT_KIND_UTF16_STRING
    };
    [
        ARRAY_DESC_MARK | 1,
        element_kind,
        type_tag,
        0,
        0,
        ARRAY_CAST_CLASS_NONE,
    ]
}

/// How many header words an ARRAY descriptor lays:
/// `[MARK|rank@0][element_kind@4][type_tag@8][base_ptr@12][element_desc@16][element_cast_class@20]`.
///
/// **IT IS FIXED, AND THAT IS WHAT LETS AN ARRAY CARRY AN ITABLE AT ALL.** A class descriptor's
/// itable is found from `nrefs@4` -- `desc + 16 + nrefs*4` -- and an array's word 1 is its element
/// KIND, not a reference count, so that arithmetic lands past the words on nothing. An array's
/// itable is therefore found at a CONSTANT offset, and this count is where the constant comes from.
///
/// Every array-form descriptor is this long, [`string_descriptor_words`] included.
pub const ARRAY_DESC_WORDS: usize = 6;

/// The byte offset of an ARRAY descriptor's itable COUNT word -- immediately past its fixed header,
/// where every backend lays the itable it lays for a class. See [`ARRAY_DESC_WORDS`].
pub const ARRAY_ITABLE_OFFSET: u32 = ARRAY_DESC_WORDS as u32 * 4;

/// The byte offset of an ARRAY descriptor's `element_cast_class` word, the sixth of its header.
///
/// A value element uses its array cast class (ECMA-335 6th ed III.4.3). An interface element
/// uses its type-test tag for a lookup in the stored object's interface table.
/// A pointer to a primitive or enum records which other pointer types can
/// copy its bits. Other elements use [`ARRAY_CAST_CLASS_NONE`].
pub const ARRAY_CAST_CLASS_OFFSET: u32 = 20;

/// The mask selecting [`ARRAY_DESC_MARK`] out of word 0; the remainder is the rank.
pub const ARRAY_DESC_MARK_MASK: u32 = 0xFF00_0000;

pub(crate) fn array_header(words: &[u32]) -> Option<(u32, u32, u32)> {
    let &[marked_rank, kind, _, _, _, cast_class] = words else { return None };
    (marked_rank & ARRAY_DESC_MARK_MASK == ARRAY_DESC_MARK)
        .then_some((marked_rank & !ARRAY_DESC_MARK_MASK, kind, cast_class))
}

/// Element kind 0 -- the elements are REFERENCES (4-byte pointers a collector traces). Collision-free
/// by construction rather than by convention: the frozen primitive code space starts at 1.
pub const ELEMENT_KIND_REFERENCE: u32 = 0;

/// An unmanaged pointer takes one word regardless of the size of its referent.
/// The collector skips it and the array accessors cannot box it
/// (ECMA-334 2nd ed 25.2, Pointer types).
pub const ELEMENT_KIND_POINTER: u32 = 0xFC;

/// Element kind for a value type that is NOT one of the frozen primitives (a struct element). It
/// carries no width, so a consumer cannot stride by it -- deliberately: the point is that such an
/// array is NOT scannable by this scheme. A struct element holding a reference field would need
/// per-element offsets, which word 1 cannot express, so this code says "do not scan" rather than
/// inviting a wrong answer. Chosen outside the frozen code space so it can never be mistaken for one.
pub const ELEMENT_KIND_OPAQUE: u32 = 0xFF;

/// Element kind for a `Nullable<T>` element. A collector strides and scans it as it does any struct
/// element, through the element type's descriptor in `element_desc@16`, and a cast or an array store
/// compares it by that descriptor's identity. It has a kind of its own because boxing one gives its
/// value or a null reference rather than the element itself (ECMA-335 6th ed III.4.1), so an untyped
/// reader that would box an element as it is (`Array.GetValue`) must tell it apart.
pub const ELEMENT_KIND_NULLABLE: u32 = 0xFD;

/// The frozen element code for arrays of `System.Char` and `System.UInt16`.
pub const ELEMENT_KIND_UTF16_UNIT: u32 = 4;

/// String storage with a trailing zero code unit beyond the managed length.
pub const ELEMENT_KIND_UTF16_STRING: u32 = 0xFE;

/// The element KIND for an array element the name table cannot answer for -- a `TypeSpec`, which
/// has no name row -- read off the signature that spells it.
///
/// The signature distinguishes a pointer from an array even when neither
/// has a name (ECMA-335 1st ed II.22.2.12, Type). An array of unmanaged
/// pointers holds raw addresses (ECMA-335 1st ed II.13.4.1, Unmanaged
/// Pointers). An array of those arrays holds references to array objects
/// that the collector must trace (ECMA-335 1st ed I.7.9.1, Array Types).
///
///   * A NESTED ARRAY is a reference whatever its own element is: `int[][]` holds pointers to
///     `int[]` objects. Calling it [`ELEMENT_KIND_OPAQUE`] told a collector it could neither trace
///     nor stride an array of LIVE references, and told `Array.GetValue` to box an element that is
///     already an object -- against `element_desc@16`, which for a nested array is absent.
///   * A generic instantiation encodes `CLASS` or `VALUETYPE` after `GENERICINST`
///     (ECMA-335 3rd ed II.23.2.12, Type). This distinguishes an array of class
///     instances from an array of structs even when the build cannot resolve
///     the generic definition in another assembly.
///
/// Everything else stays OPAQUE. **The default is the honest direction and not merely the cautious
/// one**: OPAQUE means "do not stride and do not trace", and a collector told to trace a value
/// follows whatever the first word of a struct happens to hold.
///
/// A FUNCTION rather than a match arm at its one call site, because the rule reads several
/// descriptor consumers at once -- the collector's stride and trace, `Array.GetValue`'s box-or-read
/// branch, and an `(object[])` cast -- and a rule that has a name is one a reader can look for.
#[must_use]
fn type_spec_element_kind(signature: Option<&SigType>) -> u32 {
    match signature {
        Some(SigType::Pointer(_)) => ELEMENT_KIND_POINTER,
        Some(SigType::SzArray(_) | SigType::Array { .. }) => ELEMENT_KIND_REFERENCE,
        Some(SigType::GenericInst { definition, .. }) => match definition.as_ref() {
            SigType::Class(_) => ELEMENT_KIND_REFERENCE,
            _ => ELEMENT_KIND_OPAQUE,
        },
        _ => ELEMENT_KIND_OPAQUE,
    }
}

/// The array descriptor's word-1 element KIND for an element spelled by a SIGNATURE rather than
/// named by a token -- the rank-N case, whose element arrives inside the TypeSpec's
/// `SigType::Array { element, rank }`.
///
/// THE SIGNATURE-SIDE TWIN OF [`MetadataResolver::array_element`]'s token-side derivation, and the
/// two must agree. They share the part that could drift: both bottom out in
/// [`primitive_element_kind`], the frozen table, so a primitive cannot be coded two ways. Only how
/// the element's identity ARRIVES differs -- a name off a token there, a lead byte here -- and for
/// the cases a signature spells it is the more direct of the two: `Class` and `ValueType` state
/// class-or-struct outright, where the token path resolves a row and asks `is_value_type()`.
#[must_use]
fn sig_element_kind(element: &SigType) -> u32 {
    if let Some((namespace, name)) = primitive_sig_name(element) {
        return primitive_element_kind(namespace, name).unwrap_or(ELEMENT_KIND_REFERENCE);
    }
    match element {
        SigType::Class(_) | SigType::Object => ELEMENT_KIND_REFERENCE,
        SigType::ValueType(_) => ELEMENT_KIND_OPAQUE,
        other => type_spec_element_kind(Some(other)),
    }
}

/// The frozen primitive element code for a `System` primitive by name, or `None` if it is not one.
///
/// MIRRORS `lamella_cil_runtime::object::PrimKind` (`object.rs:195`), whose codes are FROZEN for the
/// baked-image format: `I1=1 U1=2 I2=3 U2=4 I4=5 I8=6 F4=7 F8=8`, and whose `byte_width` derives the
/// element size from the code alone -- which is what lets an untyped `System.Array` body compute a
/// byte range at run time.
///
/// It is mirrored rather than imported because `lamella-aot` does not depend on the interpreter
/// crate. That makes this a SECOND copy of a shared code space, which is the shape that bites later;
/// both crates already depend on `lamella-cil`, so that is where the enum belongs. Raised with the
/// runtime rather than moved unilaterally.
#[must_use]
pub fn primitive_element_kind(namespace: &str, name: &str) -> Option<u32> {
    if namespace != "System" {
        return None;
    }
    Some(match name {
        "SByte" => 1,
        "Byte" | "Boolean" => 2,
        "Int16" => 3,
        "UInt16" | "Char" => 4,
        "Int32" | "UInt32" => 5,
        "Int64" | "UInt64" => 6,
        "Single" => 7,
        "Double" => 8,
        _ => return None,
    })
}

/// Whether `namespace.name` is one of the two native-int structs, `System.IntPtr` and `System.UIntPtr`.
///
/// The class library declares both with no instance field, since a value of either IS the native int
/// (`native int` and `native unsigned int`, ECMA-335 Partition I, 12.1). So their field layout is ZERO
/// bytes where their value is one pointer-sized word, and a path that builds one in a cell sized by its
/// fields builds it in nothing.
pub(crate) fn is_native_int_struct(namespace: &str, name: &str) -> bool {
    namespace == "System" && matches!(name, "IntPtr" | "UIntPtr")
}

/// The bytes a value of one of the two native-int structs occupies -- in a box, as one array element,
/// as a field reached through its type's token, and as the temp a `newobj` builds it in: one
/// pointer-sized word, the width `primitive_sizeof` and a local of the type give it. `None` for every
/// other type.
pub(crate) fn native_int_size(namespace: &str, name: &str) -> Option<u32> {
    is_native_int_struct(namespace, name).then_some(TargetLayout::ilp32().pointer_size)
}

/// The payload a value of a `System` primitive occupies -- boxed, or as one array element -- derived
/// from its FROZEN element code so this is a view of [`primitive_element_kind`] rather than a second
/// table beside it.
///
/// It has to exist because the metadata cannot answer: corlib declares `System.Int32` and its
/// siblings with consts and methods and NO INSTANCE FIELD, so their `value_type_layout` is ZERO
/// bytes. Everything that must agree about the width of a primitive -- what a `box` allocates, what
/// an array strides by, and what the boxed type's DESCRIPTOR says its payload is -- reads it here.
/// A descriptor answering 0 for `System.Int32` is not a cosmetic gap: `Array.GetValue` boxes an
/// element against exactly that number.
#[must_use]
pub fn primitive_value_size(namespace: &str, name: &str) -> Option<u32> {
    primitive_element_kind(namespace, name).map(|kind| match kind {
        1 | 2 => 1,
        3 | 4 => 2,
        6 | 8 => 8,
        _ => 4,
    })
}

/// Per-type emission metadata the backend's GC module path consumes: the type's identity tag (appended
/// to its TypeDesc for mixed mode), its vtable (function indices in slot order, laid BEFORE the TypeDesc),
/// and its itable (interface-method tag -> function index, laid AFTER). Produced by
/// [`MetadataResolver::type_descriptors`].
#[derive(Debug, Clone)]
pub struct TypeMeta {
    /// The type's handle, `TypeHandle(token.0)`.
    pub handle: TypeHandle,
    /// The FNV identity tag, appended to the TypeDesc.
    pub type_tag: u32,
    /// Virtual-method slots in order (empty if the type has no virtuals): a module function index,
    /// or the extern symbol of an inherited referenced-assembly implementation.
    pub vtable: Vec<VtableEntry>,
    /// The slot to register for finalization. An inherited override can be
    /// empty for one class and do work for another. Omitting the registration
    /// leaves the virtual method table intact.
    pub finalizer_slot: Option<usize>,
    /// Interface dispatch entries -- `(interface_method_tag, implementation)`. The implementation is
    /// a module function for a this-assembly type, and a referenced-assembly EXTERN for a
    /// reference-owned one (a library type the program allocates: its interface implementations are
    /// the library's, reached across the link exactly as an inherited vtable slot is).
    pub itable: Vec<(u32, VtableEntry)>,
    /// The immediate in-program base type's handle, or `None` at the chain's end (a BCL base or
    /// System.Object). The backend lays this as the TypeDesc base_ptr@12 a `castclass` scan walks.
    pub base: Option<TypeHandle>,
    /// A pointer type's element type, or the `T` of the class library's `Nullable<T>`. The backend
    /// lays this, when present, as the TypeDesc base_ptr@12, in place of the base, and lays this
    /// type's descriptor with its size and reference offsets.
    ///
    /// A pointer type is defined by its location signature alone (ECMA-335 6th ed I.8.9.2) and has
    /// no base class. A `Nullable<T>` has `System.ValueType` as its base, but no object is ever a
    /// `Nullable<T>`: boxing one gives a boxed `T` or a null reference (ECMA-335 6th ed III.4.1). So
    /// no cast walks up from its descriptor, which describes only an array's element, and the word
    /// names `T`'s descriptor, the one `Array.GetValue` boxes an element's value with and
    /// `Array.SetValue` requires of a box it stores. [`NULLABLE_TYPE_KIND`] marks such a
    /// descriptor, so reflection does not read the word as its base.
    pub pointee: Option<TypeHandle>,
    /// One for an interface or the root object, the CLI primitive element code for a boxed
    /// scalar or enum, [`NULLABLE_TYPE_KIND`] for a `Nullable<T>` whose descriptor names its `T`,
    /// and zero for other types.
    pub reflection_kind: u8,
    /// The descriptor's own header WORDS -- `[payload, nrefs, tag, base_ptr=0]` then the ref_offsets,
    /// the SAME shape an `Alloc`'s `TypeDescLiteral` carries -- or `None` for a value type. Populated
    /// by [`type_descriptors`](Self::type_descriptors) (from [`reference_layout_of`](Self::reference_layout_of),
    /// the one layout source the `newobj` path also sizes by). It lets a LIBRARY object lay a rich
    /// descriptor for an exported type it never allocates or type-tests -- so a consumer that derives
    /// from that type across the assembly boundary (its base_ptr edge naming the type's canonical
    /// symbol) links against ONE authoritative copy, in its owner, rather than a byte-fragile copy the
    /// consumer would have to reconstruct. `--gc-sections` drops an unreferenced one for zero flash, so
    /// this only grows the reached set. Left `None` on the reference-owned metas that a consumer's
    /// [`reference_type_meta`](Self::reference_type_meta) stages (that path never lays the base itself).
    pub words: Option<Box<[u32]>>,
    /// Whether a library lays this descriptor without a use of its own: true for each type that the
    /// library declares. Another assembly's object can name any of them, the hidden ones too, because
    /// the code of a generic type or method is in the object of the assembly that closes it. The program
    /// that closes `class Node<T> : Hidden` has a descriptor whose base is `Hidden`, and the
    /// `new Slot[4]` of a generic class makes an array whose elements are the library's. A link drops
    /// each descriptor that nothing it keeps names.
    pub exported: bool,
    /// Whether the assembly that declares the type lays its only descriptor: a library's ordinary class below
    /// a constructed type, `class Ints : Case<int>`. Its tables name bodies of the library's own plan. Every
    /// other object names that copy, and needs [`vtable`](Self::vtable) for its length alone, because a
    /// descriptor's symbol stands before its table and a reference is to the words after it.
    pub laid_by_owner: bool,
    /// The type's namespace-qualified name -- `Ns.Outer` for a namespaced type, the bare name for one
    /// in the global namespace -- which is what `Object.ToString()` answers with and what the
    /// descriptor's NAME word points at. A reflected vector takes its element's name followed by
    /// `[]`. A descriptor without a name carries a name word of 0.
    ///
    /// It rides here, beside the vtable and itable, because it is per-TYPE data every object-emitting
    /// backend already receives -- the alternative, a parallel table threaded to each `lower_object_*`
    /// entry point, is a second source keyed by the same handle.
    pub full_name: Option<alloc::boxed::Box<str>>,
}

pub(crate) const TYPE_KIND_OFFSET: u32 = 4;
pub(crate) const ROOT_TYPE_KIND: u8 = 1;
pub(crate) const POINTER_TYPE_KIND: u8 = lamella_metadata::signature::element::PTR;
pub(crate) const ARRAY_TYPE_KIND: u8 = lamella_metadata::signature::element::ARRAY;

/// The reflection kind of a `Nullable<T>` descriptor that names its `T` in base_ptr@12 (see
/// [`TypeMeta::pointee`]). It lies outside the CLI element codes the other kinds use, as
/// [`ELEMENT_KIND_NULLABLE`] lies outside the frozen element codes, so it equals no primitive's
/// kind that an unbox compares a box's kind against.
pub const NULLABLE_TYPE_KIND: u8 = 0xFD;

impl TypeMeta {
    pub(crate) fn descriptor_link(&self) -> Option<TypeHandle> {
        self.pointee.or(self.base)
    }
}

/// The enclosing type's assembly can forward it and all its nested types
/// to another assembly (ECMA-335 6th ed II.6.8, Type forwarders).
fn declaring_scope<'a>(assembly: &'a Assembly<'a>, token: Token, references: &[&'a Assembly<'a>]) -> Option<&'a str> {
    if token.table() != table::TYPE_REF {
        return None;
    }
    let given = |name: &str| references.iter().find(|a| a.assembly_name() == Some(name)).map(|a| **a);
    assembly.assembly_that_declares(token, &given)
}

fn type_assembly_ref<'a>(assembly: &Assembly<'a>, token: Token) -> Option<(Token, &'a str)> {
    if token.table() != table::TYPE_REF {
        return None;
    }
    let scope = assembly.type_ref(token.row())?.resolution_scope();
    if scope.table() != table::ASSEMBLY_REF {
        return None;
    }
    Some((scope, assembly.assembly_ref(scope.row())?.name()?))
}

fn has_core_type_scope(assembly: &Assembly<'_>, token: Token, references: &[&Assembly<'_>]) -> bool {
    if token.table() == table::TYPE_DEF {
        return assembly.is_core_library();
    }
    let Some((scope, name)) = type_assembly_ref(assembly, token) else {
        return false;
    };
    if let Some(owner) = references.iter().find(|owner| owner.assembly_name() == Some(name)) {
        return owner.is_core_library();
    }
    matches!(name, "mscorlib" | "System.Private.CoreLib" | "System.Runtime" | "netstandard")
        || assembly.type_refs().any(|r| {
            r.resolution_scope() == scope
                && r.name().is_some_and(|n| (n.namespace, n.name) == ("System", "Object"))
        })
}

/// .NET also declares core methods in assemblies such as `System.Console`.
/// Match the reference's key or token against the caller's framework references.
/// An unrelated library can declare its own `System.Math.Max`.
fn framework_contract(assembly: &Assembly<'_>, name: &str) -> bool {
    if name != "System" && !name.starts_with("System.") {
        return false;
    }
    let Some(reference) = assembly.assembly_refs().find(|r| r.name() == Some(name)) else {
        return false;
    };
    let key = reference.public_key_or_token();
    !key.is_empty() && assembly.assembly_refs().any(|r| {
        matches!(r.name(), Some("System.Runtime" | "mscorlib" | "netstandard"))
            && r.public_key_or_token() == key
    })
}

/// Whether `token`, read in `assembly`, names the class library's `System.Nullable<T>`: the one value
/// type whose box is not itself, since boxing one gives its value or a null reference (ECMA-335 6th ed
/// III.4.1).
fn is_core_nullable_definition(assembly: &Assembly<'_>, token: Token, references: &[&Assembly<'_>]) -> bool {
    assembly.type_token_name(token)
        .is_some_and(|n| (n.namespace, n.name) == ("System", "Nullable`1"))
        && has_core_type_scope(assembly, token, references)
}

fn reflection_kind<'a>(
    owner: &'a Assembly<'a>,
    definition: TypeDef<'a>,
    references: &[&'a Assembly<'a>],
) -> u8 {
    if definition.extends().row() == 0
        && (definition.is_interface()
            || owner.type_token_name(definition.token())
                .is_some_and(|name| (name.namespace, name.name) == ("System", "Object")))
    {
        return ROOT_TYPE_KIND;
    }
    unbox_normal_form(owner, definition.token(), references).unwrap_or(0)
}

impl<'a> MetadataResolver<'a> {
    /// The MIR slot a signature occupies IN THIS RESOLVER'S WORLD -- its own assembly, its argument
    /// world, and its REFERENCES. Every question of the form "what does this signature type look
    /// like here" goes through it.
    ///
    /// **IT EXISTS BECAUSE THE REFERENCES ARE LOAD-BEARING AND SEVEN CALLERS WERE DROPPING THEM.**
    /// [`mir_type`] is [`mir_type_across`] with an empty reference list, so a signature naming a
    /// REFERENCED assembly's value type -- `System.Decimal`, `System.Guid`,
    /// `System.Collections.DictionaryEntry` -- answered `None`, and each caller's own
    /// `unwrap_or(MirType::I32)` then turned "I could not resolve this" into "it is an `int32`".
    /// The LOCAL such a value is stored into is typed by `build::mir_type`, which does pass the
    /// references, so the two met at a verifier `TypeMismatch { expected: ValueType { size: 16 },
    /// found: I32 }` and the whole method was refused.
    ///
    /// **AND IT IS ONE RULE WITH SEVERAL POSITIONS, WHICH IS WHY IT IS EXTRACTED RATHER THAN
    /// CORRECTED PER SITE.** `static_slot_words` says the same sentence about static WIDTHS
    /// ("without them a `SigType::ValueType` naming a cross-assembly struct answers `None`, which
    /// is indistinguishable here from a scalar") and `field_type` has always passed them; the
    /// call-RESULT positions were the ones left. Going through here means the next position cannot
    /// be added without this answer.
    ///
    /// **THE REFERENCES ARE THE ARGUMENT WORLD'S.** A token a type argument put in `sig` is read in
    /// the assembly that wrote it, and only that assembly's list resolves it there: a token is scoped
    /// to the metadata binary that holds it (ECMA-335 4th ed, I.9.2.1), and a type token in a
    /// signature is a row of that module's TypeDef, TypeRef or TypeSpec table (II.23.2.8). The
    /// argument world's list begins with the owner's own, so a token of the owner reads the same
    /// through it.
    fn slot_type(&self, sig: &SigType) -> Option<MirType> {
        mir_type_across(
            sig,
            self.assembly,
            self.argument_assembly,
            self.argument_world_references(),
            &TargetLayout::ilp32(),
        )
    }

    /// The delegate type a delegate member (`.ctor` or `Invoke`) belongs to: the owning assembly's
    /// ordinal among the references (`None` for this assembly), that assembly, the delegate's
    /// `TypeDef`, and the type arguments of a CONSTRUCTED generic delegate (empty otherwise). `None`
    /// for a member of any type that is not a delegate.
    ///
    /// **A MEMBER OF A CONSTRUCTED GENERIC DELEGATE IS REACHED THROUGH A `TypeSpec`**, and a spec
    /// has no name: csc writes `f(6)` for an `Fn<int, int> f` as `callvirt Fn`2<int32,
    /// int32>::Invoke`, and builds the delegate through that type's `.ctor`. Asked for its declaring
    /// type's name, such a member answers nothing, so neither the construction nor the call was
    /// recognized as a delegate's; both fell to the ordinary call path, which cannot resolve a
    /// runtime-implemented member, and every generic delegate was refused. The definition the spec
    /// instantiates is the delegate type.
    fn delegate_member_owner(
        &self,
        token: Token,
    ) -> Option<(Option<usize>, &'a Assembly<'a>, TypeDef<'a>, Vec<SigType>)> {
        let spec = match token.table() {
            table::MEMBER_REF => Some(self.assembly.member_ref(token.row())?.parent())
                .filter(|parent| parent.table() == table::TYPE_SPEC),
            _ => None,
        };
        let ((ordinal, owner, type_def), arguments) = match spec {
            Some(spec) => {
                let SigType::GenericInst { definition, arguments } =
                    self.assembly.type_spec_signature(spec)?
                else {
                    return None;
                };
                let (SigType::Class(generic) | SigType::ValueType(generic)) = definition.as_ref()
                else {
                    return None;
                };
                (self.type_home(self.assembly, *generic)?, arguments)
            }
            None => (self.method_home(self.assembly, token)?, Vec::new()),
        };
        type_def.is_delegate().then_some((ordinal, owner, type_def, arguments))
    }

    /// Whether a delegate that `constructor` makes takes one argument less than its method `target`: the delegate has the first
    /// one itself, where an open delegate takes it from its caller (ECMA-335 6th ed II.14.6.1).
    fn binds_an_argument(&self, target: &CallInfo, constructor: &Operand) -> bool {
        let Operand::Token(constructor) = constructor else { return false };
        self.delegate_member_owner(*constructor)
            .and_then(|(_, _, ty, _)| ty.methods().find(|m| m.name() == Some("Invoke"))?.signature())
            .is_some_and(|invoke| invoke.parameters.len() + 1 == target.args)
    }

    /// Whether `ctor` (of `arity` parameters, resolved in `world`) hands its FIRST argument on,
    /// unchanged and in position, until it reaches `System.Exception`'s own constructor -- which is
    /// the one that stores it into `_message`.
    ///
    /// **THE WALK IS THE ONLY THING THAT KNOWS WHAT THE ARGUMENT MEANT**, because the tag path
    /// runs no constructor. `class E : Exception { E(string code) : base("fixed") {} }` is a
    /// perfectly ordinary type whose `Message` is `fixed`; putting `code` in flight for it yields
    /// a WRONG MESSAGE THAT READS EXACTLY LIKE A RIGHT ONE, and there is nothing in the output for
    /// a reader to catch it by. Declining leaves such a throw answering the TYPE NAME: a DEGRADED
    /// answer a reader CAN recognize, which is strictly better than a plausible one they cannot.
    /// It is also exactly what the throw answered before the message word existed, so declining
    /// costs nothing that was working.
    ///
    /// **POSITIONAL, NOT MERELY PRESENT.** The body must be `ldarg.0; ldarg.1; ..; ldarg.K; call
    /// base..ctor`, the leading arguments forwarded each in its own place, followed only by stores
    /// into the type's own fields and `ret` ([`positional_base_forward`]). A body that reorders them,
    /// or passes a literal, or does anything else at all, is declined rather than guessed at -- and
    /// so is a constructor whose declaring type this build cannot open, because "cannot read it"
    /// and "read it and it forwards" are not the same fact.
    ///
    /// The depth bound is the chain `ArgumentNullException -> ArgumentException -> SystemException
    /// -> Exception` with room over it; a chain longer than that declines rather than walks, since
    /// nothing here can prove a cycle absent.
    fn ctor_forwards_message(
        &self,
        world: &'a Assembly<'a>,
        ctor: Token,
        arity: usize,
    ) -> bool {
        let mut world = world;
        let mut current = ctor;
        let mut arity = arity;
        for _ in 0..8 {
            let Some(method) = world.resolve_method(current) else {
                return false;
            };
            let Some(declaring) = method.declaring_type else {
                return false;
            };
            if declaring.namespace == "System" && declaring.name == "Exception" {
                return true;
            }
            let Some((_, owner, type_def)) = self.method_home(world, current) else {
                return false;
            };
            let Some(body) = type_def
                .methods()
                .filter(|method| method.name() == Some(".ctor"))
                .find(|method| {
                    method
                        .signature()
                        .is_some_and(|signature| signature.parameters.len() == arity)
                })
                .and_then(|method| method.body())
            else {
                return false;
            };
            let own_fields: Vec<Token> = type_def.fields().map(|field| field.token()).collect();
            let Some((next, forwarded)) = positional_base_forward(&body.code, arity, &own_fields)
            else {
                return false;
            };
            world = owner;
            current = next;
            arity = forwarded;
        }
        false
    }

    /// The assembly that defines the root object supplies the runtime's
    /// exception classes. Another assembly may declare its own System.Exception.
    fn exception_owner(&self) -> Option<(Option<usize>, &'a Assembly<'a>)> {
        if self.assembly.is_core_library() {
            return Some((None, self.assembly));
        }
        let (ordinal, &owner) = self.references.iter().enumerate()
            .find(|(_, assembly)| assembly.is_core_library())?;
        Some((Some(ordinal), owner))
    }

    /// A fault can name a class that no operand in the program mentions.
    /// Use its descriptor and the message field from the same core library.
    #[cfg(any(feature = "arm32", feature = "riscv32"))]
    pub(crate) fn fault_layout(&self, namespace: &str, name: &str) -> Option<ReferenceLayout> {
        let (ordinal, owner) = self.exception_owner()?;
        let ty = owner.find_type(namespace, name)?;
        let mut layout = self.reference_layout_of(owner, ty)?;
        if let Some(n) = ordinal {
            layout.handle = reference_handle(n, ty.token().0);
        }
        Some(layout)
    }

    /// The reference layout of `type_def` (declared in `owner`) -- payload size and
    /// reference-field offsets; `None` for a value type. Used for a `newobj` of either a
    /// this-assembly class or a referenced-assembly class. The payload spans the WHOLE extends
    /// chain, base blocks first ([`Self::cross_class_chain`]) -- INCLUDING a base declared in
    /// another assembly. A derived class's own TypeDef often declares NO fields
    /// (`AutoResetEvent : WaitHandle` same-assembly; a BSP's `Rp2350I2cDriver : I2cDriver`
    /// cross-assembly, where the base carries `_probeScratch`), and sizing it by the visible
    /// portion alone allocated OVERLAPPING objects -- the first write through an inherited
    /// field then rewrote the NEXT object's header. Each block computes from its OWNING
    /// assembly's metadata, so both sides of a boundary agree on every offset.
    fn reference_layout_of(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
    ) -> Option<ReferenceLayout> {
        if type_def.is_value_type() {
            return None;
        }
        let mut size = 0u32;
        let mut reference_offsets = Vec::new();
        for link in self.cross_class_chain(owner, type_def, &[]) {
            let layout = self.link_layout(&link)?;
            for offset in layout.reference_offsets {
                reference_offsets.push(size + offset);
            }
            size = (size + layout.size).next_multiple_of(4);
        }
        Some(ReferenceLayout {
            handle: TypeHandle(type_def.token().0),
            size,
            reference_offsets,
        })
    }

    /// The EXTENDS chain of `type_def` (declared in `owner`), BASE-FIRST (the System.Object-most
    /// ancestor first, `type_def` itself last), each link paired with its OWNING assembly. A
    /// TypeDef base continues in the same assembly; a TypeRef base hops through the resolver's
    /// reference list ([`Self::find_reference_type`] -- name-based, first declarer wins, the one
    /// cross-assembly rule) and continues in the owner it resolves to. Stops at an absent or
    /// unresolvable base; bounded against a malformed cyclic chain like `subtype_tags`' walk.
    fn cross_class_chain(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
    ) -> Vec<ChainLink<'a>> {
        Self::class_chain_among(&self.references, owner, type_def, arguments)
    }

    /// [`Self::cross_class_chain`] for a type that the MODULE BEING BUILT sees: one of its own, of its plan, or of any library.
    ///
    /// **A LIBRARY'S GENERIC CODE IS READ WITH THE LIBRARY'S REFERENCES** ([`Self::rebased_on_reference`]), and they have neither the library
    /// nor the module. A chain that began in the module ended there at its first base class.
    fn class_chain_in_the_module(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
    ) -> Vec<ChainLink<'a>> {
        Self::class_chain_among(self.argument_world_references(), owner, type_def, arguments)
    }

    /// [`Self::cross_class_chain`], where a base class of another assembly is looked for among `references`.
    fn class_chain_among(
        references: &[&'a Assembly<'a>],
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
    ) -> Vec<ChainLink<'a>> {
        let mut assembly = owner;
        let mut chain = alloc::vec![ChainLink {
            assembly,
            type_def,
            arguments: arguments.to_vec(),
        }];
        let mut current = type_def.extends();
        let mut in_force: Vec<SigType> = arguments.to_vec();
        for _ in 0..64 {
            if current.row() == 0 {
                break;
            }
            let (base, base_arguments) = match current.table() {
                table::TYPE_DEF => match assembly.type_def(current.row()) {
                    Some(base) => (base, Vec::new()),
                    None => break,
                },
                table::TYPE_REF => {
                    let Some((_, base_owner, base)) =
                        Self::reference_type_among(references, assembly, current)
                    else {
                        break;
                    };
                    assembly = base_owner;
                    (base, Vec::new())
                }
                table::TYPE_SPEC => {
                    let Some(SigType::GenericInst {
                        definition,
                        arguments: spelled,
                    }) = assembly.type_spec_signature(current)
                    else {
                        break;
                    };
                    let mut composed = Vec::new();
                    for argument in &spelled {
                        match crate::generics::substitute_sig(argument, &in_force) {
                            Some(closed) => composed.push(closed),
                            None => return finish(chain),
                        }
                    }
                    let (SigType::Class(token) | SigType::ValueType(token)) = definition.as_ref()
                    else {
                        break;
                    };
                    let resolved = if token.table() == table::TYPE_DEF {
                        assembly.type_def(token.row())
                    } else {
                        match Self::reference_type_among(references, assembly, *token) {
                            Some((_, base_owner, base)) => {
                                assembly = base_owner;
                                Some(base)
                            }
                            None => None,
                        }
                    };
                    match resolved {
                        Some(base) => (base, composed),
                        None => break,
                    }
                }
                _ => break,
            };
            in_force = base_arguments.clone();
            chain.push(ChainLink {
                assembly,
                type_def: base,
                arguments: base_arguments,
            });
            current = base.extends();
        }
        finish(chain)
    }

    /// Type arguments read off a `TypeSpec`, with the instantiation IN FORCE applied to each.
    ///
    /// With no instantiation in force this is the identity, which is what keeps every ordinary
    /// program on exactly the bytes it was on. Under one it turns `` Box`1<!0> `` into
    /// `` Box`1<System.Int32> `` while lowering `Box<int>`'s copy of the body -- the composition
    /// that makes a definition able to talk about itself.
    ///
    /// In a generic METHOD's planned body the method's own parameters (`!!n`) close too, from the
    /// arguments that body was planned at: `Relay<int>` names `` Gate`1<!!0> `` and means
    /// `` Gate`1<System.Int32> ``.
    ///
    /// `None` when an argument does not close: a parameter with no argument in force. A type that
    /// is not closed must not be layout-able, so this refuses rather than passing the parameter
    /// through to be sized as whatever the layout code makes of it.
    fn close_arguments(&self, arguments: Vec<SigType>) -> Option<Vec<SigType>> {
        if self.type_arguments.is_empty() && self.method_arguments.is_empty() {
            return Some(arguments);
        }
        arguments
            .iter()
            .map(|argument| {
                crate::generics::substitute_sig_with(
                    argument,
                    &self.type_arguments,
                    &self.method_arguments,
                )
            })
            .collect()
    }

    /// The canonical SPELLING of a `TypeSpec`, with each side decoded in its own world.
    ///
    /// **THE ONE SPELLER FOR AN INSTANTIATION NAMED BY A ROW, BECAUSE SUBSTITUTING FIRST AND
    /// SPELLING SECOND READS BOTH SIDES THROUGH ONE ASSEMBLY.** A `TypeSpec` in a body lowered from
    /// next door is the OWNER's, while the arguments in force are the CALLER's -- so closing the
    /// spec and then spelling the result asks `self.assembly` to name a token that belongs to the
    /// other world. It answers a wrong name, or (the corlib case, which has no `TypeRef` table at
    /// all) no name, and the caller then refuses a program that is correct.
    ///
    /// `spell_sig_across` is exactly this pair and is byte-for-byte [`crate::generics::spell_sig`]
    /// when the two worlds are the same, so an ordinary one-world build is untouched. The fallback
    /// is for a spec that carries no parameter at all, where there is nothing to substitute. In a
    /// generic method's planned body the method's own parameters are filled as well.
    fn spelled_spec(&self, spec: Token) -> Option<String> {
        let open = self.assembly.type_spec_signature(spec)?;
        crate::generics::spell_sig_across_with_methods(
            self.assembly,
            self.argument_world(),
            &open,
            &self.type_arguments,
            &self.method_arguments,
        )
        .or_else(|| crate::generics::spell_sig(self.assembly, &open))
    }

    /// The first constructed type that `body`, code of this resolver's assembly, names and that the plan stopped before
    /// ([`MonoPlan::stopped_before`](crate::generics::MonoPlan::stopped_before)), by its canonical spelling.
    pub(crate) fn endless_type_in(&self, body: &MethodBodyImage) -> Option<String> {
        body.code.iter().find_map(|instruction| {
            let Operand::Token(token) = instruction.operand else {
                return None;
            };
            let member = match token.table() {
                table::METHOD_SPEC => self.assembly.method_spec_method(token)?,
                _ => token,
            };
            let named = match member.table() {
                table::MEMBER_REF => self.assembly.member_ref(member.row())?.parent(),
                _ => member,
            };
            let name = if named.table() == table::TYPE_SPEC { self.spelled_spec(named)? } else { return None };
            self.mono.stopped_before(&name).then_some(name)
        })
    }

    fn constructed_box_type(&self, spec: Token) -> Option<MirType> {
        if spec.table() != table::TYPE_SPEC {
            return None;
        }
        let sig = self.assembly.type_spec_signature(spec)?;
        let SigType::GenericInst { definition, .. } = &sig else { return None };
        let SigType::ValueType(token) = **definition else { return None };
        // Boxing Nullable<T> produces a boxed T or a null reference (ECMA-335 6th ed III.4.1).
        if is_core_nullable_definition(self.assembly, token, self.references()) {
            return None;
        }
        instantiated_value_type_slot_across(
            &sig, self.assembly, self.argument_assembly,
            self.argument_world_references(), &TargetLayout::ilp32(),
        )
    }

    fn constructed_box_layout(&self, spec: Token) -> Option<ReferenceLayout> {
        let MirType::ValueType { handle, size, refs, .. } = self.constructed_box_type(spec)? else {
            return None;
        };
        Some(ReferenceLayout { handle, size, reference_offsets: refs.offsets().collect() })
    }

    /// The layout of a closed VALUE-type instantiation as an array stores it: its handle, its size and
    /// its reference offsets. They come from [`instantiated_value_type_slot_across`], the function an
    /// array's stride ([`Self::slot_type`]) and a box's payload ([`Self::constructed_box_type`]) are
    /// both read from, so an element descriptor laid from this agrees with both. A `Nullable<T>` is
    /// included: an array stores it as itself, even though a box of one is not one.
    fn element_value_layout(&self, spec: Token) -> Option<ReferenceLayout> {
        if spec.table() != table::TYPE_SPEC {
            return None;
        }
        let sig = self.assembly.type_spec_signature(spec)?;
        let MirType::ValueType { handle, size, refs, .. } = instantiated_value_type_slot_across(
            &sig,
            self.assembly,
            self.argument_assembly,
            self.argument_world_references(),
            &TargetLayout::ilp32(),
        )?
        else {
            return None;
        };
        Some(ReferenceLayout { handle, size, reference_offsets: refs.offsets().collect() })
    }

    /// Every closed VALUE-type instantiation this module spells as a `TypeSpec` row, with that row: the
    /// elements an array of a generic struct can name, so [`Self::instantiation_descriptors`] can lay a
    /// descriptor for each.
    ///
    /// Read from the rows rather than from the plan, because the plan carries an instantiation only for
    /// the bodies it emits, and a generic struct that declares no method of its own (`Pair<T>`, holding
    /// two fields) has none. The name is the plan's spelling of the same row.
    fn value_instantiations(&self) -> Vec<(String, Token)> {
        let mut types: Vec<(String, Token)> = Vec::new();
        for row in 1..=self.assembly.tables().row_count(table::TYPE_SPEC) {
            let spec = Token::new(table::TYPE_SPEC, row);
            let Some(signature) = self.assembly.type_spec_signature(spec) else {
                continue;
            };
            if !crate::generics::is_value_type_instantiation(&signature) {
                continue;
            }
            let Ok(argument) = crate::generics::sig_to_type_arg(self.assembly, &signature) else {
                continue;
            };
            if !argument.is_closed() {
                continue;
            }
            let name = argument.name();
            if !types.iter().any(|(other, _)| *other == name) {
                types.push((name, spec));
            }
        }
        types
    }

    /// The handles of the descriptors [`Self::instantiation_descriptors`] lists for an array's element
    /// edge alone: the closed generic structs this module spells but neither boxes nor names as a type
    /// literal in a row of its own. Generic code can still box one, through its type parameter.
    ///
    /// A build that walks reachability seeds their dispatch tables only where it lowers an array that
    /// names one, or a box of one in generic code, so a program that spells `int?` or `KeyValuePair<K, V>`
    /// and has neither carries none of their methods it does not call.
    #[must_use]
    pub fn element_only_instantiations(&self) -> Vec<TypeHandle> {
        let mut named: Vec<String> = self
            .required_instantiations()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        named.extend(self.type_literals.iter().filter_map(|&spec| self.literal_instantiation(spec)));
        let element_only: Vec<TypeHandle> = self
            .value_instantiations()
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| !named.contains(name))
            .map(|name| crate::generics::instantiation_handle(&name))
            .collect();
        self.instantiation_descriptors()
            .into_iter()
            .map(|meta| meta.handle)
            .filter(|handle| element_only.contains(handle))
            .collect()
    }

    /// The array descriptor's element KIND for an element a signature spells: [`ELEMENT_KIND_NULLABLE`]
    /// for the class library's `Nullable<T>`, and [`sig_element_kind`]'s answer for every other.
    fn signature_element_kind(&self, element: &SigType) -> u32 {
        if let SigType::GenericInst { definition, .. } = element
            && let SigType::ValueType(token) = **definition
            && is_core_nullable_definition(self.assembly, token, self.references())
        {
            return ELEMENT_KIND_NULLABLE;
        }
        sig_element_kind(element)
    }

    /// The element of an array whose element is `closed`, a closed VALUE-type instantiation, named by
    /// the handle its stride is read with: the same handle [`Self::element_value_layout`] lays its
    /// descriptor under, so the array's `element_desc@16` names a descriptor whose payload size is the
    /// stride and whose reference offsets are each element's.
    ///
    /// Only for a resolver over the assembly whose tokens `closed` carries. A body read out of another
    /// assembly asks it through a resolver over the caller's world, for a type parameter closed over
    /// a generic struct the caller wrote, and marks the handles it answers (see
    /// [`CallResolver::array_element`]).
    fn value_instantiation_element(&self, closed: &SigType) -> Option<ArrayElement> {
        let MirType::ValueType { handle, size, .. } = self.slot_type(closed)? else {
            return None;
        };
        Some(ArrayElement {
            component: None,
            handle: lamella_ir::array_handle(handle),
            element: Some(handle),
            element_size: size,
            element_kind: self.signature_element_kind(closed),
            element_cast_class: ARRAY_CAST_CLASS_NONE,
        })
    }

    /// For the class library's `Nullable<T>` instantiation that `spec` names, the handle of the
    /// descriptor a box of its value carries, `T`'s, which the instantiation's own descriptor names
    /// (see [`TypeMeta::pointee`]); `None` for any other type.
    ///
    /// `Array.GetValue` and `Array.SetValue` read an element's type from the array at run time, and
    /// find the value from the two payload sizes: the flag at offset 0, and the value at the
    /// `Nullable<T>`'s size less `T`'s. So a `Nullable<T>` whose layout puts its flag or its value
    /// anywhere else names nothing, and those readers refuse its elements, as they do where no `T`
    /// can be boxed at all.
    fn nullable_value_box(&self, spec: Token, size: u32) -> Option<TypeHandle> {
        if spec.table() != table::TYPE_SPEC {
            return None;
        }
        let closed = self.assembly.type_spec_signature(spec)?;
        let SigType::GenericInst { definition, arguments } = &closed else {
            return None;
        };
        let SigType::ValueType(definition) = **definition else {
            return None;
        };
        if !is_core_nullable_definition(self.assembly, definition, self.references()) {
            return None;
        }
        let [value] = arguments.as_slice() else {
            return None;
        };
        let layout = self.nullable_storage(&closed, definition, value)?;
        (layout.has_value == 0 && layout.value.checked_add(layout.boxed.size) == Some(size))
            .then_some(layout.boxed.handle)
    }

    fn nullable_storage(&self, closed: &SigType, definition: Token, value: &SigType) -> Option<NullableLayout> {
        let (ordinal, corelib, nullable) = self.type_home(self.assembly, definition)?;
        if !corelib.is_core_library() {
            return None;
        }
        let target = TargetLayout::ilp32();
        let layout = value_layout_across(closed, self.assembly, None, self.references(), &target)?;
        let (has_value, value_offset) = nullable_offsets(nullable, &layout)?;
        let boxed = if let SigType::ValueType(token) = value {
            let layout = value_type_layout_across(self.assembly, None, *token, self.references(), &target)?;
            ReferenceLayout {
                handle: self.qualified_type_handle(*token), size: layout.size,
                reference_offsets: layout.reference_offsets,
            }
        } else {
            let (namespace, name) = primitive_sig_name(value)?;
            let size = match value {
                SigType::IntPtr | SigType::UIntPtr => target.pointer_size,
                _ => primitive_value_size(namespace, name)?,
            };
            let token = corelib.find_type(namespace, name)?.token();
            let handle = ordinal.map_or(TypeHandle(token.0), |n| reference_handle(n, token.0));
            ReferenceLayout { handle, size, reference_offsets: Vec::new() }
        };
        Some(NullableLayout {
            slot: self.slot_type(closed)?, has_value, value: value_offset, boxed,
        })
    }

    /// A `TypeSpec`'s signature with the current type and method arguments substituted.
    /// Both parameter lists are independently in scope in a generic method's body
    /// (ECMA-335 4th ed II.9.3). Identity arguments retain named types instead of their layout forms.
    fn closed_spec_signature(&self, spec: Token) -> Option<SigType> {
        let signature = self.assembly.type_spec_signature(spec)?;
        if self.type_arguments.is_empty() && self.method_arguments.is_empty() {
            return Some(signature);
        }
        crate::generics::substitute_sig_with(&signature, &self.type_arguments, &self.method_arguments)
    }

    /// The canonical spelling of the instantiation a `TypeSpec` cast target names, closed over the
    /// arguments in force, or `None` when a type it names cannot be named.
    ///
    /// In a body read out of another assembly, the target's own definition is the owner's while its
    /// arguments are the caller's (`List<T>` and `IComparable<T>` in the class library's bodies, at
    /// `T = int?` written by a program), so each side is spelled in its own world, as
    /// [`Self::closed_instantiation_name`] spells one. A body of one assembly spells the closed
    /// signature in that assembly, as it always has.
    fn closed_target_spelling(&self, target: Token) -> Option<String> {
        match self.argument_assembly {
            None => crate::generics::spell_sig(self.assembly, &self.closed_spec_signature(target)?),
            Some(argument_world) => crate::generics::spell_sig_across_with_methods(
                self.assembly,
                argument_world,
                &self.assembly.type_spec_signature(target)?,
                &self.type_arguments,
                &self.method_arguments,
            ),
        }
    }

    /// [`Self::cast_subtype_handles`]'s CONSTRUCTED-TARGET arm: every handle a `castclass` or
    /// `isinst` against `` B`1[System.Int32] `` must accept.
    ///
    /// **AN INSTANTIATION IS ITS OWN TYPE AND THE SET IS KEYED BY ITS SPELLING, NOT BY A NAME.**
    /// `` B`1[System.Int32] `` and `` B`1[System.String] `` share a definition and are two different
    /// types: a `D : B<int>` must be accepted by the first and REFUSED by the second, which a
    /// name-keyed comparison cannot express at all. Every spelling here comes from
    /// [`crate::generics::spell_sig`] -- the same speller [`assembly_base_chain_under`] uses for the
    /// `through` it records -- so the two sides match by construction rather than by agreement.
    ///
    /// Three populations answer, and each needs the one below it to be non-vacuous:
    ///
    /// 1. The instantiation itself, when the plan carries its descriptor. A nested enum
    ///    gets its descriptor from the boxed value type even when it has no methods to plan.
    ///    For a class outside the plan there is no descriptor to match, as in [`Self::base_edge`].
    /// 2. ORDINARY types whose `extends` chain REACHES it. `class D : B<int>` and, through composed
    ///    arguments, `class Deep : Mid<int>` where `` Mid`1<T> : B`1<!0> ``.
    /// 3. PLANNED INSTANTIATIONS whose chain reaches it -- `` D`1[System.Int32] `` for a
    ///    `class D<U> : B<U>`, whose base closes only under ITS OWN arguments. Seeding the walk with
    ///    them is the whole difference, and without this population `o is B<int>` is false for a
    ///    `new D<int>()`, which is the commonest shape a real collection takes.
    ///
    /// The chain walk is [`Self::chain_reaches_instantiation`], which a catch clause asks too, so both take
    /// the same classes, those of a library among them.
    fn constructed_cast_subtype_handles(&self, target: Token) -> Vec<TypeHandle> {
        let Some(spelled) = self.closed_target_spelling(target) else {
            return Vec::new();
        };
        // An enum cannot have subtypes. Its box carries the full construction,
        // including the arguments of the type that encloses the enum.
        if self.constructed_enum_target(target) {
            return alloc::vec![crate::generics::instantiation_handle(&spelled)];
        }
        let mut handles: Vec<TypeHandle> = Vec::new();
        if self.mono.instantiations().iter().any(|(carried, _)| *carried == spelled) {
            handles.push(crate::generics::instantiation_handle(&spelled));
        }
        for type_def in self.assembly.type_defs() {
            if self.chain_reaches_instantiation(self.assembly, type_def, &[], &spelled) {
                let handle = TypeHandle(type_def.token().0);
                if !handles.contains(&handle) {
                    handles.push(handle);
                }
            }
        }
        for name in self.planned_below(&spelled) {
            let handle = crate::generics::instantiation_handle(name);
            if !handles.contains(&handle) {
                handles.push(handle);
            }
        }
        handles
    }

    fn constructed_enum_target(&self, target: Token) -> bool {
        // For "is T" the caller wrote the enum definition token. For
        // "is Host<T>.Code" the body itself supplied that token.
        let (signature, world, refs) = match self.closed_type_parameter(target) {
            Some(arg) => (Some(arg), self.argument_world(), self.argument_world_references()),
            None => (self.assembly.type_spec_signature(target), self.assembly, self.references()),
        };
        let Some(SigType::GenericInst { definition, .. }) = signature else { return false };
        let SigType::ValueType(token) = *definition else { return false };
        resolve_value_type_def(world, token, refs)
            .is_some_and(|(owner, def)| extends_system_enum(owner, &def))
    }

    /// Every ordinary class of the assemblies that this build sees besides its own, with the assembly that declares
    /// it: the references, and the program too where a body of a library is read. An open generic class is none:
    /// its objects are of its instantiations.
    fn library_classes(&self) -> impl Iterator<Item = (&'a Assembly<'a>, TypeDef<'a>)> + '_ {
        let program = self.reference_owner.as_ref().map(|_| self.argument_world());
        self.argument_world_references().iter().copied().chain(program).flat_map(|library| {
            let generic = library.type_parameter_names();
            library
                .type_defs()
                .filter(move |type_def| !type_def.is_interface() && !generic.contains_key(&type_def.token().row()))
                .map(move |type_def| (library, type_def))
        })
    }

    /// Whether an object can be of a class below the constructed type `target` that neither this assembly nor
    /// its plan has: an ordinary class of a library, a constructed type that only a library names, or, for a
    /// library's own code, a class of any assembly that is linked with the library later.
    fn another_assembly_may_extend(&self, target: Token) -> bool {
        let Some((owner, definition, _)) = self.instantiated_parent(target) else {
            return false;
        };
        if definition.is_sealed() {
            return false;
        }
        if self.linked_library {
            return true;
        }
        let Some(name) = owner.type_token_full_name(definition.token()) else {
            return false;
        };
        let program = self.reference_owner.as_ref().map(|_| self.argument_world());
        self.argument_world_references().iter().copied().chain(program).any(|library| {
            library.type_defs().any(|type_def| {
                let base = type_def.extends();
                base.table() == table::TYPE_SPEC
                    && generic_base_definition(library, base)
                        .and_then(|definition| library.type_token_full_name(definition))
                        .as_ref()
                        == Some(&name)
            })
        })
    }

    /// The tag of the matcher that a library's own object asks for a `catch` clause naming `token`
    /// ([`crate::cil::DispatchMatch`]'s `Matcher`): the clause's class, where a later build can have a type below it
    /// ([`has_types_below_elsewhere`]), or a constructed type over a definition that is not sealed. `None` for any other class.
    ///
    /// **ONE ANSWER FOR TWO OBJECTS.** The library's object calls a matcher for each clause this names, and the
    /// program's object lays one for each clause this names in a library's code (`append_catch_matchers`); a
    /// clause that only one of them counted would fail the link by its symbol's name.
    pub(crate) fn clause_matcher_tag(&self, token: Token) -> Option<u32> {
        let target = self.type_token_of(token)?;
        if target.table() == table::TYPE_SPEC {
            let (_, definition, _) = self.instantiated_parent(target)?;
            return if definition.is_sealed() { None } else { self.instantiation_exception_tag(target) };
        }
        let (_, owner, definition) = self.type_home(self.assembly, target)?;
        let tag = self.assembly.exception_tag(target);
        (tag != 0 && has_types_below_elsewhere(owner, definition)).then_some(tag)
    }

    /// The tag of the matcher that a clause of the PROGRAM's own code calls in place of comparing its list in the
    /// method: the clause's class, named by a `TypeDef` or a `TypeRef`, when the list of tags it would compare is
    /// longer than [`PROGRAM_CLAUSE_INLINE_TAGS`]. The list is the clause's whole one ([`CallResolver::subtype_tags`]),
    /// which a program's build can make because it sees every assembly of the image, and the matcher compares exactly
    /// it. For a long list the call and the one matcher that every clause for the class shares cost an image less
    /// than the compares; a short list keeps its compares, since a function of its own costs an image more than they do.
    ///
    /// **ONE ANSWER FOR TWO PLACES.** The program's clause calls a matcher for each class this names, and the
    /// program's object lays one for each class this names in the program's own code (`append_catch_matchers`). It
    /// reads only the clause's class and that list, so both places get the same answer.
    pub(crate) fn program_clause_matcher_tag(&self, token: Token) -> Option<u32> {
        let target = self.type_token_of(token)?;
        if !matches!(target.table(), table::TYPE_DEF | table::TYPE_REF) {
            return None;
        }
        let operand = Operand::Token(token);
        if self.is_catch_all_type(&operand) || self.subtype_tags(&operand).len() <= PROGRAM_CLAUSE_INLINE_TAGS {
            return None;
        }
        let tag = self.assembly.exception_tag(target);
        (tag != 0).then_some(tag)
    }

    /// What the program's matcher for a library's clause compares, asked of the PROGRAM's resolver: `token` is the
    /// clause's class in the library's metadata, read through `view`, the library rebased on this program. The
    /// class's own tag, then the tag of each class of the program and of every library whose base classes pass
    /// through it; for a constructed class, through that instantiation. The library's own view cannot answer it:
    /// it reads the program's classes against the library's references, which do not hold the library itself.
    pub(crate) fn matcher_tags(&self, view: &MetadataResolver<'a>, token: Token) -> Vec<u32> {
        let Some(target) = view.type_token_of(token) else {
            return Vec::new();
        };
        if target.table() == table::TYPE_SPEC {
            let (Some(tag), Some(spelling)) = (view.instantiation_exception_tag(target), view.spelled_spec(target)) else {
                return Vec::new();
            };
            return self.matching_tags(tag, CatchClass::Constructed(spelling));
        }
        let Some((_, owner, definition)) = view.type_home(view.assembly, target) else {
            return Vec::new();
        };
        self.matching_tags(view.assembly.exception_tag(target), CatchClass::Named(owner, definition))
    }

    /// A library matcher and a specialized catch both see the complete program.
    /// The latter can be inside a library body with a shorter reference list.
    fn matching_tags(&self, tag: u32, class: CatchClass<'a>) -> Vec<u32> {
        let mut tags = Vec::new();
        let take = |tags: &mut Vec<u32>, tag: u32| {
            if tag != 0 && !tags.contains(&tag) {
                tags.push(tag);
            }
        };
        let own = self.assembly.type_defs().map(|type_def| (self.assembly, type_def));
        take(&mut tags, tag);
        let (owner, definition) = match class {
            CatchClass::Named(owner, definition) => (owner, definition),
            CatchClass::Constructed(spelling) => {
                for (assembly, type_def) in own.chain(self.library_classes()) {
                    if self.chain_reaches_instantiation(assembly, type_def, &[], &spelling) {
                        take(&mut tags, assembly.exception_tag(type_def.token()));
                    }
                }
                for name in self.planned_below(&spelling) {
                    take(&mut tags, exception_tag_for_name("", name));
                }
                for tag in self.library_exception_tags(Some(&spelling), None) {
                    take(&mut tags, tag);
                }
                return tags;
            }
        };
        for (assembly, type_def) in own.chain(self.library_classes()) {
            let below = self.class_chain_in_the_module(assembly, type_def, &[]).split_last().is_some_and(|(_, bases)| {
                bases.iter().any(|link| core::ptr::eq(link.assembly, owner) && link.type_def.token() == definition.token())
            });
            if below {
                take(&mut tags, assembly.exception_tag(type_def.token()));
            }
        }
        for name in self.planned_below_class(owner, definition) {
            take(&mut tags, exception_tag_for_name("", name));
        }
        for tag in self.library_exception_tags(None, Some((owner, definition.token().row()))) {
            take(&mut tags, tag);
        }
        tags
    }

    /// Include referenced subclasses and faults that instructions can raise
    /// even if the method never names the exception type.
    fn with_fault_tags(assembly: &Assembly<'_>, catch_token: Token, mut tags: Vec<u32>) -> Vec<u32> {
        let Some(catch_name) = assembly.type_token_name(catch_token) else { return tags };
        // The compiler stores the thrown type first in each ExceptionBaseChain.
        let catch_tag = assembly.exception_tag(catch_token);
        for type_ref in assembly.type_refs() {
            let Some(chain) = assembly.exception_base_chain(type_ref.token()) else {
                continue;
            };
            if chain.contains(&catch_tag) {
                if let Some(&leaf) = chain.first() {
                    if leaf != 0 && !tags.contains(&leaf) {
                        tags.push(leaf);
                    }
                }
            }
        }
        // An instruction can raise an exception whose type has no metadata reference.
        // A catch for a base class must still accept it (ECMA-335 6th ed I.12.4.2).
        if catch_name.namespace == "System" {
            let mut include = |tag| {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            };
            if matches!(catch_name.name, "OutOfMemoryException" | "SystemException") {
                include(InlineCheck::OutOfMemory.tag());
                include(crate::cil::ARRAY_DIMENSION_TAG);
            }
            if catch_name.name == "SystemException" {
                include(InlineCheck::IndexOutOfRange.tag());
                include(InlineCheck::NullReference.tag());
                include(exception_tag_for_name("System", "InvalidCastException"));
                include(exception_tag_for_name("System", "ArgumentException"));
                include(exception_tag_for_name("System", "ArrayTypeMismatchException"));
            }
            if matches!(catch_name.name, "ArithmeticException" | "SystemException") {
                include(InlineCheck::DivideByZero.tag());
                include(InlineCheck::Overflow.tag());
            }
        }
        tags
    }

    /// A catch on !n or !!n gets its class from the caller. An open parameter
    /// or an unresolved class must leave the clause unmatchable.
    fn catch_argument(&self, argument: &SigType) -> Option<(Token, CatchClass<'a>)> {
        let caller = self.argument_world();
        let refs = self.argument_world_references();
        let definition = match argument {
            SigType::GenericInst { definition, .. } => definition.as_ref(),
            _ => argument,
        };
        let SigType::Class(token) = *definition else { return None };
        let (owner, class) = resolve_generic_definition(caller, token, refs)?;
        if token.table() == table::TYPE_REF
            && let Some(scope) = declaring_scope(caller, token, refs)
            && owner.assembly_name() != Some(scope)
            && !(owner.is_core_library() && (has_core_type_scope(caller, token, refs) || framework_contract(caller, scope)))
        {
            return None;
        }
        if !is_below_exception(refs, owner, class) {
            return None;
        }
        // A separately compiled library cannot enumerate classes introduced
        // by a future caller. Its metadata has no shared matcher for !n or !!n.
        if self.linked_library && has_types_below_elsewhere(owner, class) {
            return None;
        }
        let target = match argument {
            SigType::GenericInst { .. } => CatchClass::Constructed(crate::generics::spell_sig(caller, argument)?),
            _ => CatchClass::Named(owner, class),
        };
        Some((token, target))
    }

    /// What a TYPE OPERAND denotes once this resolver's instantiation is applied, for the ONE operand
    /// shape whose meaning changes under one: a `TypeSpec`. `None` for every other token and for a
    /// body with no instantiation in force, which leaves each caller on the path it was already on.
    ///
    /// **ANSWERED ONCE, HERE, RATHER THAN AT EACH OF THE THREE CALL SITES.**
    /// [`CallResolver::array_element`], [`CallResolver::type_operand_mir`] and
    /// [`CallResolver::boxed_value_type`] each ask a different question about the same operand, and
    /// each starts from [`Assembly::type_token_name`] -- which a `TypeSpec` has none of, so each
    /// would otherwise fall past every arm to a default: four bytes and OPAQUE, `ObjectRef`, and a
    /// layout miss respectively. They consult this before their own name-based matches.
    ///
    /// **THE LAYOUT LIST, through [`Self::apply_instantiation`], and not the identity one**, because
    /// every consumer of this sizes a slot or types a value and none of them spells a name -- an ENUM
    /// argument is its underlying integer here and emphatically not `System.Int32`.
    fn closed_operand_sig(&self, token: Token) -> Option<SigType> {
        if token.table() != table::TYPE_SPEC {
            return None;
        }
        if self.layout_arguments.is_empty() && self.method_arguments.is_empty() {
            return None;
        }
        let signature = self.assembly.type_spec_signature(token)?;
        let closed = self.apply_instantiation(&signature)?;
        (closed != signature).then_some(closed)
    }

    /// A TYPE-PARAMETER operand -- a `TypeSpec` whose whole signature is `!n` or `!!n` -- closed over
    /// the instantiation in force, in its IDENTITY reading. `None` for every other operand, and for a
    /// parameter with no argument in force.
    ///
    /// **IDENTITY, BECAUSE A CAST ASKS WHICH TYPE THIS IS.** An enum argument must stay the enum here:
    /// the layout reading would make it its underlying integer, and a cast to it would then accept
    /// every boxed `int`.
    fn closed_type_parameter(&self, token: Token) -> Option<SigType> {
        if token.table() != table::TYPE_SPEC {
            return None;
        }
        let signature = self.assembly.type_spec_signature(token)?;
        if !matches!(signature, SigType::Var(_) | SigType::MVar(_)) {
            return None;
        }
        crate::generics::substitute_sig_with(&signature, &self.type_arguments, &self.method_arguments)
    }

    /// Decide whether the declared type T implements I<T>. A type parameter
    /// names a type in the caller's assembly. Each InterfaceImpl row names
    /// types in the assembly that declares the row (ECMA-335 II.22.23).
    fn implements_self_interface(&self, target: Token, source: Token) -> Option<bool> {
        let parameter = self.assembly.type_spec_signature(source)?;
        let SigType::GenericInst { arguments, .. } = self.assembly.type_spec_signature(target)? else {
            return None;
        };
        if arguments.as_slice() != [parameter] {
            return None;
        }
        let (owner, interface, _) = self.instantiated_parent(target)?;
        if !interface.is_interface() {
            return None;
        }
        let refs = self.argument_world_references();
        let definition = |assembly: &'a Assembly<'a>, sig: &SigType| match sig {
            SigType::Class(token) | SigType::ValueType(token) => resolve_value_type_def(assembly, *token, refs),
            _ => {
                let (namespace, name) = row_free_element_name(sig)?;
                let core = if assembly.is_core_library() {
                    assembly
                } else {
                    *refs.iter().find(|a| a.is_core_library())?
                };
                Some((core, core.find_type(namespace, name)?))
            }
        };
        let source_type = self.closed_type_parameter(source)?;
        let (home, ty) = match &source_type {
            SigType::GenericInst { definition: root, .. } => definition(self.argument_world(), root)?,
            SigType::SzArray(_) | SigType::Array { .. } => {
                let core = if self.argument_world().is_core_library() {
                    self.argument_world()
                } else {
                    *refs.iter().find(|a| a.is_core_library())?
                };
                (core, core.find_type("System", "Array")?)
            }
            other => definition(self.argument_world(), other)?,
        };
        let mut pending = alloc::vec![(home, ty)];
        // The base declaration covers every rank. Vectors also provide
        // constructed collection interfaces (ECMA-335 6th ed I.8.9.1).
        if matches!(source_type, SigType::SzArray(_)) {
            for &(name, _) in crate::generics::vectors::INTERFACES {
                let (namespace, name) = name.rsplit_once('.')?;
                pending.push((home, home.find_type(namespace, name)?));
            }
        }
        let constructed = matches!(source_type, SigType::GenericInst { .. } | SigType::SzArray(_) | SigType::Array { .. });
        let mut seen = Vec::new();
        let mut answer = Some(false);
        while let Some((assembly, current)) = pending.pop() {
            let row = (assembly, current.token().row());
            // Substitution changes the arguments of base types and interfaces,
            // preserving their definitions (ECMA-335 6th ed I.8.7). For a
            // constructed source this walk can prove absence only. Reaching
            // the definition still requires comparing the closed arguments.
            if constructed && same_row(row, (owner, interface.token().row())) {
                return None;
            }
            if seen.iter().any(|&other| same_row(row, other)) {
                continue;
            }
            seen.push(row);
            let base = current.extends();
            for token in current.interfaces().chain((base.row() != 0).then_some(base)) {
                if token.table() != table::TYPE_SPEC {
                    pending.push(resolve_value_type_def(assembly, token, refs)?);
                    continue;
                }
                let (generic, instance) = resolve_value_type_def(
                    assembly, generic_base_definition(assembly, token)?, refs,
                )?;
                if constructed {
                    pending.push((generic, instance));
                    continue;
                }
                // An exact match proves membership. A different constructed
                // base or interface can still imply it by inheritance or
                // variance, so do not infer a negative result in that case.
                answer = None;
                if same_row((generic, instance.token().row()), (owner, interface.token().row()))
                    && let SigType::GenericInst { arguments, .. } = assembly.type_spec_signature(token)?
                    && let [argument] = arguments.as_slice()
                    && let Some((actual, arg)) = definition(assembly, argument)
                    && same_row((actual, arg.token().row()), (home, ty.token().row()))
                {
                    return Some(true);
                }
            }
        }
        answer
    }

    /// The caller supplied the argument. Resolve its row there and preserve
    /// that identity if the generic body belongs to another assembly.
    fn argument_type_handle(&self, argument: &SigType) -> Option<TypeHandle> {
        let caller = self.argument_world();
        let refs = self.argument_world_references();
        let handle = match argument {
            SigType::Class(token) | SigType::ValueType(token) => match token.table() {
                table::TYPE_DEF => TypeHandle(caller.type_def(token.row())?.token().0),
                table::TYPE_REF => {
                    let (ordinal, def) = caller.referenced_type(*token, refs)?;
                    reference_handle(ordinal, def.token().0)
                }
                _ => return None,
            },
            _ => {
                // Primitive signatures, string and object have no metadata row.
                let (namespace, name) = row_free_element_name(argument)?;
                if caller.is_core_library() {
                    TypeHandle(caller.find_type(namespace, name)?.token().0)
                } else {
                    let (ordinal, core) = refs.iter().enumerate().find(|(_, a)| a.is_core_library())?;
                    reference_handle(ordinal, core.find_type(namespace, name)?.token().0)
                }
            }
        };
        Some(if self.argument_assembly.is_some() {
            TypeHandle(handle.0 | ARGUMENT_WORLD_BIT)
        } else {
            handle
        })
    }

    /// The descriptor a `box` of the `System` primitive `namespace.name` writes: this assembly's own
    /// definition when it declares one (the corlib), else the owning reference's.
    ///
    /// ONE ANSWER FOR BOTH SIDES OF A BOX. A `box !0` closed to `int` and an `unbox.any !0` closed to
    /// `int` must name the descriptor a plain `box int` names, or a value boxed on one side is
    /// refused on the other.
    fn primitive_box_handle(&self, namespace: &str, name: &str) -> Option<TypeHandle> {
        self.assembly
            .find_type(namespace, name)
            .map(|type_def| TypeHandle(type_def.token().0))
            .or_else(|| {
                self.find_reference_type(namespace, name)
                    .map(|(ordinal, _, type_def)| reference_handle(ordinal, type_def.token().0))
            })
    }

    /// [`CallResolver::unbox_accepted_handles`] for a closed type parameter, or `None` where it
    /// cannot be answered from here (a named argument written in another assembly).
    fn unbox_accepted_closed(&self, closed: &SigType) -> Option<Vec<TypeHandle>> {
        if let SigType::ValueType(named) = closed {
            return self
                .argument_assembly
                .is_none()
                .then(|| self.unbox_accepted_handles(&Operand::Token(*named)));
        }
        let (namespace, name) = primitive_sig_name(closed)?;
        let form = sig_element_byte(&primitive_sig_type(namespace, name)?);
        let mut handles = alloc::vec![self.primitive_box_handle(namespace, name)?];
        for candidate in &self.box_target_tokens {
            if unbox_normal_form(self.assembly, *candidate, self.references()) == Some(form) {
                handles.push(self.qualified_type_handle(*candidate));
            }
        }
        handles.extend(
            self.resolved_box_targets
                .iter()
                .filter(|candidate| candidate.normal_form == form)
                .map(|candidate| candidate.handle),
        );
        handles.sort_unstable_by_key(|h| h.0);
        handles.dedup_by_key(|h| h.0);
        Some(handles)
    }

    /// The element of `new T[n]` where the operand is a `TypeSpec` and an instantiation is in force:
    /// the closed ARGUMENT's identity, size and kind. `None` leaves [`CallResolver::array_element`]
    /// on the path it was already on, which is what keeps every ordinary program on exactly the bytes
    /// it was on.
    ///
    /// **A CLOSED FORM THAT NAMES NO ROW IS THE WHOLE BCL CASE.** A primitive, `String` or `Object` is
    /// spelled by a byte in the signature encoding and carries no token from anywhere, so naming it is
    /// a lookup and not a rebase -- `List<int>`, `List<string>` and `List<object>` are exactly this.
    ///
    /// **A NAMED ARGUMENT -- a class or struct the CALLER declares -- IS ALSO TAKEN, THROUGH THE
    /// ARGUMENT WORLD.** Its token belongs to the caller while this resolver reads the owner, which
    /// is the problem [`marked_handle_token`] and [`value_type_layout_across`] solve for the same
    /// operand in [`mir_type_across`]; sharing that pair is what stops the array's stride and the
    /// element's MIR type being decided by two different rules. Three of this function's four
    /// outputs were wrong for such an argument while only the identity refused: a struct strode by
    /// `unwrap_or(4)` where the signature beside it said eight, and a class element was described
    /// OPAQUE, which tells a mark-compact collector not to scan an array full of live references.
    ///
    /// **AN ELEMENT THAT IS ITSELF A REFERENCE AND THAT NO ROW NAMES IS TAKEN AS ONE** -- an array or
    /// a class instantiation, `List<byte[]>` and `List<List<int>>`. It is one traced word under the
    /// descriptor every array of references carries when nothing names its element.
    ///
    /// **A VALUE-type instantiation still declines** for want of a layout this tier does not compute. A
    /// spec the instantiation does not reach is left alone: `new int[][]` and `new Box<int>[n]` are
    /// spelled closed already, and keep the path code that is not generic takes.
    ///
    /// The identity is resolved OWN-ASSEMBLY FIRST, exactly as [`resolve_value_type_def`] resolves a
    /// value type, and for the same reason: a body lowered out of the corlib is read against the
    /// corlib itself with NO references attached ([`Self::rebased_on_reference`] keeps only the
    /// ordinals BELOW its own), so `System.Int32` is a `TypeDef` there and a reference lookup would
    /// miss it. The own-assembly handle it yields is then rebased by `build::rebase_identities` like
    /// any other, which is what makes this array's descriptor the SAME one a program-side
    /// `new int[n]` names rather than a second copy of it.
    fn substituted_array_element(&self, spec: Token) -> Option<ArrayElement> {
        let closed = self.closed_operand_sig(spec)?;
        if let Some((namespace, name)) = row_free_element_name(&closed) {
            return Some(self.array_of_a_row_free_type(namespace, name));
        }
        match &closed {
            SigType::Class(token) => {
                let element = self.argument_element_handle(match self.argument_assembly {
                    Some(_) => in_argument_world(*token),
                    None => *token,
                });
                Some(ArrayElement {
                    component: None,
                    handle: argument_world_array_handle(element),
                    element: Some(element),
                    element_size: 4,
                    element_kind: ELEMENT_KIND_REFERENCE,
                    element_cast_class: interface_tag_of_token(
                        self.argument_world(),
                        self.argument_world_references(),
                        argument_world_token(*token).unwrap_or(*token),
                        None,
                    )
                    .unwrap_or(ARRAY_CAST_CLASS_NONE),
                })
            }
            SigType::ValueType(token) => {
                let layout = value_type_layout_across(
                    self.assembly,
                    self.argument_assembly,
                    *token,
                    self.argument_world_references(),
                    &TargetLayout::ilp32(),
                )?;
                let element = self.argument_element_handle(*token);
                Some(ArrayElement {
                    component: None,
                    handle: argument_world_array_handle(element),
                    element: Some(element),
                    element_size: layout.size,
                    element_kind: ELEMENT_KIND_OPAQUE,
                    element_cast_class: array_element_cast_class(
                        self.assembly,
                        *token,
                        self.references(),
                    )
                    .map_or(ARRAY_CAST_CLASS_NONE, u32::from),
                })
            }
            _ => None,
        }
    }

    /// The element handle `new T[n]` names at a type argument written as `token`: the assembly that owns
    /// the type, as [`Self::array_element`] answers for a plain `new Exception[n]`, so both make the one
    /// array type. An argument is read where it was written, which in a body lowered out of another
    /// assembly is not the assembly being read, and there the handle stays marked for
    /// `build::rebase_identities`. An unmarked token in such a body is the owner's own row, which that
    /// pass respells.
    ///
    /// Left unqualified, a class or struct the caller reaches by `TypeRef` names a descriptor of its own,
    /// on no value's chain and with no size: `List<Exception>` refuses an `Exception`, and `GetValue` on
    /// `new T[1]` at `T = TimeSpan` cannot box.
    fn argument_element_handle(&self, token: Token) -> TypeHandle {
        let rebased = self.argument_assembly.is_some();
        let written = argument_world_token(token);
        if rebased && written.is_none() {
            return TypeHandle(token.0);
        }
        let owned = qualified_handle_across(
            self.argument_world(),
            written.unwrap_or(token),
            self.argument_world_references(),
        );
        if rebased {
            TypeHandle(in_argument_world(Token(owned.0)).0)
        } else {
            owned
        }
    }

    /// The box of a value type a type argument names, `named` as the instantiation in force spells it:
    /// laid out where the argument was written, and carrying the descriptor that a `box` of the type in
    /// that assembly names, by [`Self::argument_element_handle`]'s rule.
    ///
    /// **THE IDENTITY READING, BECAUSE A BOX IS AN IDENTITY.** An enum's one instance field is of its
    /// underlying integer type, and boxing it keeps the enum's own type (ECMA-335 4th ed, II.14.3). The
    /// layout reading makes an enum argument that integer, and a box of that is a boxed `Int32`: its
    /// `ToString` prints the number where `Enum.ToString` names a declared constant. Its `Equals`
    /// accepts any boxed `int` of the same value where `Enum.Equals` asks for the same enumeration type
    /// (ECMA-335 4th ed IV.7.1, the library XML's `System.Enum.ToString`, `System.Enum.Equals` and
    /// `System.Int32.Equals`). The identity reading keeps the enum, whose own layout is that integer.
    fn argument_box_layout(&self, named: Token) -> Option<ReferenceLayout> {
        let written = match self.argument_assembly {
            Some(_) => in_argument_world(named),
            None => named,
        };
        let layout = value_type_layout_across(
            self.assembly,
            self.argument_assembly,
            written,
            self.argument_world_references(),
            &TargetLayout::ilp32(),
        )?;
        Some(ReferenceLayout {
            handle: self.argument_element_handle(written),
            size: layout.size,
            reference_offsets: layout.reference_offsets,
        })
    }

    /// The element a rectangular array's signature spells, as every question about the array asks it:
    /// closed over the arguments in force, so `new T[2, 3]` at `T = long` strides by eight, and an enum
    /// as its underlying integer, which is what it is in the array's memory.
    fn rectangular_element(&self, element: &SigType) -> SigType {
        let closed = self.apply_instantiation(element).unwrap_or_else(|| element.clone());
        if let SigType::ValueType(token) = closed {
            if let Some((_, underlying)) = enum_underlying_sig(self.assembly, token, self.references()) {
                return underlying;
            }
        }
        closed
    }

    /// Resolves a closed array in the assembly that wrote its named elements. The flag
    /// identifies caller handles that a library body must carry through rebasing.
    fn resolve_array_shape<R>(
        &self,
        open: &SigType,
        closed: &SigType,
        resolve: impl FnOnce(&Self, &SigType) -> Option<R>,
    ) -> Option<(R, bool)> {
        if self.argument_assembly.is_none() || open == closed || !crate::generics::names_a_type(closed) {
            return Some((resolve(self, closed)?, false));
        }
        let mut leaf = open;
        while let SigType::SzArray(element) | SigType::Array { element, .. } = leaf {
            leaf = element;
        }
        if !matches!(leaf, SigType::Var(_) | SigType::MVar(_)) {
            return None;
        }
        let caller = MetadataResolver::new(self.argument_world())
            .with_references(self.argument_world_references());
        Some((resolve(&caller, closed)?, true))
    }

    fn closed_array_component(&self, open: &SigType, closed: &SigType) -> Option<ArrayElement> {
        let (mut outer, from_caller) = self.resolve_array_shape(open, closed, Self::array_of_component)?;
        if !from_caller {
            return Some(outer);
        }
        let mut current = &mut outer;
        loop {
            current.handle.0 |= ARGUMENT_WORLD_BIT;
            if let Some(element) = &mut current.element {
                element.0 |= ARGUMENT_WORLD_BIT;
            }
            match &mut current.component {
                Some(next) => current = &mut next.1,
                None => break,
            }
        }
        Some(outer)
    }

    fn array_leaf(&self, element: &SigType) -> Option<ArrayElement> {
        Some(if let Some((namespace, name)) = row_free_element_name(element) {
            let handle = self.row_free_definition(namespace, name).or_else(|| {
                self.assembly.type_refs().find(|r| {
                    r.name().is_some_and(|n| n.namespace == namespace && n.name == name)
                }).map(|r| TypeHandle(r.token().0))
            })?;
            row_free_array_element(namespace, name, handle)
        } else {
            match element {
                SigType::Class(token) | SigType::ValueType(token) => {
                    self.array_element(&Operand::Token(*token))?
                }
                SigType::GenericInst { definition, .. } => {
                    let spelling = crate::generics::spell_sig(self.assembly, element)?;
                    let handle = crate::generics::instantiation_handle(&spelling);
                    let (size, _) = self.rectangular_element_size(element);
                    ArrayElement {
                        handle: lamella_ir::array_handle(handle),
                        element: Some(handle),
                        component: None,
                        element_size: size,
                        element_kind: self.signature_element_kind(element),
                        // A constructed interface element carries its type-test tag, as a named
                        // interface element does, so a store or a cast can ask whether the
                        // value's element type implements it (ECMA-335 6th ed I.8.7.1).
                        element_cast_class: self.constructed_element_tag(element, definition, &spelling),
                    }
                }
                _ => return None,
            }
        })
    }

    fn array_of_component(&self, signature: &SigType) -> Option<ArrayElement> {
        let (element, rank) = match signature {
            SigType::SzArray(element) => (element.as_ref(), 1),
            SigType::Array { element, rank } if *rank >= 2 => (element.as_ref(), *rank),
            _ => return None,
        };
        let mut layout = if matches!(element, SigType::SzArray(_) | SigType::Array { .. }) {
            self.array_of_component(element)?
        } else {
            self.array_leaf(element)?
        };
        let spelling = crate::generics::spell_sig(self.assembly, signature)?;
        let mut leaf = &layout;
        while let Some((_, next)) = leaf.component.as_deref() {
            leaf = next;
        }
        let owner = match leaf.element.and_then(reference_handle_parts) {
            Some((ordinal, _)) => self.references.get(ordinal)?.assembly_name()?,
            None => self.assembly.assembly_name()?,
        };
        let prefix = fnv1a32(fnv1a32(0x811c_9dc5, owner.as_bytes()), &[0]);
        let hash = fnv1a32(prefix, spelling.as_bytes());
        let handle = |h| TypeHandle((COMPOSITE_ARRAY_HANDLE_TABLE << 24) | (h & 0x00ff_ffff));
        if rank > 1 {
            layout.handle = handle(hash);
        }
        Some(ArrayElement {
            handle: handle(fnv1a32(hash, b"[]")),
            element: Some(layout.handle),
            component: Some(Box::new((rank, layout))),
            element_size: 4,
            element_kind: ELEMENT_KIND_REFERENCE,
            element_cast_class: ARRAY_CAST_CLASS_NONE,
        })
    }

    fn array_test_under_arguments(&self, open: &SigType, closed: &SigType) -> Option<ArrayCastTest> {
        let (mut test, from_caller) = self.resolve_array_shape(open, closed, |resolver, shape| {
            resolver.signature_array_cast_test(shape.clone())
        })?;
        if from_caller {
            Self::mark_caller_element(&mut test);
        }
        Some(test)
    }

    fn mark_caller_element(test: &mut ArrayCastTest) {
        let mut element = &mut test.element;
        while let ArrayElementTest::Nested(next)
        | ArrayElementTest::Interface { vector: Some(next), .. } = element {
            element = &mut next.element;
        }
        if let ArrayElementTest::Chain(handle)
        | ArrayElementTest::Struct(handle)
        | ArrayElementTest::Nullable(handle) = element {
            handle.0 |= ARGUMENT_WORLD_BIT;
        }
    }

    /// Each layer of a vector conversion uses the same element rule
    /// (ECMA-335 6th ed I.8.7.1, rule 7). Only the core library's five
    /// collection interfaces admit a vector without an interface table entry.
    fn vector_shape(&self, open: &SigType, closed: &SigType) -> Option<ArrayCastTest> {
        let SigType::GenericInst { definition, arguments: args } = closed else { return None };
        let SigType::Class(token) = **definition else { return None };
        if matches!(open, SigType::Var(_) | SigType::MVar(_)) {
            // The caller supplied the entire interface, including its definition.
            let (mut test, from_caller) = self.resolve_array_shape(open, closed, |resolver, shape| {
                resolver.vector_shape(shape, shape)
            })?;
            if from_caller {
                Self::mark_caller_element(&mut test);
            }
            return Some(test);
        }
        let SigType::GenericInst { arguments, .. } = open else { return None };
        let (_, owner, interface) = self.type_home(self.assembly, token)?;
        if !owner.is_core_library() || !interface.is_interface() {
            return None;
        }
        let name = crate::generics::type_def_full_name(owner, interface.token())?;
        let (_, server) = crate::generics::vectors::INTERFACES.iter().find(|&&(ty, _)| ty == name)?;
        owner.find_type("System", server.strip_prefix("System.")?)?;
        let ([open], [closed]) = (arguments.as_slice(), args.as_slice()) else { return None };
        // A constructed element has its own identity. Keep the two token spaces
        // separate when the interface is mentioned inside a library's generic body.
        if let SigType::GenericInst { definition, .. } = closed {
            let spelling = crate::generics::spell_sig_across_with_methods(
                self.assembly, self.argument_world(), open, &self.type_arguments, &self.method_arguments,
            )?;
            let tag = self.constructed_element_tag(open, definition, &spelling);
            let handle = crate::generics::instantiation_handle(&spelling);
            let element = if tag != ARRAY_CAST_CLASS_NONE {
                ArrayElementTest::Interface {
                    tag,
                    vector: self.vector_shape(open, closed).map(Box::new),
                }
            } else if let SigType::ValueType(token) = **definition {
                let (world, refs) = if matches!(open, SigType::Var(_) | SigType::MVar(_)) {
                    (self.argument_world(), self.argument_world_references())
                } else {
                    (self.assembly, self.references())
                };
                if is_core_nullable_definition(world, token, refs) {
                    ArrayElementTest::Nullable(handle)
                } else {
                    ArrayElementTest::Struct(handle)
                }
            } else {
                ArrayElementTest::Chain(handle)
            };
            return Some(ArrayCastTest { rank: 1, element });
        }
        self.array_test_under_arguments(
            &SigType::SzArray(Box::new(open.clone())),
            &SigType::SzArray(Box::new(closed.clone())),
        )
    }

    fn signature_array_cast_test(&self, signature: SigType) -> Option<ArrayCastTest> {
        let (element, rank) = match signature {
            SigType::SzArray(element) => (element, 1),
            SigType::Array { element, rank } if rank >= 2 => (element, rank),
            _ => return None,
        };
        let element = *element;
        if matches!(element, SigType::SzArray(_) | SigType::Array { .. }) {
            return Some(ArrayCastTest {
                rank,
                element: ArrayElementTest::Nested(Box::new(self.signature_array_cast_test(element)?)),
            });
        }
        if matches!(element, SigType::Object) {
            return Some(ArrayCastTest {
                rank,
                element: ArrayElementTest::Reference,
            });
        }
        if let Some((namespace, name)) = primitive_sig_name(&element) {
            if let Some(class) = array_element_cast_class_by_name(namespace, name) {
                return Some(ArrayCastTest {
                    rank,
                    element: ArrayElementTest::Class(u32::from(class)),
                });
            }
            let token = self
                .assembly
                .find_type(namespace, name)
                .map(|t| TypeHandle(t.token().0))
                .or_else(|| {
                    self.find_reference_type(namespace, name)
                        .map(|(ordinal, _, t)| reference_handle(ordinal, t.token().0))
                })?;
            return Some(ArrayCastTest {
                rank,
                element: ArrayElementTest::Chain(token),
            });
        }
        // Use the same descriptor as newarr. Boxing a Nullable<T> instead
        // would discard the distinction between the element and its value.
        if self.signature_element_kind(&element) == ELEMENT_KIND_NULLABLE {
            let handle = self.value_instantiation_element(&element)?.element?;
            return Some(ArrayCastTest { rank, element: ArrayElementTest::Nullable(handle) });
        }
        let element_token = match element {
            SigType::ValueType(t) | SigType::Class(t) => t,
            _ => return None,
        };
        if let Some(class) = array_element_cast_class(self.assembly, element_token, self.references())
        {
            return Some(ArrayCastTest {
                rank,
                element: ArrayElementTest::Class(u32::from(class)),
            });
        }
        if matches!(element, SigType::ValueType(_)) {
            return self
                .cast_target_chain(&Operand::Token(element_token))
                .map(|target| ArrayCastTest {
                    rank,
                    element: ArrayElementTest::Struct(target),
                });
        }
        let element_operand = Operand::Token(element_token);
        if let Some(tag) = self.cast_interface_tag(&element_operand) {
            return Some(ArrayCastTest {
                rank,
                element: ArrayElementTest::Interface { tag, vector: None },
            });
        }
        self.cast_target_chain(&element_operand).map(|target| ArrayCastTest {
            rank,
            element: ArrayElementTest::Chain(target),
        })
    }

    /// The stride and the signedness of a [`Self::rectangular_element`]. A struct's stride is the size
    /// of the slot it is read into, so the two cannot disagree.
    fn rectangular_element_size(&self, element: &SigType) -> (u32, bool) {
        match self.slot_type(element) {
            Some(MirType::ValueType { size, .. }) => (size, false),
            _ => array_element_size(element),
        }
    }

    /// A store into an array of a constructed interface uses its closed dispatch or membership tag.
    /// A type parameter takes its definition token from the assembly that supplied the argument.
    fn constructed_element_tag(&self, open: &SigType, definition: &SigType, spelling: &str) -> u32 {
        let SigType::Class(token) = *definition else {
            return ARRAY_CAST_CLASS_NONE;
        };
        let (world, references) = if matches!(open, SigType::Var(_) | SigType::MVar(_)) {
            (self.argument_world(), self.argument_world_references())
        } else {
            (self.assembly, self.references())
        };
        interface_tag_of_token(world, references, token, Some(spelling))
            .unwrap_or(ARRAY_CAST_CLASS_NONE)
    }

    /// Whether the generic type an instantiation names declares a covariant or contravariant type
    /// parameter. A type parameter takes its definition from the assembly that supplied the argument.
    fn variant_generic_definition(&self, open: &SigType, definition: &SigType) -> bool {
        let SigType::Class(token) = *definition else {
            return false;
        };
        let world = if matches!(open, SigType::Var(_) | SigType::MVar(_)) {
            self.argument_world()
        } else {
            self.assembly
        };
        let Some((_, owner, type_def)) = self.type_home(world, token) else {
            return false;
        };
        let coded_owner = type_def.token().row() << 1;
        owner.generic_params().any(|(_, flags, parent, _)| parent == coded_owner && flags & 3 != 0)
    }

    /// A rectangular array boxes each value as its declared element type (ECMA-335 6th ed
    /// I.8.9.1 and III.4.1). The cast class follows the storage type, so an enum keeps its
    /// identity and its integer stride (II.14.3).
    fn rectangular_element_identity(
        &self,
        declared: &SigType,
        element: &SigType,
    ) -> (Option<TypeHandle>, u32) {
        if let Some((namespace, name)) = row_free_element_name(element) {
            let argument = match declared {
                SigType::Var(index) => self.type_arguments.get(*index as usize),
                SigType::MVar(index) => self.method_arguments.get(*index as usize),
                _ => None,
            };
            let handle = match (declared, argument) {
                (SigType::ValueType(token), _) => Some(self.qualified_type_handle(*token)),
                (_, Some(SigType::ValueType(token))) => {
                    self.argument_box_layout(*token).map(|layout| layout.handle)
                }
                _ => self.row_free_definition(namespace, name),
            };
            let class = array_element_cast_class_by_name(namespace, name);
            return (handle, class.map_or(ARRAY_CAST_CLASS_NONE, u32::from));
        }
        match element {
            SigType::Pointer(referent) => (None, self.pointer_element_class(referent)),
            SigType::Class(token) => (
                Some(self.argument_element_handle(match self.argument_assembly {
                    Some(_) => in_argument_world(*token),
                    None => *token,
                })),
                interface_tag_of_token(
                    self.argument_world(),
                    self.argument_world_references(),
                    argument_world_token(*token).unwrap_or(*token),
                    None,
                )
                .unwrap_or(ARRAY_CAST_CLASS_NONE),
            ),
            SigType::ValueType(token) => {
                (Some(self.argument_element_handle(*token)), ARRAY_CAST_CLASS_NONE)
            }
            SigType::GenericInst { definition, .. } if matches!(definition.as_ref(), SigType::Class(_)) => (
                crate::generics::spell_sig(self.assembly, element)
                    .map(|spelling| crate::generics::instantiation_handle(&spelling)),
                ARRAY_CAST_CLASS_NONE,
            ),
            SigType::GenericInst { .. }
                if crate::generics::is_value_type_instantiation(element)
                    && self.argument_assembly.is_none() =>
            {
                let handle = crate::generics::substitute_sig_with(
                    declared,
                    &self.type_arguments,
                    &self.method_arguments,
                )
                .and_then(|closed| self.value_instantiation_element(&closed))
                .and_then(|named| named.element);
                (handle, ARRAY_CAST_CLASS_NONE)
            }
            _ => (None, ARRAY_CAST_CLASS_NONE),
        }
    }

    /// Array.Copy accepts pointers to corresponding signed and unsigned
    /// integers, including enums with those underlying types. Bit 8 keeps
    /// the pointer class above the primitive codes. Interface tags use a
    /// high bit. A zero class requires the exact array descriptor.
    fn pointer_element_class(&self, referent: &SigType) -> u32 {
        let class = match referent {
            SigType::ValueType(token) => array_element_cast_class(self.assembly, *token, self.references()),
            ty if primitive_sig_name(ty).is_some() => Some(fold_signed_unsigned(sig_element_byte(ty))),
            _ => None,
        };
        class.map_or(ARRAY_CAST_CLASS_NONE, |byte| 0x100 | u32::from(byte))
    }

    fn rectangular_allocation(
        &self,
        parent: Token,
        open: &SigType,
        element: &SigType,
        element_size: u32,
    ) -> Option<ArrayElement> {
        if matches!(element, SigType::SzArray(_) | SigType::Array { .. }) {
            let closed = self.closed_spec_signature(parent)?;
            let array = self.closed_array_component(open, &closed)?;
            return Some(array.component?.1);
        }
        let SigType::Array { element: declared, .. } = open else { return None };
        let (identity, element_cast_class) = self.rectangular_element_identity(declared, element);
        Some(ArrayElement {
            handle: self.rectangular_array_handle(parent)?,
            element: identity,
            component: None,
            element_size,
            element_kind: self.signature_element_kind(element),
            element_cast_class,
        })
    }

    /// The identity of the rectangular array the `TypeSpec` `parent` spells. Its own row, unless the
    /// spec spells a type parameter: `T[,]` is a different array at each argument, each with its own
    /// element words, so a closed one is named by its spelling, as an instantiation is. A body read
    /// against another assembly keeps the row, which `build::rebase_identities` refuses.
    fn rectangular_array_handle(&self, parent: Token) -> Option<TypeHandle> {
        if self.closed_operand_sig(parent).is_none() || self.argument_assembly.is_some() {
            return Some(TypeHandle(parent.0));
        }
        let spelling = crate::generics::spell_sig_across_with_methods(
            self.assembly,
            self.argument_world(),
            &self.assembly.type_spec_signature(parent)?,
            &self.type_arguments,
            &self.method_arguments,
        )?;
        Some(crate::generics::instantiation_handle(&spelling))
    }

    /// A `TypeSpec` parent resolved to the generic definition it instantiates and the arguments to
    /// substitute: `(owning assembly, the definition's TypeDef, the type arguments)`.
    ///
    /// The definition is found BY NAME, through the same [`Self::find_reference_type`] every other
    /// cross-assembly lookup uses -- a `TypeSpec`'s definition token may be a `TypeRef` into corlib,
    /// [`Self::instantiated_parent`] for an instantiation named by the PLAN rather than by a row.
    ///
    /// **AN INSTANTIATION THE CLOSURE FOUND IS SPELLED NOWHERE IN THIS MODULE'S TABLES**, so its
    /// `spec` decodes to nothing and every descriptor question asked through the row answers `None`
    /// -- which gives such a type BODIES AND NO DESCRIPTOR. It builds, it links, and then a
    /// `callvirt` on it dispatches through a vtable that was never laid.
    ///
    /// The row is tried first, so every instantiation the module spells takes exactly the path it
    /// already took. Only when there is no row does this fall back to the definition and arguments
    /// the plan carries, resolving the definition BY NAME -- this assembly's own `TypeDef` first,
    /// then the references, which is the one cross-assembly rule.
    fn instantiated_parent_named(
        &self,
        name: &str,
        spec: Token,
    ) -> Option<(&'a Assembly<'a>, TypeDef<'a>, Vec<SigType>)> {
        if let Some(resolved) = self.instantiated_parent(spec) {
            return Some(resolved);
        }
        let (definition, arguments) = self.mono.carried(name)?;
        let (ordinal, type_def) =
            crate::generics::definition_named(self.assembly, &self.references, definition)?;
        let owner = ordinal.map_or(self.assembly, |ordinal| self.references[ordinal]);
        Some((owner, type_def, arguments.to_vec()))
    }

    /// and a token is meaningless outside its own assembly.
    fn instantiated_parent(
        &self,
        token: Token,
    ) -> Option<(&'a Assembly<'a>, TypeDef<'a>, Vec<SigType>)> {
        let SigType::GenericInst {
            definition,
            arguments,
        } = self.assembly.type_spec_signature(token)?
        else {
            return None;
        };
        let arguments = self.close_arguments(arguments)?;
        let definition = match definition.as_ref() {
            SigType::Class(token) | SigType::ValueType(token) => *token,
            _ => return None,
        };
        let (_, owner, type_def) = self.type_home(self.assembly, definition)?;
        Some((owner, type_def, arguments))
    }

    /// The signature of the field a `Field` or field `MemberRef` token names, closed over the
    /// instantiation in force, in its LAYOUT reading: the one type the field's value type and its
    /// access width are both read from.
    ///
    /// **THE TWO MUST COME FROM ONE READING, OR AN ACCESS DISAGREES WITH THE LAYOUT IT ADDRESSES.**
    /// The layout sizes a field by the type it resolves to: an enum at its underlying width, a `T` at
    /// its argument's. The DECLARED signature names a `ValueType` token for the enum and `!0` for the
    /// `T`, and neither is a short integer, so an access sized from it read a `byte`-backed enum field
    /// as a whole word, three neighbors included, and a store to it overwrote them.
    fn closed_field_sig(&self, token: Token) -> Option<SigType> {
        match token.table() {
            table::MEMBER_REF => {
                let member = self.assembly.member_ref(token.row())?;
                let declared = member.field_type()?;
                if member.parent().table() == table::TYPE_SPEC {
                    let (_, _, arguments) = self.instantiated_parent(member.parent())?;
                    let arguments = self.laid_out_spec_arguments(member.parent(), &arguments)?;
                    crate::generics::substitute_sig(&declared, &arguments)
                } else {
                    Some(declared)
                }
            }
            _ => self.apply_instantiation(&self.assembly.field_signature(token)?),
        }
    }

    /// The layout of one INSTANTIATION of a generic definition: the definition's own instance
    /// fields with `!n` replaced by the instantiation's arguments, then laid out.
    ///
    /// **THIS IS WHY MONOMORPHIZATION EXISTS, IN ONE FUNCTION.** `Box<int>` has a four-byte
    /// payload and NO reference offsets; `Box<string>` has a four-byte payload and ONE reference at
    /// offset 0. The GC trace map differs, so the two cannot share a descriptor however alike their
    /// sizes look -- and a resolver that ignored the type argument would hand both the same map and
    /// leave the collector blind to one of them.
    ///
    /// **The layout itself is NOT recomputed here.** The field types are substituted and handed to
    /// the same [`layout_declared_value_type`] every non-generic type goes through, so packing, alignment
    /// and the reference map cannot drift between a generic type and an ordinary one.
    ///
    /// `None` also for a block this tier cannot read every value of ([`TypeLayout::unaligned`]).
    fn instantiated_layout(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
    ) -> Option<TypeLayout> {
        self.instantiated_block(owner, type_def, arguments).filter(|layout| !layout.unaligned)
    }

    /// [`Self::instantiated_layout`] whether or not this tier can read every value of it.
    fn instantiated_block(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
    ) -> Option<TypeLayout> {
        let mut fields = Vec::new();
        for field in type_def.fields().filter(|field| !field.is_static()) {
            fields.push(crate::generics::substitute_sig(
                &field.signature()?,
                arguments,
            )?);
        }
        layout_declared_value_type(&fields, type_def.declared_layout(), &TargetLayout::ilp32(), &|nested| {
            self.link_nested_layout(owner, arguments, nested)
        })
        .ok()
    }

    /// The heap layout of ONE INSTANTIATION, named by the `TypeSpec` token that spells it: the
    /// base chain's blocks as usual, then the definition's own block SUBSTITUTED, under a handle
    /// minted from the canonical name.
    ///
    /// This answers the LAYOUT alone. Whether the instantiation can be DISPATCHED on is
    /// [`Self::instantiation_dispatch`], and whether the build may proceed without either is
    /// `build::refuse_undispatchable_instantiations`.
    ///
    /// **THE VIRTUAL/INTERFACE REFUSAL BELONGS IN A GATE, AND THIS IS A FILTER.** Declining the
    /// LAYOUT withholds the descriptor and lets the image out with none: the
    /// bodies still lowered, the allocation still proceeded, and the dispatch went through a
    /// descriptor that was not there. MEASURED, one variable changed -- a program whose generic
    /// definition gained one `virtual` BUILT CLEANLY and then HARD FAULTED on an emulated
    /// Cortex-M0 where the same program without it answered 42. A refusal on the way to an emitter's
    /// [`Self::instantiated_reference_layout`] for the DESCRIPTOR path, which may be asked about an
    /// instantiation no row spells -- see [`Self::instantiated_parent_named`]. Every other caller
    /// holds a real row (a `MemberRef` parent, a cast target) and keeps the row-only entry point.
    fn instantiated_reference_layout_named(
        &self,
        name: &str,
        spec: Token,
    ) -> Option<ReferenceLayout> {
        let (owner, type_def, arguments) = self.instantiated_parent_named(name, spec)?;
        if type_def.is_value_type() {
            return None;
        }
        let layout_args = self.caller_resolved(&arguments)?;
        let chain = self.cross_class_chain(owner, type_def, &layout_args);
        let mut size = 0u32;
        let mut reference_offsets = Vec::new();
        for link in &chain {
            let layout = self.link_layout(link)?;
            for offset in &layout.reference_offsets {
                reference_offsets.push(size + offset);
            }
            size = (size + layout.size).next_multiple_of(4);
        }
        Some(ReferenceLayout {
            handle: crate::generics::instantiation_handle(name),
            size,
            reference_offsets,
        })
    }

    /// INPUT stops a product being made; only a refusal where the build can FAIL stops the build.
    fn instantiated_reference_layout(&self, spec: Token) -> Option<ReferenceLayout> {
        let (owner, type_def, arguments) = self.instantiated_parent(spec)?;
        if type_def.is_value_type() {
            return None;
        }
        let layout_args = self.laid_out_spec_arguments(spec, &arguments)?;
        let chain = self.cross_class_chain(owner, type_def, &layout_args);
        let mut size = 0u32;
        let mut reference_offsets = Vec::new();
        for link in &chain {
            let layout = self.link_layout(link)?;
            for offset in &layout.reference_offsets {
                reference_offsets.push(size + offset);
            }
            size = (size + layout.size).next_multiple_of(4);
        }
        let name = self.spelled_spec(spec)?;
        Some(ReferenceLayout {
            handle: crate::generics::instantiation_handle(&name),
            size,
            reference_offsets,
        })
    }

    /// The payload offset where `type_def`'s OWN field block starts: the word-aligned sum of
    /// every base block before it -- [`Self::reference_layout_of`]'s accumulation, stopped
    /// before `type_def` (the chain's LAST entry by construction).
    ///
    /// `arguments` are the instantiation's, empty for an ordinary type. A base spelled over the type's own
    /// parameters (`class Derived<T> : Base<T>`) has a block whose size only they give, and the allocation is
    /// sized with them, so a start without them would lie inside the base's fields. `None` when the walk
    /// stopped at a generic base that it could not close, for the same reason.
    fn class_block_start(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
    ) -> Option<u32> {
        let chain = self.cross_class_chain(owner, type_def, arguments);
        if chain.first()?.type_def.extends().table() == table::TYPE_SPEC {
            return None;
        }
        let mut start = 0u32;
        for link in &chain[..chain.len() - 1] {
            start = (start + self.link_layout(link)?.size).next_multiple_of(4);
        }
        Some(start)
    }

    /// ONE chain link's own field block, laid out under the arguments in force FOR THAT LINK.
    ///
    /// **EVERY WALK OVER A CLASS CHAIN GOES THROUGH HERE, AND THAT IS WHAT MAKES A GENERIC BASE
    /// SAFE TO FOLLOW AT ALL.** Before the chain could cross a `TypeSpec` there was nothing to
    /// decide: every link was non-generic and every caller spelled `value_type_layout` itself. A
    /// link with arguments laid out that way reads its fields as the OPEN definition declares them
    /// -- `T value` sized from `!0` -- which is a wrong block rather than a missing one, and it
    /// would land in three callers independently.
    fn link_layout(&self, link: &ChainLink<'a>) -> Option<TypeLayout> {
        if link.arguments.is_empty() {
            return self.own_block_layout(link.assembly, link.type_def);
        }
        self.instantiated_layout(link.assembly, link.type_def, &link.arguments)
    }

    /// One type's OWN field block, laid out with a nested resolver that can LEAVE `owner`.
    ///
    /// **`Assembly::value_type_layout` HANDS `layout_value_type` A SINGLE-ASSEMBLY CLOSURE, WHICH IS
    /// CORRECT FOR THE METADATA CRATE AND WRONG HERE.** That crate holds no reference list, so a
    /// field whose type is a value type declared in a REFERENCED assembly resolves to nothing there
    /// and the WHOLE class fails to lay out -- no size, no field offsets and no trace map, and every
    /// consumer of those refuses. The reference list lives in this resolver, so the closure does too.
    ///
    /// It is the ONE reader both the allocation path ([`Self::reference_layout_of`], through
    /// [`Self::link_layout`]) and the field-access path ([`Self::own_block_field_offset`]) consult,
    /// so those two cannot number one field differently -- they resolve it through separate code and
    /// each refuses on its own.
    ///
    /// `None` also for a block this tier cannot read every value of ([`TypeLayout::unaligned`]).
    fn own_block_layout(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
    ) -> Option<TypeLayout> {
        self.own_block(owner, type_def).filter(|layout| !layout.unaligned)
    }

    /// [`Self::own_block_layout`] whether or not this tier can read every value of it.
    fn own_block(&self, owner: &'a Assembly<'a>, type_def: TypeDef<'a>) -> Option<TypeLayout> {
        let fields: Vec<SigType> = type_def
            .fields()
            .filter(|field| !field.is_static())
            .filter_map(|field| field.signature())
            .collect();
        layout_declared_value_type(&fields, type_def.declared_layout(), &TargetLayout::ilp32(), &|nested| {
            self.link_nested_layout(owner, &[], nested)
        })
        .ok()
    }

    /// How one chain link lays out a value-type field: `arguments` are the link's own, empty for an
    /// ordinary type. [`Self::own_block_layout`] and [`Self::instantiated_layout`] both lay their
    /// blocks out through it, and so does [`Self::unlaid_chain_field`], so the field a refusal names
    /// is the one the layout stopped at.
    fn link_nested_layout(
        &self,
        owner: &'a Assembly<'a>,
        arguments: &[SigType],
        nested: &SigType,
    ) -> Option<TypeLayout> {
        let target = TargetLayout::ilp32();
        if arguments.is_empty() {
            return value_layout_at_depth(nested, owner, None, &self.references, &target, 0);
        }
        //
        // An instantiation of a VALUE type is the one field whose tokens this cannot always place.
        // `caller_resolved_argument` marks every token of an argument the caller wrote that
        // instantiates a value type (`int?`, `KeyValuePair<string, int>`), so such an argument reads in
        // the world that wrote it. An argument whose definition is unmarked is an instantiation the
        // owner wrote around the arguments in force, such as `KeyValuePair<TKey, TValue>` in the class
        // library's `Dictionary<TKey, TValue>`, and its own arguments can come from either assembly.
        // Where the owner and the argument world are different assemblies such a field is refused
        // rather than laid out from two assemblies' tables at once; where they are one assembly, or no
        // argument is such an instantiation, every unmarked token is the owner's.
        let argument_world = self.argument_world();
        if crate::generics::is_value_type_instantiation(nested)
            && !core::ptr::eq(owner, argument_world)
            && arguments.iter().any(unmarked_value_type_instantiation)
        {
            return None;
        }
        value_layout_at_depth(
            nested,
            owner,
            Some(argument_world),
            self.argument_world_references(),
            &target,
            0,
        )
    }

    /// The first instance field along `type_def`'s class chain, base first, that this tier cannot
    /// lay out -- as `(Namespace.Type::field, the field's type)` -- so a refusal caused by a layout
    /// can say which declaration caused it. `arguments` are the LAYOUT arguments in force for
    /// `type_def`, as [`Self::instantiated_reference_layout`] passes them; `None` when every field
    /// lays out, or when the chain itself does not resolve.
    pub(crate) fn unlaid_chain_field(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        arguments: &[SigType],
    ) -> Option<(String, String)> {
        let target = TargetLayout::ilp32();
        for link in self.cross_class_chain(owner, type_def, arguments) {
            let type_name = link
                .assembly
                .type_token_full_name(link.type_def.token())
                .map(|(namespace, name)| qualified_type_name(&namespace, &name))
                .unwrap_or_default();
            for field in link.type_def.fields().filter(|field| !field.is_static()) {
                let field_name = alloc::format!("{type_name}::{}", field.name().unwrap_or("?"));
                let Some(declared) = field.signature() else {
                    if link.arguments.is_empty() {
                        continue;
                    }
                    return Some((field_name, String::from("an undecodable signature")));
                };
                let spelled = || {
                    if link.arguments.is_empty() {
                        crate::generics::spell_sig(link.assembly, &declared)
                    } else {
                        crate::generics::spell_sig_across(
                            link.assembly,
                            self.argument_world(),
                            &declared,
                            &link.arguments,
                        )
                    }
                    .or_else(|| crate::generics::spell_sig(link.assembly, &declared))
                    .unwrap_or_else(|| alloc::format!("{declared:?}"))
                };
                let substituted = if link.arguments.is_empty() {
                    Some(declared.clone())
                } else {
                    crate::generics::substitute_sig(&declared, &link.arguments)
                };
                let Some(substituted) = substituted else {
                    return Some((field_name, spelled()));
                };
                let laid =
                    layout_value_type(core::slice::from_ref(&substituted), &target, &|nested| {
                        self.link_nested_layout(link.assembly, &link.arguments, nested)
                    });
                if laid.is_err() {
                    return Some((field_name, spelled()));
                }
            }
        }
        None
    }

    /// [`Assembly::field_offset`] over [`Self::own_block_layout`]: the block-relative offset of
    /// `field` within `type_def` (declared in `owner`), so a field sitting AFTER a cross-assembly
    /// value-type field is still addressable. Position among the instance fields, exactly the
    /// numbering the metadata crate's own version uses.
    fn own_block_field_offset(
        &self,
        owner: &'a Assembly<'a>,
        type_def: TypeDef<'a>,
        field: Token,
    ) -> Option<u32> {
        let index = type_def
            .fields()
            .filter(|candidate| !candidate.is_static())
            .position(|candidate| candidate.token() == field)?;
        self.own_block_layout(owner, type_def)?
            .field_offsets
            .get(index)
            .copied()
    }
}

/// The AOT's interface-method identity tag: FNV-1a32 of the interface's full name, the method name, and
/// a byte per parameter type, with the high bit set (the shared type/exception tag space). A
/// `callvirt IFoo::Bar(args)` and every implementing type's itable entry for it derive the SAME tag, so
/// dispatch needs no shared registry.
///
/// SCOPE: this is the AOT's tag and nothing else computes it. What the tag IS, is cross-ASSEMBLY
/// ABI: it is baked into emitted code and into itable entries in type descriptors, so a program
/// object and a library object built at different times must agree about every byte of it. That is
/// why its encoding cannot change once artifacts exist in the wild. The constraint is that ONE
/// boundary and not a cross-tier one: the interpreter carries the EXCEPTION tag and dispatches
/// interfaces by signature key, so nothing outside the AOT object ABI reads this hash.
///
/// WHAT GENERICS MUST SETTLE BEFORE THAT POINT, because it cannot be settled after. The interface's
/// identity here is its NAME, and a name carries no type arguments -- so `IList<Foo>::Add` and
/// `IList<Bar>::Add` hash IDENTICALLY, and both would dispatch to whichever itable entry the
/// descriptor happened to carry. Reserving [`element::VAR`] / [`element::GENERICINST`] /
/// [`element::MVAR`] (done) covers only the PARAMETER bytes; the missing half is a canonical spelling
/// for the instantiation in the hashed name, and it has to be CHOSEN rather than discovered by the
/// first program that declares two instantiations of one generic interface.
///
/// # The canonical instantiation spelling
///
/// **EVERY type argument contributes its FULL NAME, value and reference alike. One rule, no
/// exception.** `IList<int>` and `IList<long>` differ; so do `IList<string>` and `IList<Foo>`.
///
/// * **Arity comes free**: ECMA-335 already spells a generic type's name with its backtick-arity
///   suffix (`IList`1`), so `IFoo<T>` and `IFoo<T,U>` separate with no invented rule.
/// * **Nested instantiations recurse** (`IList<List<int>>`), so the spelling is defined
///   structurally rather than as a flat list.
///
/// **THE SHORTCUT TO REJECT, AND WHY, BECAUSE IT LOOKS RIGHT.** If reference instantiations
/// share one body, a reference argument could contribute one shared marker ([`element::CLASS`])
/// instead of its name, and `IList<string>` and `IList<Foo>` would hash alike. **That conflates two
/// identities this one value carries at once:**
///
/// * **WHICH BODY RUNS.** Reference instantiations may share one, and that is a code-model choice.
/// * **WHICH TYPE THIS IS.** [`CallResolver::cast_interface_tag`] derives an interface's identity
///   for `isinst`/`castclass` from this same hash, and `Inst::InterfaceHasTag` answers the test by
///   scanning the receiver's itable for it. **A shared marker makes `IList<string>` and
///   `IList<Foo>` the SAME TEST**, so a type implementing only `IList<Foo>` answers `true` to
///   `o is IList<string>` and the cast that follows succeeds. **Sharing a body is not sharing an
///   identity**, and that hole holds under the sharing code model too -- it does not need anyone to
///   monomorphize reference types first.
///
/// **A tag may name one body under two tags; it must never name two bodies -- or two types -- under
/// one.** [`TypeMeta::itable`] is a list of `(tag, implementation)` pairs and the emitted scan
/// compares tags, so two tags carrying the same implementation word is exactly representable. That
/// is why the by-name spelling is correct under BOTH code models and the collapsed one under at most
/// one, and its whole price is one extra 8-byte itable entry per additional instantiation per
/// implementing type, paid only where instantiations share.
///
/// **So the spelling does not depend on the code model at all**, and freezing it forecloses nothing:
/// whether reference instantiations share a body stays a backend decision, as it should be -- a
/// tunable with a measured break-even near R = 2.79 (the generics spike's value-type fit), not
/// something this tag settles.
///
/// **THE HOLE ABOVE IS A READING, NOT A MEASUREMENT, AND IT IS NOT REACHABLE TODAY** -- generics
/// are unimplemented, so no program can construct the collision and no test can currently fail on
/// it. That is precisely why it had to be settled before the freeze rather than after: the first
/// program that could exhibit it is the first to declare two instantiations of one generic
/// interface, which is not an exotic program.
///
/// **NOTE THE ASYMMETRY WITH [`sig_element_byte`], WHICH IS DELIBERATE.** A PARAMETER contributes
/// only its kind byte, so `IFoo.Bar(MyStruct)` and `IFoo.Bar(OtherStruct)` already tag alike -- a
/// known imprecision, tolerable because a parameter is only distinguishing OVERLOADS. A type
/// ARGUMENT distinguishes TYPES, which is a correctness question, so it carries more. The two
/// answer different questions and the difference is the reason, not an inconsistency.
///
/// [`element::VAR`]: lamella_metadata::signature::element::VAR
/// [`element::GENERICINST`]: lamella_metadata::signature::element::GENERICINST
/// [`element::MVAR`]: lamella_metadata::signature::element::MVAR
/// [`element::CLASS`]: lamella_metadata::signature::element::CLASS
/// `None` when a parameter names a type this assembly cannot resolve to a name -- see
/// [`fold_tag_element`], which is the only arm that can refuse. **A caller must SKIP the member
/// rather than substitute a value**, for the same reason [`decodable_params`] gives: a tag computed
/// from a fabricated parameter is a DISPATCH KEY that silently belongs to a different method.
#[must_use]
pub fn interface_method_tag(
    assembly: &Assembly<'_>,
    interface: &TypeName,
    method: &str,
    params: &[SigType],
) -> Option<u32> {
    Some(interface_method_hash(assembly, interface, method, params)? | 0x8000_0000)
}

/// A marker's tag uses the defining assembly and the complete nested or constructed type name.
/// Bits 31 and 30 distinguish it from a dispatch key and from a primitive array element class.
fn marker_interface_tag(owner: &Assembly<'_>, spelling: &str) -> Option<u32> {
    let assembly = fnv1a32(0x811c_9dc5, owner.assembly_name()?.as_bytes());
    let hash = fnv1a32(fnv1a32(assembly, &[0]), spelling.as_bytes());
    Some((hash & 0x3fff_ffff) | 0x4000_0000)
}

/// An ordinary interface method's dispatch tag also identifies its declaring interface.
///
/// A generic method does not qualify. Its entries are keyed per instantiation
/// ([`instantiated_interface_method_tag`]), so a tag for the open declaration is in no type's itable,
/// and asking for it answers no for every implementer.
fn interface_type_tag(
    interface_assembly: &Assembly<'_>,
    spelled: &TypeName,
    interface: TypeDef<'_>,
) -> Option<u32> {
    interface.methods().find_map(|method| {
        let signature = method.signature()?;
        if signature.generic_param_count != 0 {
            return None;
        }
        interface_method_tag(
            interface_assembly,
            spelled,
            method.name()?,
            &signature.parameters,
        )
    })
}

/// An interface with only generic methods, or with none, has no dispatch tag independent
/// of method type arguments. Its membership entry identifies it even before any call.
fn needs_membership_tag(interface: TypeDef<'_>) -> bool {
    interface
        .methods()
        .all(|method| method.signature().is_some_and(|sig| sig.generic_param_count != 0))
}

/// Resolves an interface's type-test tag in its declaring assembly, using its full
/// instantiation name when the operand names a constructed type.
fn interface_tag_of_token<'a>(
    world: &'a Assembly<'a>,
    references: &[&'a Assembly<'a>],
    token: Token,
    instantiation: Option<&str>,
) -> Option<u32> {
    let (interface_assembly, interface) = match token.table() {
        table::TYPE_DEF => (world, world.type_def(token.row())?),
        table::TYPE_REF => referenced_definition(references, world, token)?,
        _ => return None,
    };
    if !interface.is_interface() {
        return None;
    }
    if needs_membership_tag(interface) {
        if let Some(spelling) = instantiation {
            return marker_interface_tag(interface_assembly, spelling);
        }
        let spelling = crate::generics::type_def_full_name(interface_assembly, interface.token())?;
        return marker_interface_tag(interface_assembly, &spelling);
    }
    let identity = match instantiation {
        Some(spelling) => InterfaceIdentity::Spelled(String::from(spelling)),
        None => InterfaceIdentity::named(interface_assembly, interface.token())?,
    };
    interface_type_tag(interface_assembly, &identity.type_name(), interface)
}

/// A GENERIC interface method's tag at ONE instantiation of its own type parameters --
/// `ITag.Tag<int>` as distinct from `ITag.Tag<string>`.
///
/// # Why the arguments have to be in the tag at all
///
/// [`interface_method_tag`]'s own criterion decides it: *a tag may name one body under two tags; it
/// must never name two bodies -- or two types -- under one.* `Tag<int>` and `Tag<string>` are two
/// bodies of one declaration, so a tag folded from the declaration alone names both, and the itable
/// scan reaches whichever entry was written first. That is a wrong answer, not a missing one.
///
/// # It is ADDITIVE, which is what lets it land under a frozen encoding
///
/// The tag is an ABI a later build must reproduce byte for byte, unlike the vtable slot key. Nothing
/// this computes moves an existing value: a NON-GENERIC method never reaches this function, and a
/// generic one had no working dispatch at all -- the call site computes no tag for a `MethodSpec`
/// token, which is exactly why `genvgeniface` refuses. So the values that change are values nothing
/// has ever consumed.
///
/// # The separator, which is insurance rather than arithmetic
///
/// A `<` is folded before the arguments so this function's output space and
/// [`interface_method_tag`]'s are disjoint by construction. Nothing needs it today -- within one
/// interface and one method name the parameters are fixed by the declaration, so only the arguments
/// vary -- but it means a caller that reaches for the WRONG one of the two gets a tag matching
/// NOTHING rather than a tag matching another method.
///
/// # The two assemblies are not the same one and that is deliberate
///
/// `assembly` reads the interface's own signature -- the parameters are keyed by NAME so the two
/// sides of a cross-assembly dispatch agree -- while `arguments_assembly` is the module whose
/// `MethodSpec` rows the arguments were decoded from. Folding the caller's arguments against the
/// interface's tables would resolve a token in a world that never wrote it.
#[must_use]
pub fn instantiated_interface_method_tag(
    assembly: &Assembly<'_>,
    interface: &TypeName,
    method: &str,
    params: &[SigType],
    arguments_assembly: &Assembly<'_>,
    arguments: &[SigType],
) -> Option<u32> {
    let mut hash = interface_method_hash(assembly, interface, method, params)?;
    hash = fnv1a32(hash, b"<");
    for argument in arguments {
        hash = fold_tag_element(arguments_assembly, hash, argument)?;
    }
    Some(hash | 0x8000_0000)
}

/// The fold both tag spellings share, WITHOUT the high bit.
///
/// It exists so the instantiated spelling is the ordinary one plus a suffix rather than a second
/// transcription of the interface name, the dot, the method name and the parameter fold -- four
/// things that would then have two implementations, and a tag with two implementations is a
/// dispatch that works until someone corrects one of them.
fn interface_method_hash(
    assembly: &Assembly<'_>,
    interface: &TypeName,
    method: &str,
    params: &[SigType],
) -> Option<u32> {
    let mut hash = 0x811c_9dc5u32;
    if !interface.namespace.is_empty() {
        hash = fnv1a32(hash, interface.namespace.as_bytes());
        hash = fnv1a32(hash, b".");
    }
    hash = fnv1a32(hash, interface.name.as_bytes());
    hash = fnv1a32(hash, b".");
    hash = fnv1a32(hash, method.as_bytes());
    for param in params {
        hash = fold_tag_element(assembly, hash, param)?;
    }
    Some(hash)
}

/// One parameter's contribution to an interface-method tag: its element byte, plus -- for the three
/// GENERIC element types only -- the payload that byte cannot carry.
///
/// **EVERY NON-GENERIC PARAMETER FOLDS EXACTLY ONE BYTE, WHICH IS WHAT MAKES THIS ADDITIVE.** No
/// tag that exists today moves; [`fixture_tests::the_interface_tag_spelling_is_pinned_to_literal_values`]
/// is the guard, and it pins six literals that must not change.
///
/// **Why the generic cases need more than a byte.** `element::GENERICINST` is one value, so folding
/// it alone would make `IFoo.Bar(List<int>)` and `IFoo.Bar(List<string>)` the same tag -- and worse,
/// the same tag as `IFoo.Bar(HashSet<int>)`. The arguments are therefore folded too, recursively, so
/// an instantiation contributes its shape rather than the fact of being one. Likewise `!0` and `!1`
/// are different types, so the parameter NUMBER is folded after `VAR`/`MVAR`.
///
/// **AN INSTANTIATION FOLDS ITS CANONICAL SPELLING, WHICH IS WHY THIS TAKES AN `Assembly`.** The
/// element byte says only "an instantiation": folding it alone would make `IFoo.Bar(List<int>)`,
/// `IFoo.Bar(List<string>)` and `IFoo.Bar(HashSet<int>)` one tag. Folding the byte plus the
/// definition's KIND byte and its arguments' -- which is what this did before -- separates
/// `List<int>` from `List<string>` and leaves `List<int>` and `HashSet<int>` sharing one, because a
/// definition token contributes only the `CLASS` byte. **The name is the only identity that
/// survives the assembly boundary**, and it comes from [`crate::generics::spell_sig`], the project's
/// one canonical spelling, so this cannot drift from what the monomorphizer and the interpreter's
/// loader call the same type.
///
/// **EVERY AMBIGUOUS POSITION FOLDS A NAME.** Folding only the element byte at the non-generic
/// positions -- `CLASS`, `VALUETYPE`, `PTR`, `BYREF`, `SZARRAY`, `ARRAY` -- collapses two overloads
/// that differ solely in a named type, so each of those folds a name too.
///
/// **THE SHAPE THAT DECIDES IT IS AN ORDINARY BCL ONE.** `BinaryWriter` declares
/// `Write(byte[] buffer)` beside `Write(char[] chars)`, both virtual. Under the byte-only fold those
/// are one dispatch key. That it sits on a class rather than an interface is luck, not a property.
///
/// **`!n` AND `!!n` FOLD THEIR NUMBER, NOT A NAME, AND MUST.** `IList<T>::Add(!0)` is the same
/// method under every instantiation of `IList<T>`, so its parameter is genuinely the same type
/// parameter each time. The two spaces stay distinct because their element bytes differ.
///
/// **A PRIMITIVE KEEPS ITS BYTE, AND THAT IS NOT AN INCONSISTENCY.** The byte-to-name map is a
/// BIJECTION over the eighteen payload-free element types, so `0x08` and `System.Int32` separate
/// exactly the same parameters. Spelling them would carry no more information and would move every
/// tag with any parameter at all -- strictly more cost for identically zero discrimination.
///
/// **The cast hole `generics-identity-and-sharing` s2 forbids lives somewhere else and is closed
/// somewhere else.** `o is IList<string>` answering true for a type implementing only `IList<Foo>`
/// would be a collision in the INTERFACE's identity -- the `interface` argument above, whose
/// `TypeName` carries the canonical instantiation spelling ([`crate::generics`], and s6 of that
/// doc).
///
/// `None` when a token in an instantiation cannot be resolved to a name. **That is a refusal and not
/// a degradation:** folding the bare byte instead would put two instantiations under one dispatch
/// key, which is the whole defect this arm closes.
fn fold_tag_element(assembly: &Assembly<'_>, hash: u32, ty: &SigType) -> Option<u32> {
    Some(match ty {
        SigType::Var(number) => {
            let hash = fnv1a32(hash, &[sig_element_byte(ty)]);
            fnv1a32(hash, &number.to_le_bytes())
        }
        SigType::MVar(number) => {
            let hash = fnv1a32(hash, &[sig_element_byte(ty)]);
            fnv1a32(hash, &number.to_le_bytes())
        }
        SigType::GenericInst { .. }
        | SigType::Class(_)
        | SigType::ValueType(_)
        | SigType::Pointer(_)
        | SigType::ByRef(_)
        | SigType::SzArray(_)
        | SigType::Array { .. } => {
            let hash = fnv1a32(hash, &[sig_element_byte(ty)]);
            fnv1a32(hash, crate::generics::spell_sig(assembly, ty)?.as_bytes())
        }
        other => fnv1a32(hash, &[sig_element_byte(other)]),
    })
}

/// The ECMA-335 element-type byte a `SigType` is spelled with, folded into an interface-method tag
/// to distinguish overloads.
///
/// **THE TABLE MOVED TO `lamella-metadata` AND THIS IS THE ALIAS, WHICH IS THE POINT.** It maps a
/// `lamella-metadata` type onto `lamella-metadata` constants, so it never belonged in the backend;
/// keeping it here made it `pub(crate)`, which meant a SECOND consumer of the canonical spelling
/// could not reach it without either an extraction or its own copy of the table. It now sits beside
/// the decoder it must agree with -- see [`lamella_metadata::signature::element_byte`] for the
/// stability note and for why one byte is insufficient as an IDENTITY for the three generic
/// variants.
pub(crate) use lamella_metadata::signature::element_byte as sig_element_byte;

fn nullable_offsets(nullable: TypeDef<'_>, layout: &TypeLayout) -> Option<(u32, u32)> {
    let mut fields = nullable.fields().filter(|field| !field.is_static());
    let flag = fields.next()?;
    let data = fields.next()?;
    if flag.name()? != "hasValue" || flag.signature()? != SigType::Boolean
        || data.name()? != "value" || data.signature()? != SigType::Var(0) || fields.next().is_some()
    {
        return None;
    }
    let &[flag, data] = layout.field_offsets.as_slice() else { return None };
    Some((flag, data))
}

impl CallResolver for MetadataResolver<'_> {
    fn resolve_exact(&self, operand: &Operand) -> Option<CallInfo> {
        let Operand::Token(token) = operand else { return None };
        if self.reference_owner.is_some() || token.table() != table::METHOD_SPEC {
            return None;
        }
        let index = self.mono.virtual_method_index_in(self.planned_body, *token)?;
        self.generic_method_call(*token, index)
    }

    fn calls_value_type_equals(&self, operand: &Operand) -> bool {
        let Operand::Token(token) = operand else { return false };
        let Some(method) = self.method_owners.resolve_method(*token) else { return false };
        let Some(name) = method.declaring_type else { return false };
        if !method.signature.as_ref().is_some_and(|sig| value_type_equals(name, method.name, sig)) {
            return false;
        }
        self.method_home(self.assembly, *token).is_some_and(|(_, owner, _)| owner.is_core_library())
    }

    fn call_name(&self, operand: &Operand) -> Option<String> {
        let Operand::Token(token) = operand else { return None };
        let token = self.assembly.method_spec_method(*token).unwrap_or(*token);
        let method = self.method_owners.resolve_method(token)?;
        let name = method.name?;
        // A MemberRef on a constructed type names a TypeSpec (ECMA-335 II.22.25).
        // It can still be printed when there is no method body for this instantiation.
        let owner = method.declaring_type.as_ref().map(joined_full_name).or_else(|| {
            if token.table() != table::MEMBER_REF {
                return None;
            }
            let parent = self.assembly.member_ref(token.row())?.parent();
            if parent.table() == table::TYPE_SPEC { self.spelled_spec(parent) } else { None }
        });
        Some(match owner {
            Some(owner) => alloc::format!("{owner}::{name}"),
            None => String::from(name),
        })
    }

    fn resolve(&self, operand: &Operand) -> Option<CallInfo> {
        if let Some(ctor) = self.activation_constructor(operand) {
            return Some(CallInfo {
                args: 1,
                has_this: true,
                has_result: false,
                result_type: None,
                target: ctor.target.clone(),
            });
        }
        let Operand::Token(token) = operand else {
            return None;
        };
        if let Some(written) = crate::as_stored::unmarked(*token) {
            let target = self.target_as_stored(written)?;
            return Some(CallInfo { target, ..self.resolve(&Operand::Token(written))? });
        }
        if let Some(info) = self.monomorphized_method_call(*token) {
            return Some(info);
        }
        if let Some(info) = self.served_generic_call(*token) {
            return Some(info);
        }
        let method = self.method_owners.resolve_method(*token)?;
        let signature = method.signature.as_ref()?;
        if let Some(info) = self.monomorphized_call(*token, signature) {
            return Some(info);
        }
        if let Some(info) = self.monomorphized_self_call(*token, signature) {
            return Some(info);
        }
        if let Some(info) = self.instantiated_interface_call(*token, signature) {
            return Some(info);
        }
        let args = signature.parameters.len() + usize::from(signature.has_this);
        let has_result = !matches!(signature.return_type, SigType::Void);
        let result_type = has_result
            .then(|| self.slot_type(&signature.return_type))
            .flatten();
        let target = match method.kind {
            MethodKind::Definition(_) | MethodKind::Reference if is_int32_tostring(&method) => {
                CallTarget::Intrinsic(Intrinsic::IntToString)
            }
            MethodKind::Definition(_) | MethodKind::Reference if is_string_concat(&method) => {
                CallTarget::Intrinsic(Intrinsic::StringConcat)
            }
            MethodKind::Definition(rid) => self.own_call_target(rid)?,
            MethodKind::Reference if matches!(intrinsic_of(&method), Some(Intrinsic::InitializeArray)) => {
                CallTarget::Intrinsic(Intrinsic::InitializeArray)
            }
            MethodKind::Reference if is_debug_writeline(&method) => {
                CallTarget::Intrinsic(Intrinsic::DebugWriteLine)
            }
            MethodKind::Reference if is_console_writeline_int(&method) => {
                CallTarget::Intrinsic(Intrinsic::ConsoleWriteLineInt)
            }
            MethodKind::Reference if is_string_op_equality(&method) => {
                CallTarget::Intrinsic(Intrinsic::StringEquals)
            }
            MethodKind::Reference if is_noop_base_ctor(&method) => {
                CallTarget::Intrinsic(Intrinsic::ObjectCtor)
            }
            MethodKind::Reference if is_array_getlength(&method) => {
                CallTarget::Intrinsic(Intrinsic::ArrayGetLength)
            }
            MethodKind::Reference => {
                if method.declaring_type.as_ref()?.name.is_empty() {
                    return None;
                }
                CallTarget::External(self.symbol_of_a_referenced_method(*token)?)
            }
        };
        Some(CallInfo {
            args,
            has_result,
            result_type,
            has_this: signature.has_this,
            target,
        })
    }

    fn field_data(&self, operand: &Operand) -> Option<Box<[u8]>> {
        let Operand::Token(token) = operand else {
            return None;
        };
        self.assembly.field_rva_data(*token).map(Box::from)
    }

    fn field_is_init_only(&self, operand: &Operand) -> bool {
        let Operand::Token(token) = operand else {
            return false;
        };
        token.table() == table::FIELD
            && self.assembly.type_defs().any(|type_def| {
                type_def
                    .fields()
                    .any(|field| field.token() == *token && field.is_init_only())
            })
    }

    fn array_length_method(&self, operand: &Operand) -> Option<Box<str>> {
        let Operand::Token(token) = operand else {
            return None;
        };
        self.type_home(self.assembly, self.type_token_of(*token)?)?;
        self.symbol_of_a_referenced_method(*token)
    }

    fn user_string(&self, operand: &Operand) -> Option<Box<[u16]>> {
        if let Some(activation::Substitution::Message(message)) = self.activation.as_deref() {
            return Some(message.clone());
        }
        let Operand::Token(token) = operand else {
            return None;
        };
        let raw = self.assembly.image().user_strings().get(token.row()).ok()?;
        Some(decode_user_string(raw).into_boxed_slice())
    }

    fn field_offset(&self, operand: &Operand) -> Option<u32> {
        let Operand::Token(token) = operand else {
            return None;
        };
        match token.table() {
            table::MEMBER_REF => {
                let member = self.assembly.member_ref(token.row())?;
                if !member.is_field() {
                    return None;
                }
                if member.parent().table() == table::TYPE_SPEC {
                    let (owner, type_def, arguments) = self.instantiated_parent(member.parent())?;
                    let name = member.name()?;
                    let index = type_def
                        .fields()
                        .filter(|field| !field.is_static())
                        .position(|field| field.name() == Some(name))?;
                    let arguments = self.laid_out_spec_arguments(member.parent(), &arguments)?;
                    let layout = self.instantiated_layout(owner, type_def, &arguments)?;
                    return Some(
                        self.class_block_start(owner, type_def, &arguments)?
                            + *layout.field_offsets.get(index)?,
                    );
                }
                let field_name = member.name()?;
                let (_, owner, type_def) = self.reference_type_of(self.assembly, member.parent())?;
                let field = type_def
                    .fields()
                    .find(|f| f.name() == Some(field_name))
                    .filter(|f| !f.is_static())?;
                let block = self.own_block_field_offset(owner, type_def, field.token())?;
                Some(self.class_block_start(owner, type_def, &[])? + block)
            }
            _ => {
                let declaring = self
                    .assembly
                    .type_defs()
                    .find(|type_def| type_def.fields().any(|field| field.token() == *token))?;
                let block = match self.own_block_field_offset(self.assembly, declaring, *token) {
                    Some(block) => block,
                    None if !self.layout_arguments.is_empty() => {
                        let index = declaring
                            .fields()
                            .filter(|field| !field.is_static())
                            .position(|field| field.token() == *token)?;
                        let layout = self.instantiated_layout(
                            self.assembly,
                            declaring,
                            &self.layout_arguments,
                        )?;
                        *layout.field_offsets.get(index)?
                    }
                    None => return None,
                };
                Some(self.class_block_start(self.assembly, declaring, &self.layout_arguments)? + block)
            }
        }
    }

    fn is_thread_background(&self, operand: &Operand) -> bool {
        matches!(operand, Operand::Token(token) if Some(*token) == self.background_field)
    }

    fn field_type(&self, operand: &Operand) -> Option<MirType> {
        let Operand::Token(token) = operand else {
            return None;
        };
        self.slot_type(&self.closed_field_sig(*token)?)
    }

    fn unmovable_field(&self, operand: &Operand) -> Option<(String, String)> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let sig = self.closed_field_sig(*token)?;
        let structure = match &sig {
            SigType::ValueType(_) => true,
            SigType::GenericInst { definition, .. } => matches!(**definition, SigType::ValueType(_)),
            _ => false,
        };
        if !structure || self.slot_type(&sig).is_some() {
            return None;
        }
        let (name, declaring) = match token.table() {
            table::MEMBER_REF => {
                let member = self.assembly.member_ref(token.row())?;
                (member.name()?, member.parent())
            }
            _ => self.assembly.type_defs().find_map(|type_def| {
                let field = type_def.fields().find(|field| field.token() == *token)?;
                Some((field.name()?, type_def.token()))
            })?,
        };
        let declaring = if declaring.table() == table::TYPE_SPEC {
            self.spelled_spec(declaring)?
        } else {
            let (namespace, name) = self.assembly.type_token_full_name(declaring)?;
            String::from(qualified_type_name(&namespace, &name))
        };
        let spelled = crate::generics::spell_sig(self.assembly, &sig)
            .unwrap_or_else(|| String::from("a structure"));
        Some((alloc::format!("{declaring}::{name}"), spelled))
    }

    fn field_narrow(&self, operand: &Operand) -> Option<lamella_ir::ConvKind> {
        let Operand::Token(token) = operand else {
            return None;
        };
        declared_narrow(
            &self.closed_field_sig(*token)?,
            self.assembly,
            self.references(),
        )
    }

    fn array_cast_test(&self, operand: &Operand) -> Option<ArrayCastTest> {
        let Operand::Token(token) = operand else { return None };
        let open = self.assembly.type_spec_signature(*token)?;
        let closed = self.closed_spec_signature(*token)?;
        self.array_test_under_arguments(&open, &closed)
    }

    fn vector_interface_test(&self, operand: &Operand) -> Option<ArrayCastTest> {
        let Operand::Token(token) = operand else { return None };
        let target = self.type_token_of(*token)?;
        if target.table() != table::TYPE_SPEC {
            return None;
        }
        self.vector_shape(
            &self.assembly.type_spec_signature(target)?,
            &self.closed_spec_signature(target)?,
        )
    }

    fn primitive_sizeof(&self, operand: &Operand) -> Option<u32> {
        let Operand::Token(token) = operand else {
            return None;
        };
        if token.table() == table::TYPE_SPEC {
            // All pointer types have the same size, including void* and pointers to pointers
            // (ECMA-334 2nd ed 25.2, Pointer types). Read the whole signature so a pointer
            // prefix alone cannot turn a malformed operand into a size.
            let row = self.assembly.tables().row(table::TYPE_SPEC, token.row())?;
            let blob = self.assembly.image().blob().get(row.raw(0)).ok()?;
            let mut reader = lamella_metadata::Reader::new(blob);
            let signature = lamella_metadata::signature::read_type(&mut reader).ok()?;
            let SigType::Pointer(mut referent) = signature else {
                return None;
            };
            while let SigType::Pointer(inner) = *referent {
                referent = inner;
            }
            match *referent {
                SigType::ByRef(_) | SigType::TypedByRef => return None,
                SigType::Class(t) | SigType::ValueType(t) => {
                    self.assembly.type_token_name(t)?;
                }
                _ => {}
            }
            return reader.is_empty().then_some(TargetLayout::ilp32().pointer_size);
        }
        let name = self.assembly.type_token_name(*token)?;
        if name.namespace != "System" {
            return None;
        }
        Some(match name.name {
            "Boolean" | "SByte" | "Byte" => 1,
            "Int16" | "UInt16" | "Char" => 2,
            "Int32" | "UInt32" | "Single" => 4,
            "Int64" | "UInt64" | "Double" => 8,
            "IntPtr" | "UIntPtr" => TargetLayout::ilp32().pointer_size,
            _ => return None,
        })
    }

    fn value_type_cell(&self, operand: &Operand) -> Option<(u32, lamella_ir::RefWords, u32)> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let layout = self
            .assembly
            .value_type_layout(*token, &TargetLayout::ilp32())
            .ok()?;
        if let Some(size) = self
            .assembly
            .type_token_name(*token)
            .and_then(|name| native_int_size(name.namespace, name.name))
        {
            return Some((size, ref_words_of(&[])?, size));
        }
        Some((layout.size, ref_words_of(&layout.reference_offsets)?, layout.alignment))
    }

    fn unaligned_value(&self, body: &lamella_cil::MethodBodyImage) -> Option<String> {
        self.unaligned_in_body(body)
    }

    fn unlaid_field(&self, operand: &Operand) -> Option<(String, String)> {
        let Operand::Token(token) = operand else {
            return None;
        };
        match token.table() {
            table::MEMBER_REF => {
                let parent = self.assembly.member_ref(token.row())?.parent();
                match parent.table() {
                    table::TYPE_SPEC => {
                        let (owner, type_def, arguments) = self.instantiated_parent(parent)?;
                        let arguments = self.laid_out_spec_arguments(parent, &arguments)?;
                        self.unlaid_chain_field(owner, type_def, &arguments)
                    }
                    table::TYPE_DEF => self.unlaid_chain_field(
                        self.assembly,
                        self.assembly.type_def(parent.row())?,
                        &[],
                    ),
                    _ => {
                        let (_, owner, type_def) = self.reference_type_of(self.assembly, parent)?;
                        self.unlaid_chain_field(owner, type_def, &[])
                    }
                }
            }
            table::METHOD_DEF => {
                let type_token = self.type_token_of(*token)?;
                self.unlaid_chain_field(
                    self.assembly,
                    self.assembly.type_def(type_token.row())?,
                    &[],
                )
            }
            table::FIELD => {
                let declaring = self
                    .assembly
                    .type_defs()
                    .find(|type_def| type_def.fields().any(|field| field.token() == *token))?;
                let arguments: &[SigType] = if is_generic_definition(self.assembly, &declaring) {
                    &self.layout_arguments
                } else {
                    &[]
                };
                self.unlaid_chain_field(self.assembly, declaring, arguments)
            }
            _ => None,
        }
    }

    fn field_on_reference_type(&self, operand: &Operand) -> bool {
        let Operand::Token(token) = operand else {
            return false;
        };
        if token.table() == table::MEMBER_REF
            && let Some(member) = self.assembly.member_ref(token.row())
            && member.parent().table() == table::TYPE_SPEC
        {
            return self
                .assembly
                .type_spec_signature(member.parent())
                .is_some_and(|sig| is_reference_signature(&sig));
        }
        let declaring = match token.table() {
            table::MEMBER_REF => self
                .assembly
                .member_ref(token.row())
                .map(|m| m.parent())
                .and_then(|parent| match parent.table() {
                    table::TYPE_DEF => Some((self.assembly, self.assembly.type_def(parent.row())?)),
                    table::TYPE_REF => self
                        .reference_type_of(self.assembly, parent)
                        .map(|(_, owner, type_def)| (owner, type_def)),
                    _ => None,
                }),
            table::FIELD => self
                .assembly
                .type_defs()
                .find(|type_def| type_def.fields().any(|field| field.token() == *token))
                .map(|type_def| (self.assembly, type_def)),
            _ => None,
        };
        let Some((owner, type_def)) = declaring else {
            return false;
        };
        !owner.type_token_name(type_def.extends()).is_some_and(|name| {
            name.namespace == "System" && matches!(name.name, "ValueType" | "Enum")
        })
    }

    fn newobj_value_type(&self, operand: &Operand) -> Option<MirType> {
        if let Some(ctor) = self.activation_constructor(operand) {
            return ctor.value_type;
        }
        let Operand::Token(token) = operand else {
            return None;
        };
        if token.table() == table::MEMBER_REF
            && let Some(member) = self.assembly.member_ref(token.row())
            && member.parent().table() == table::TYPE_SPEC
        {
            let open = self.assembly.type_spec_signature(member.parent())?;
            if !crate::generics::is_value_type_instantiation(&open) {
                return None;
            }
            let closed = self.apply_instantiation(&open)?;
            return instantiated_value_type_slot_across(
                &closed,
                self.assembly,
                self.argument_assembly,
                self.argument_world_references(),
                &TargetLayout::ilp32(),
            );
        }
        let (ordinal, owner, type_def) = self.method_home(self.assembly, *token)?;
        let handle = match ordinal {
            Some(ordinal) => reference_handle(ordinal, type_def.token().0),
            None => TypeHandle(type_def.token().0),
        };
        if !type_def.is_value_type() {
            return None;
        }
        if let Some(size) = type_def.name().and_then(|name| native_int_size(name.namespace, name.name)) {
            return Some(MirType::ValueType {
                handle,
                size,
                refs: ref_words_of(&[])?,
                align: 4,
            });
        }
        let layout = owner
            .value_type_layout(type_def.token(), &TargetLayout::ilp32())
            .ok()?;
        Some(MirType::ValueType {
            handle,
            size: layout.size,
            refs: ref_words_of(&layout.reference_offsets)?,
            align: layout.alignment,
        })
    }

    fn newobj_scalar(&self, operand: &Operand) -> Option<MirType> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let (_, _, type_def) = self.method_home(self.assembly, *token)?;
        let name = type_def.name()?;
        (type_def.is_value_type() && is_native_int_struct(name.namespace, name.name)).then_some(MirType::NativeInt)
    }

    fn newobj_reference_layout(&self, operand: &Operand) -> Option<ReferenceLayout> {
        if let Some(ctor) = self.activation_constructor(operand) {
            return ctor.layout.clone();
        }
        let Operand::Token(token) = operand else {
            return None;
        };
        if token.table() == table::MEMBER_REF
            && let Some(member) = self.assembly.member_ref(token.row())
            && member.parent().table() == table::TYPE_SPEC
        {
            return self.instantiated_reference_layout(member.parent());
        }
        let (ordinal, owner, type_def) = self.method_home(self.assembly, *token)?;
        let mut layout = self.reference_layout_of(owner, type_def)?;
        if let Some(ordinal) = ordinal {
            layout.handle = reference_handle(ordinal, type_def.token().0);
        }
        // A native throw carries the actual exception object. Here the
        // constructor names its class directly, even in a generic body
        // such as Nullable<T>.Value. No part of that name comes from T.
        // Qualify the descriptor in the caller's reference list and mark
        // it so rebase_identities keeps that proven identity.
        if let Some(body_owner) = &self.reference_owner
            && self.carries_exception_objects()
            && self.exception_tag(operand).is_some()
        {
            let caller = rebased_handle(layout.handle, body_owner.ordinal)?;
            layout.handle = TypeHandle(caller.0 | ARGUMENT_WORLD_BIT);
        }
        Some(layout)
    }

    fn newobj_delegate(&self, operand: &Operand) -> Option<ReferenceLayout> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let (ordinal, _, type_def, arguments) = self.delegate_member_owner(*token)?;
        // All delegate types share a payload layout. The descriptor identifies the concrete
        // type, including its type arguments, for equality, casts and virtual calls.
        let handle = if arguments.is_empty() {
            match ordinal {
                Some(ordinal) => reference_handle(ordinal, type_def.token().0),
                None => TypeHandle(type_def.token().0),
            }
        } else {
            let spec = self.assembly.member_ref(token.row())?.parent();
            crate::generics::instantiation_handle(&self.closed_instantiation_name(spec)?)
        };
        Some(ReferenceLayout {
            handle,
            size: crate::cil::DELEGATE_SIZE,
            reference_offsets: alloc::vec![
                crate::cil::DELEGATE_TARGET_OFFSET,
                crate::cil::DELEGATE_INVOCATION_LIST_OFFSET,
            ],
        })
    }

    fn delegate_binds_receiver(&self, method: &Operand, constructor: &Operand) -> bool {
        self.resolve(method)
            .is_some_and(|target| target.has_this && self.binds_an_argument(&target, constructor))
    }

    fn delegate_binds_first_argument(&self, method: &Operand, constructor: &Operand) -> bool {
        self.resolve(method)
            .is_some_and(|target| !target.has_this && self.binds_an_argument(&target, constructor))
    }

    fn delegate_allocation(&self, operand: &Operand) -> Result<Option<ReferenceLayout>, crate::cil::CilError> {
        let layout = self.newobj_delegate(operand);
        if let Some(layout) = &layout
            && layout.handle.0 >> 24 == crate::generics::INSTANTIATION_HANDLE_TABLE
        {
            let Operand::Token(token) = operand else { return Err(crate::cil::CilError::BadOperand) };
            let name = self.assembly.member_ref(token.row())
                .and_then(|member| self.closed_instantiation_name(member.parent()))
                .ok_or(crate::cil::CilError::BadOperand)?;
            if !self.mono.bodies().iter().any(|body| body.instantiation.as_ref() == name) {
                return Err(crate::cil::CilError::UnresolvedCall);
            }
        }
        Ok(layout)
    }

    fn newobj_string_ctor(&self, operand: &Operand) -> Option<StringCtorForm> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let method = self.method_owners.resolve_method(*token)?;
        if method.name != Some(".ctor") {
            return None;
        }
        let declaring = method.declaring_type?;
        if (declaring.namespace, declaring.name) != ("System", "String") {
            return None;
        }
        string_ctor_form(&method.signature?.parameters)
    }

    fn static_calli_signature(&self, operand: &Operand) -> Option<(usize, Option<MirType>)> {
        let Operand::Token(token) = operand else { return None };
        if token.table() != table::STAND_ALONE_SIG {
            return None;
        }
        let row = self.assembly.tables().row(table::STAND_ALONE_SIG, token.row())?;
        let bytes = self.assembly.image().blob().get(row.raw(0)).ok()?;
        // Only the default managed calling convention with no receiver
        // uses the same argument list as a direct static call.
        if bytes.first() != Some(&0) {
            return None;
        }
        let sig = lamella_metadata::parse_method(bytes).ok()?;
        if sig.sentinel_index.is_some() || !sig.required_modifiers.is_empty() {
            return None;
        }
        let slot = |ty| self.slot_type(&self.apply_instantiation(ty)?);
        for parameter in &sig.parameters {
            slot(parameter)?;
        }
        let result = match sig.return_type {
            SigType::Void => None,
            ref ty => Some(slot(ty)?),
        };
        Some((sig.parameters.len(), result))
    }

    fn delegate_invoke_args(&self, operand: &Operand) -> Option<(usize, Option<MirType>)> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let method = self.method_owners.resolve_method(*token)?;
        if method.name != Some("Invoke") {
            return None;
        }
        let (_, _, _, type_arguments) = self.delegate_member_owner(*token)?;
        let sig = method.signature?;
        let result_type = if sig.return_type == SigType::Void {
            None
        } else {
            let closed = match type_arguments.is_empty() {
                true => Some(sig.return_type.clone()),
                false => crate::generics::substitute_sig_with(&sig.return_type, &type_arguments, &[]),
            };
            let closed = closed.and_then(|ty| self.apply_instantiation(&ty));
            Some(closed.and_then(|ty| self.slot_type(&ty)).unwrap_or(MirType::I32))
        };
        Some((sig.parameters.len(), result_type))
    }

    fn pinvoke_call(&self, operand: &Operand) -> Option<PInvokeCall> {
        let Operand::Token(token) = operand else {
            return None;
        };
        if token.table() != table::METHOD_DEF {
            return None;
        }
        let import = self.assembly.pinvoke_import(token.row())?;
        let sig = self.method_owners.resolve_method(*token)?.signature?;
        let result_type = if sig.return_type == SigType::Void {
            None
        } else {
            self.slot_type(&sig.return_type)
        };
        let param_is_string = sig
            .parameters
            .iter()
            .map(|p| *p == SigType::String)
            .collect();
        let charset = match self.assembly.pinvoke_charset(token.row()) {
            Some(CharSet::Unicode) => 1,
            _ => 0,
        };
        Some(PInvokeCall {
            import: import.into(),
            param_is_string,
            result_type,
            result_is_bool: sig.return_type == SigType::Boolean,
            charset,
        })
    }

    fn array_element(&self, operand: &Operand) -> Option<ArrayElement> {
        let Operand::Token(token) = operand else {
            return None;
        };
        if token.table() == table::TYPE_SPEC {
            let open = self.assembly.type_spec_signature(*token)?;
            if let SigType::Pointer(referent) = &open {
                return Some(ArrayElement {
                    component: None,
                    handle: lamella_ir::array_handle(TypeHandle(token.0)),
                    element: None,
                    element_size: self.primitive_sizeof(operand)?,
                    element_kind: type_spec_element_kind(Some(&open)),
                    element_cast_class: self.pointer_element_class(referent),
                });
            }
            let closed = crate::generics::substitute_sig_with(
                &open, &self.type_arguments, &self.method_arguments,
            );
            match closed {
                Some(array @ (SigType::SzArray(_) | SigType::Array { .. })) => {
                    return self.closed_array_component(&open, &array);
                }
                Some(SigType::GenericInst { definition, .. }) if matches!(*definition, SigType::Class(_)) => {
                    // An instantiation of a variant interface or delegate is compatible with other
                    // instantiations by its variance (ECMA-335 6th ed II.9.5 and II.9.6), which an
                    // element named by one instantiation cannot express. Such an array names no
                    // element, like an array of references no row names, so a store is not refused.
                    if self.variant_generic_definition(&open, &definition) {
                        return Some(ArrayElement {
                            component: None,
                            handle: lamella_ir::synthetic_array_handle(ELEMENT_KIND_REFERENCE),
                            element: None,
                            element_size: 4,
                            element_kind: ELEMENT_KIND_REFERENCE,
                            element_cast_class: ARRAY_CAST_CLASS_NONE,
                        });
                    }
                    let spelling = self.closed_instantiation_name(*token)?;
                    let element = crate::generics::instantiation_handle(&spelling);
                    return Some(ArrayElement {
                        handle: lamella_ir::array_handle(element),
                        element: Some(element),
                        component: None,
                        element_size: 4,
                        element_kind: ELEMENT_KIND_REFERENCE,
                        element_cast_class: self.constructed_element_tag(&open, &definition, &spelling),
                    });
                }
                Some(value @ SigType::GenericInst { .. })
                    if crate::generics::is_value_type_instantiation(&value)
                        && self.argument_assembly.is_none() =>
                {
                    return self.value_instantiation_element(&value);
                }
                // In a body read out of another assembly, a type parameter closed over a generic
                // struct the caller wrote (`new T[0]` in `List<T>`, at `T = int?`) names the element
                // the caller's own array of that struct names: it is read in the caller's world,
                // and its handles keep the mark, as `closed_array_component` keeps them.
                Some(value @ SigType::GenericInst { .. })
                    if crate::generics::is_value_type_instantiation(&value)
                        && matches!(open, SigType::Var(_) | SigType::MVar(_)) =>
                {
                    let caller = MetadataResolver::new(self.argument_world())
                        .with_references(self.argument_world_references());
                    let mut element = caller.value_instantiation_element(&value)?;
                    element.handle.0 |= ARGUMENT_WORLD_BIT;
                    if let Some(handle) = &mut element.element {
                        handle.0 |= ARGUMENT_WORLD_BIT;
                    }
                    return Some(element);
                }
                _ => {}
            }
            if let Some(element) = self.substituted_array_element(*token) {
                return Some(element);
            }
            if matches!(self.closed_operand_sig(*token), Some(SigType::ValueType(_))) {
                return None;
            }
        }
        // A closed value-type instantiation has its own stride even when its operand has no type name.
        let instantiation_size = if token.table() == table::TYPE_SPEC {
            let spec = self
                .closed_operand_sig(*token)
                .or_else(|| self.assembly.type_spec_signature(*token));
            match spec {
                Some(spec) if crate::generics::is_value_type_instantiation(&spec) => {
                    match self.slot_type(&spec)? {
                        MirType::ValueType { size, .. } => Some(size),
                        _ => return None,
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        let name = self.assembly.type_token_name(*token);
        let named_value = self.names_value_type(*token);
        let primitive_size = name.and_then(|name| primitive_value_size(name.namespace, name.name));
        let element_size = if let Some(size) = primitive_size {
            size
        } else if named_value {
            // Each element occupies its complete field block, including fields from referenced
            // assemblies (ECMA-335 6th ed I.8.9.1).
            let layout = value_type_layout_across(
                self.assembly, None, *token, self.references(), &TargetLayout::ilp32(),
            )?;
            layout.size
        } else {
            instantiation_size.unwrap_or(4)
        };
        let element_kind = match name {
            Some(name) => primitive_element_kind(name.namespace, name.name).unwrap_or(
                if named_value { ELEMENT_KIND_OPAQUE } else { ELEMENT_KIND_REFERENCE },
            ),
            None => type_spec_element_kind(self.assembly.type_spec_signature(*token).as_ref()),
        };
        let element = self
            .assembly
            .type_token_name(*token)
            .map(|_| self.qualified_type_handle(*token));
        Some(ArrayElement {
            component: None,
            handle: lamella_ir::array_handle(element.unwrap_or(TypeHandle(token.0))),
            element,
            element_size,
            element_kind,
            element_cast_class: array_element_cast_class(self.assembly, *token, self.references())
                .map(u32::from)
                .or_else(|| interface_tag_of_token(self.assembly, &self.references, *token, None))
                .unwrap_or(ARRAY_CAST_CLASS_NONE),
        })
    }

    fn array_2d_op(&self, operand: &Operand) -> Option<Array2DOp> {
        let Operand::Token(token) = operand else {
            return None;
        };
        if token.table() != table::MEMBER_REF {
            return None;
        }
        let member = self.assembly.member_ref(token.row())?;
        let parent = member.parent();
        let open = self.assembly.type_spec_signature(parent)?;
        let SigType::Array { ref element, rank } = open else {
            return None;
        };
        if rank != 2 {
            return None;
        }
        let element = self.rectangular_element(element);
        let (element_size, signed) = self.rectangular_element_size(&element);
        match member.name()? {
            ".ctor" => {
                let layout = self.rectangular_allocation(parent, &open, &element, element_size)?;
                Some(Array2DOp::New {
                    handle: layout.handle,
                    element_size: layout.element_size,
                    element_kind: layout.element_kind,
                    element: layout.element,
                    component: layout.component,
                    element_cast_class: layout.element_cast_class,
                })
            }
            "Get" => Some(Array2DOp::Get {
                element_size,
                signed,
                element_type: self.slot_type(&element).unwrap_or(MirType::I32),
            }),
            "Set" => Some(Array2DOp::Set {
                element_size,
                element_type: self.slot_type(&element).unwrap_or(MirType::I32),
            }),
            "Address" => Some(Array2DOp::Address { element_size }),
            _ => None,
        }
    }

    fn array_md_op(&self, operand: &Operand) -> Option<ArrayMDOp> {
        let Operand::Token(token) = operand else {
            return None;
        };
        if token.table() != table::MEMBER_REF {
            return None;
        }
        let member = self.assembly.member_ref(token.row())?;
        let parent = member.parent();
        let open = self.assembly.type_spec_signature(parent)?;
        let SigType::Array { ref element, rank } = open else {
            return None;
        };
        if rank < 3 {
            return None;
        }
        let rank = rank as usize;
        let element = self.rectangular_element(element);
        let (element_size, signed) = self.rectangular_element_size(&element);
        match member.name()? {
            ".ctor" => {
                let layout = self.rectangular_allocation(parent, &open, &element, element_size)?;
                Some(ArrayMDOp::New {
                    handle: layout.handle,
                    element_size: layout.element_size,
                    element_kind: layout.element_kind,
                    element: layout.element,
                    component: layout.component,
                    element_cast_class: layout.element_cast_class,
                    rank,
                })
            }
            "Get" => Some(ArrayMDOp::Get {
                element_size,
                signed,
                element_type: self.slot_type(&element).unwrap_or(MirType::I32),
                rank,
            }),
            "Set" => Some(ArrayMDOp::Set {
                element_size,
                element_type: self.slot_type(&element).unwrap_or(MirType::I32),
                rank,
            }),
            "Address" => Some(ArrayMDOp::Address { element_size, rank }),
            _ => None,
        }
    }

    fn static_field_offset(&self, operand: &Operand) -> Option<(StaticOwner, u32)> {
        let Operand::Token(token) = operand else {
            return None;
        };
        match token.table() {
            table::FIELD => static_field_slots(self.assembly, &self.references)
                .into_iter()
                .find(|(row, _, _)| *row == token.row())
                .map(|(_, slot, _)| {
                    let owner = self
                        .reference_owner
                        .as_ref()
                        .map_or(StaticOwner::Own, |o| StaticOwner::Reference(o.ordinal));
                    (owner, slot * 4)
                }),
            table::MEMBER_REF
                if self
                    .assembly
                    .member_ref(token.row())
                    .is_some_and(|m| m.is_field() && m.parent().table() == table::TYPE_SPEC) =>
            {
                let member = self.assembly.member_ref(token.row())?;
                let name = self.closed_instantiation_name(member.parent())?;
                let field_name = member.name()?;
                let (place, slot) = constructed_static_place(
                    self.argument_world(),
                    &self.mono,
                    &name,
                    field_name,
                    self.argument_world_references(),
                )?;
                Some((StaticOwner::Constructed(place), slot * 4))
            }
            table::MEMBER_REF => {
                let member = self.assembly.member_ref(token.row())?;
                if !member.is_field() {
                    return None;
                }
                let field_name = member.name()?;
                let (ordinal, owner, type_def) =
                    self.reference_type_of(self.assembly, member.parent())?;
                let field_row = type_def
                    .fields()
                    .find(|f| f.name() == Some(field_name))?
                    .token()
                    .row();
                let slot = static_field_slots(owner, &self.references[..usize::from(ordinal)])
                    .into_iter()
                    .find(|(row, _, _)| *row == field_row)
                    .map(|(_, slot, _)| slot)?;
                Some((StaticOwner::Reference(u8::try_from(ordinal).ok()?), slot * 4))
            }
            _ => None,
        }
    }

    fn type_init_thunk(
        &self,
        operand: &Operand,
        trigger: crate::cil::InitTrigger,
    ) -> Option<crate::cil::TypeInitThunk> {
        use crate::cil::{InitTrigger, TypeInitThunk};
        if trigger == InitTrigger::Method && let Some(ctor) = self.activation_constructor(operand) {
            return ctor.initializer.clone();
        }
        let Operand::Token(token) = operand else {
            return None;
        };
        let token = &if trigger == InitTrigger::Method && token.table() == table::METHOD_SPEC {
            self.assembly.method_spec_method(*token)?
        } else {
            *token
        };
        // Substitute the constrained type parameter before selecting its initializer (ECMA-335
        // 4th ed II.9). A named struct uses a VALUETYPE signature, distinct from a GENERICINST
        // signature (II.23.2.12), and needs the named type's thunk.
        if trigger == InitTrigger::ValueTypeCall {
            if let Some(SigType::ValueType(named)) = self.closed_type_parameter(*token) {
                return self.argument_type_init_thunk(named);
            }
        }
        if let Some(spec) = self.instantiation_named(*token, trigger) {
            if trigger != InitTrigger::StaticField && self.instantiates_before_field_init(spec) {
                return None;
            }
            let name = self.closed_instantiation_name(spec)?;
            return self.closed_type_init_thunk(&name);
        }
        let named = match trigger {
            InitTrigger::StaticField => match token.table() {
                table::FIELD => NamedType::Own(
                    self.assembly
                        .type_defs()
                        .find(|td| td.fields().any(|f| f.token().row() == token.row()))?
                        .token()
                        .row(),
                ),
                table::MEMBER_REF => {
                    let member = self.assembly.member_ref(token.row())?;
                    if !member.is_field() {
                        return None;
                    }
                    let (_, owner, type_def) =
                        self.reference_type_of(self.assembly, member.parent())?;
                    NamedType::Reference(owner, type_def)
                }
                _ => return None,
            },
            InitTrigger::Method => {
                let resolved = self.method_owners.resolve_method(*token)?;
                let is_ctor = resolved.name == Some(".ctor");
                let is_static = if token.table() == table::METHOD_DEF {
                    self.assembly.method(token.row()).is_some_and(|m| m.is_static())
                } else {
                    resolved.signature.as_ref().is_some_and(|sig| !sig.has_this)
                };
                if !is_ctor && !is_static {
                    return None;
                }
                match self.method_home(self.assembly, *token)? {
                    (None, _, type_def) => NamedType::Own(type_def.token().row()),
                    (Some(_), owner, type_def) => NamedType::Reference(owner, type_def),
                }
            }
            InitTrigger::ValueTypeCall => match token.table() {
                table::TYPE_DEF => NamedType::Own(self.assembly.type_def(token.row())?.token().row()),
                table::TYPE_REF => {
                    let (_, owner, type_def) = self.reference_type_of(self.assembly, *token)?;
                    NamedType::Reference(owner, type_def)
                }
                _ => return None,
            },
        };
        // Only an access to a static field needs the initializer of a type that is marked
        // `beforefieldinit` (ECMA-335 6th ed II.10.5.3.1). To run it earlier is allowed. But where
        // it runs on another thread, a method that uses no static field would wait for its end, and
        // the initializer may be waiting for that very method.
        if trigger != InitTrigger::StaticField {
            let relaxed = match &named {
                NamedType::Own(row) => self.assembly.type_def(*row).is_some_and(|ty| ty.is_before_field_init()),
                NamedType::Reference(_, type_def) => type_def.is_before_field_init(),
            };
            if relaxed {
                return None;
            }
        }
        match named {
            NamedType::Own(row) if self.reference_owner.is_some() => {
                let type_def = self.assembly.type_def(row)?;
                cross_assembly_type_init(self.assembly, &type_def)
                    .map(|(_, symbol)| TypeInitThunk::Extern(symbol))
            }
            NamedType::Own(row) => self
                .type_init_thunks
                .iter()
                .find(|(type_row, _)| *type_row == row)
                .map(|(_, index)| TypeInitThunk::Local(*index)),
            NamedType::Reference(owner, type_def) => cross_assembly_type_init(owner, &type_def)
                .map(|(_, symbol)| TypeInitThunk::Extern(symbol)),
        }
    }

    fn is_local_runtime_method(&self, operand: &Operand) -> bool {
        matches!(operand, Operand::Token(token) if token.table() == table::METHOD_DEF
            && self.assembly.is_runtime_provided(*token))
    }

    fn exception_tests(&self) -> Option<&crate::cil::ExceptionTests> {
        self.exception_tests.as_deref()
    }

    fn carries_exception_objects(&self) -> bool {
        // A native program supplies the shared catch matchers. Its libraries
        // use the same payload format even when they have no catches.
        self.catch_matchers || self.linked_library
    }

    fn can_omit_exception_ctor(&self, operand: &Operand) -> bool {
        // Check the body of the parameterless core library constructor.
        // Even a parameterless constructor on a subclass can publish its
        // receiver, change shared state or throw a different exception.
        let Operand::Token(token) = operand else { return false };
        let Some((_, owner, ty)) = self.method_home(self.assembly, *token) else { return false };
        if !owner.is_core_library()
            || ty.name().is_none_or(|n| (n.namespace, n.name) != ("System", "Exception"))
            || !self.method_owners.resolve_method(*token).is_some_and(|m| {
                m.name == Some(".ctor") && m.signature.is_some_and(|s| s.has_this && s.parameters.is_empty())
            })
        {
            return false;
        }
        let Some(body) = ty.methods().find(|m| {
            m.name() == Some(".ctor") && m.signature().is_some_and(|s| s.has_this && s.parameters.is_empty())
        }).and_then(|m| m.body()) else { return false };
        let mut code = body.code.iter().filter(|inst| inst.opcode != Opcode::Nop);
        let Some(first) = code.next() else { return false };
        if first.opcode == Opcode::Ret {
            return code.next().is_none();
        }
        argument_slot(first) == Some(0)
            && code.next().is_some_and(|inst| {
                matches!(inst.operand, Operand::Token(base) if inst.opcode == Opcode::Call
                    && owner.resolve_method(base).is_some_and(|m| is_noop_base_ctor(&m)))
            })
            && code.next().is_some_and(|inst| inst.opcode == Opcode::Ret)
            && code.next().is_none()
    }

    fn exception_tag(&self, operand: &Operand) -> Option<u32> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let type_token = self.type_token_of(*token)?;
        // A constructed exception uses the tag of its closed type.
        if let Some(tag) = self.instantiation_exception_tag(type_token) {
            return Some(tag);
        }
        if !self.is_exception_type(type_token) {
            return None;
        }
        let tag = self.assembly.exception_tag(type_token);
        (tag != 0).then_some(tag)
    }

    fn is_catch_all_type(&self, operand: &Operand) -> bool {
        let Operand::Token(token) = operand else {
            return false;
        };
        if let Some(SigType::Class(target)) = self.closed_type_parameter(*token) {
            let caller = self.argument_world();
            let refs = self.argument_world_references();
            return has_core_type_scope(caller, target, refs)
                && resolve_generic_definition(caller, target, refs).is_some_and(|(owner, class)| {
                    owner.is_core_library() && class.name().is_some_and(|n| (n.namespace, n.name) == ("System", "Exception"))
                });
        }
        self.type_token_of(*token)
            .and_then(|type_token| self.assembly.type_token_name(type_token))
            .is_some_and(|name| {
                name.namespace == "System" && matches!(name.name, "Exception" | "Object")
            })
    }

    fn builtin_exception_tag(&self, namespace: &str, name: &str) -> Option<u32> {
        Some(exception_tag_for_name(namespace, name))
    }

    fn subtype_tags(&self, operand: &Operand) -> Vec<u32> {
        let Operand::Token(token) = operand else {
            return Vec::new();
        };
        let Some(catch_token) = self.type_token_of(*token) else {
            return Vec::new();
        };
        if let Some(argument) = self.closed_type_parameter(catch_token) {
            let Some((target, class)) = self.catch_argument(&argument) else { return Vec::new() };
            // Shared matchers are emitted from the original clauses. Only the
            // specialized body knows T, so compare its full list here.
            if let CatchClass::Constructed(name) = &class {
                return self.matching_tags(exception_tag_for_name("", name), class);
            }
            let caller = self.argument_world();
            let tags = self.matching_tags(caller.exception_tag(target), class);
            return Self::with_fault_tags(caller, target, tags);
        }
        if let Some(tag) = self.instantiation_exception_tag(catch_token) {
            let mut tags = alloc::vec![tag];
            let Some(catch_spelling) = self.spelled_spec(catch_token) else {
                return tags;
            };
            for type_def in self.assembly.type_defs() {
                if !self.chain_reaches_instantiation(self.assembly, type_def, &[], &catch_spelling) {
                    continue;
                }
                let subtype_tag = self.assembly.exception_tag(type_def.token());
                if subtype_tag != 0 && !tags.contains(&subtype_tag) {
                    tags.push(subtype_tag);
                }
            }
            for name in self.planned_below(&catch_spelling) {
                let subtype_tag = exception_tag_for_name("", name);
                if subtype_tag != 0 && !tags.contains(&subtype_tag) {
                    tags.push(subtype_tag);
                }
            }
            for (library, type_def) in self.library_classes() {
                if self.chain_reaches_instantiation(library, type_def, &[], &catch_spelling) {
                    let subtype_tag = library.exception_tag(type_def.token());
                    if subtype_tag != 0 && !tags.contains(&subtype_tag) {
                        tags.push(subtype_tag);
                    }
                }
            }
            for tag in self.library_exception_tags(Some(&catch_spelling), None) {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
            return tags;
        }
        if self.assembly.type_token_name(catch_token).is_none() {
            return Vec::new();
        }
        let mut tags = Vec::new();
        tags.push(self.assembly.exception_tag(catch_token));
        for type_def in self.assembly.type_defs() {
            let mut current = type_def.extends();
            for _ in 0..64 {
                if current.row() == 0 {
                    break;
                }
                if current.table() == table::TYPE_SPEC {
                    let Some(definition) = generic_base_definition(self.assembly, current) else {
                        break;
                    };
                    current = definition;
                    continue;
                }
                if self.assembly.type_token_name(current).is_none() {
                    break;
                }
                if self.same_type(current, catch_token) {
                    let tag = self.assembly.exception_tag(type_def.token());
                    if tag != 0 && !tags.contains(&tag) {
                        tags.push(tag);
                    }
                    break;
                }
                if current.table() != table::TYPE_DEF {
                    break;
                }
                let Some(base_def) = self.assembly.type_def(current.row()) else {
                    break;
                };
                current = base_def.extends();
            }
        }
        if let Some((_, catch_owner, catch_definition)) = self.type_home(self.assembly, catch_token) {
            for (library, type_def) in self.library_classes() {
                let below = self.class_chain_in_the_module(library, type_def, &[]).split_last().is_some_and(|(_, bases)| {
                    bases.iter().any(|link| {
                        core::ptr::eq(link.assembly, catch_owner) && link.type_def.token() == catch_definition.token()
                    })
                });
                let tag = library.exception_tag(type_def.token());
                if below && tag != 0 && !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
            for name in self.planned_below_class(catch_owner, catch_definition) {
                let tag = exception_tag_for_name("", name);
                if tag != 0 && !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
            for tag in self.library_exception_tags(None, Some((catch_owner, catch_definition.token().row()))) {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
        }
        Self::with_fault_tags(self.assembly, catch_token, tags)
    }

    fn exception_message_offset(&self) -> Option<u32> {
        let (_, owner) = self.exception_owner()?;
        let type_def = owner.find_type("System", "Exception")?;
        let field = type_def
            .fields()
            .find(|field| !field.is_static() && field.name() == Some("_message"))?;
        owner.field_offset(field.token(), &TargetLayout::ilp32())
    }

    fn exception_message_argument(&self, operand: &Operand) -> Option<u32> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let method = self.method_owners.resolve_method(*token)?;
        if method.name != Some(".ctor") {
            return None;
        }
        let parameters = method.signature?.parameters;
        if !matches!(parameters.first(), Some(SigType::String)) {
            return None;
        }
        if !self.ctor_forwards_message(self.assembly, *token, parameters.len()) {
            return None;
        }
        u32::try_from(parameters.len()).ok()
    }

    fn catch_binding_layout(&self, operand: &Operand) -> Option<ReferenceLayout> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let target = self.type_token_of(*token)?;
        if target.table() == table::TYPE_SPEC {
            let (owner, type_def, _) = self.instantiated_parent(target)?;
            if !core::ptr::eq(owner, self.assembly) || !self.is_exception_type(type_def.token()) {
                return None;
            }
            return self.instantiated_reference_layout(target);
        }
        if !self.is_exception_type(target) {
            return None;
        }
        if target.table() == table::TYPE_DEF {
            let type_def = self.assembly.type_def(target.row())?;
            return self.reference_layout_of(self.assembly, type_def);
        }
        let (ordinal, reference, type_def) = self.reference_type_of(self.assembly, target)?;
        let mut layout = self.reference_layout_of(reference, type_def)?;
        layout.handle = reference_handle(ordinal, type_def.token().0);
        Some(layout)
    }

    fn cast_subtype_handles(&self, operand: &Operand) -> Vec<TypeHandle> {
        let Operand::Token(token) = operand else {
            return Vec::new();
        };
        let Some(target) = self.type_token_of(*token) else {
            return Vec::new();
        };
        if target.table() == table::TYPE_SPEC {
            return self.constructed_cast_subtype_handles(target);
        }
        if self.assembly.type_token_name(target).is_none() {
            return Vec::new();
        }
        let mut handles = Vec::new();
        handles.push(self.qualified_type_handle(target));
        for type_def in self.descriptor_type_defs() {
            let mut current = type_def.extends();
            for _ in 0..64 {
                if current.row() == 0 {
                    break;
                }
                if current.table() == table::TYPE_SPEC {
                    let Some(definition) = generic_base_definition(self.assembly, current) else {
                        break;
                    };
                    current = definition;
                    continue;
                }
                if self.assembly.type_token_name(current).is_none() {
                    break;
                }
                if self.same_type(current, target) {
                    let handle = TypeHandle(type_def.token().0);
                    if !handles.contains(&handle) {
                        handles.push(handle);
                    }
                    break;
                }
                if current.table() != table::TYPE_DEF {
                    break;
                }
                let Some(base_def) = self.assembly.type_def(current.row()) else {
                    break;
                };
                current = base_def.extends();
            }
        }
        if let Some((_, declaring, definition)) = self.type_home(self.assembly, target) {
            for name in self.planned_below_class(declaring, definition) {
                let handle = crate::generics::instantiation_handle(name);
                if !handles.contains(&handle) {
                    handles.push(handle);
                }
            }
        }
        handles
    }

    fn variant_marker_cast(&self, operand: &Operand) -> bool {
        let Operand::Token(token) = operand else { return false };
        let Some((owner, interface, arguments)) = self.type_token_of(*token)
            .and_then(|target| self.instantiated_parent(target)) else {
            return false;
        };
        if !interface.is_interface() || !needs_membership_tag(interface) {
            return false;
        }
        let interface_owner = interface.token().row() << 1;
        owner.generic_params().any(|(number, flags, parent, _)| {
            parent == interface_owner && flags & 3 != 0
                && arguments.get(number as usize).is_some_and(|arg| {
                    self.slot_type(arg).is_none_or(|ty| ty == MirType::ObjectRef)
                })
        })
    }

    fn cast_interface_tag(&self, operand: &Operand) -> Option<u32> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let target = self.type_token_of(*token)?;
        if target.table() == table::TYPE_SPEC {
            let (interface_assembly, interface, _) = self.instantiated_parent(target)?;
            if !interface.is_interface() {
                return None;
            }
            if needs_membership_tag(interface) {
                let open = self.assembly.type_spec_signature(target)?;
                let spelling = crate::generics::spell_sig_across_with_methods(
                    self.assembly, self.argument_world(), &open,
                    &self.type_arguments, &self.method_arguments,
                )?;
                return marker_interface_tag(interface_assembly, &spelling);
            }
            let identity = InterfaceIdentity::Spelled(self.closed_target_spelling(target)?);
            let spelled = identity.type_name();
            return interface_type_tag(interface_assembly, &spelled, interface);
        }
        interface_tag_of_token(self.assembly, &self.references, target, None)
    }

    fn type_literal_assignability(
        &self,
        target: &Operand,
        source: &Operand,
        get_type: &Operand,
        test: &Operand,
    ) -> Option<bool> {
        let (Operand::Token(target), Operand::Token(source)) = (target, source) else { return None };
        if target.table() != table::TYPE_SPEC || source.table() != table::TYPE_SPEC {
            return None;
        }
        for (operand, name, instance) in [(get_type, "GetTypeFromHandle", false), (test, "IsAssignableFrom", true)] {
            let Operand::Token(token) = operand else { return None };
            let (owner, rid) = declared_method(self.references(), self.assembly, *token)?;
            let method = owner.method(rid)?;
            let ty = owner.method_def_owner(method.token())?.name()?;
            let signature = method.signature()?;
            if !owner.is_core_library() || (ty.namespace, ty.name) != ("System", "Type")
                || method.name() != Some(name) || signature.has_this != instance || signature.parameters.len() != 1
            {
                return None;
            }
        }
        self.implements_self_interface(*target, *source)
    }

    fn runtime_array_type(&self, operand: &Operand) -> Option<Box<(u32, ArrayElement)>> {
        let Operand::Token(token) = operand else { return None };
        self.array_literal(*token)
    }

    fn runtime_type_handle(&self, operand: &Operand) -> Option<TypeHandle> {
        let Operand::Token(token) = operand else { return None };
        match token.table() {
            table::TYPE_DEF | table::TYPE_REF => {
                // A literal TypeDef or TypeRef comes from the method's own IL.
                // No substituted argument supplied this row. Qualify it here,
                // while we still know that, and mark the caller's handle so
                // rebase_identities does not treat it as an ambiguous row.
                let handle = if token.table() == table::TYPE_DEF {
                    TypeHandle(self.assembly.type_def(token.row())?.token().0)
                } else {
                    let handle = self.qualified_type_handle(*token);
                    reference_handle_parts(handle)?;
                    handle
                };
                match &self.reference_owner {
                    Some(owner) => Some(TypeHandle(rebased_handle(handle, owner.ordinal)?.0 | ARGUMENT_WORLD_BIT)),
                    None => Some(handle),
                }
            }
            table::TYPE_SPEC => {
                if let Some(array) = self.array_literal(*token) {
                    return Some(array.1.handle);
                }
                if self.reference_owner.is_none()
                    && let Some(pointers) = self.pointer_descriptors(&self.assembly.type_spec_signature(*token)?)
                {
                    return Some(pointers.last()?.handle);
                }
                let name = match self.closed_type_parameter(*token) {
                    Some(SigType::GenericInst { .. }) => self.closed_target_spelling(*token)?,
                    Some(argument) => return self.argument_type_handle(&argument),
                    // Inside Family<T>, typeof(Family<T>) names a construction
                    // over !0, not !0 itself. Close both type and method
                    // parameters in their own image before looking it up.
                    None if (!self.type_arguments.is_empty() || !self.method_arguments.is_empty())
                        && matches!(self.assembly.type_spec_signature(*token)?, SigType::GenericInst { .. }) =>
                    {
                        self.closed_target_spelling(*token)?
                    }
                    None => self.literal_instantiation(*token)?,
                };
                let handle = crate::generics::instantiation_handle(&name);
                let described = match &self.reference_owner {
                    Some(owner) => owner.described_types.contains(&handle),
                    None => self.instantiation_descriptors().iter().any(|meta| meta.handle == handle),
                };
                described.then_some(handle)
            }
            _ => None,
        }
    }

    fn cast_target_chain(&self, operand: &Operand) -> Option<TypeHandle> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let target = self.type_token_of(*token)?;
        if target.table() == table::TYPE_DEF {
            return Some(TypeHandle(target.0));
        }
        let qualified = self.qualified_type_handle(target);
        reference_handle_parts(qualified).is_some().then_some(qualified)
    }

    fn cast_target_may_be_extended_elsewhere(&self, operand: &Operand) -> bool {
        let Operand::Token(token) = operand else {
            return false;
        };
        (self.linked_library || self.reference_owner.is_some())
            && self
                .type_token_of(*token)
                .filter(|target| target.table() == table::TYPE_DEF)
                .and_then(|target| self.assembly.type_def(target.row()))
                .is_some_and(|definition| has_types_below_elsewhere(self.assembly, definition))
    }

    fn catch_matcher(&self, operand: &Operand) -> Option<u32> {
        let Operand::Token(token) = operand else {
            return None;
        };
        if self.reference_owner.is_some() {
            return None;
        }
        if self.linked_library {
            return self.clause_matcher_tag(*token);
        }
        if !self.catch_matchers {
            return None;
        }
        self.program_clause_matcher_tag(*token)
    }

    fn constructed_cast_chain(&self, operand: &Operand) -> Option<TypeHandle> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let target = self.type_token_of(*token).filter(|target| target.table() == table::TYPE_SPEC)?;
        let exact = crate::generics::instantiation_handle(&self.closed_target_spelling(target)?);
        let handles = self.constructed_cast_subtype_handles(target);
        ((handles.len() > 1 || self.another_assembly_may_extend(target)) && handles.contains(&exact)).then_some(exact)
    }

    fn linked_unbox_kind(&self, operand: &Operand) -> Option<u8> {
        let Operand::Token(token) = operand else { return None };
        if self.linked_library {
            unbox_normal_form(self.assembly, *token, self.references())
        } else {
            None
        }
    }

    fn unbox_accepted_handles(&self, operand: &Operand) -> Vec<TypeHandle> {
        let Operand::Token(token) = operand else {
            return Vec::new();
        };
        if let Some(MirType::ValueType { handle, .. }) = self.constructed_box_type(*token) {
            return alloc::vec![handle];
        }
        let own = self.qualified_type_handle(*token);
        if let Some(closed) = self.closed_type_parameter(*token) {
            // A type parameter bound to a generic struct accepts exactly the box `boxed_layout` makes
            // of it: the instantiation's own descriptor, from the slot every reader types it by. A
            // class-library `Nullable<T>` is `nullable_layout`'s, which accepts a box of its value.
            if let SigType::GenericInst { definition, .. } = &closed
                && let SigType::ValueType(generic) = **definition
                && !is_core_nullable_definition(
                    self.argument_world(),
                    generic,
                    self.argument_world_references(),
                )
                && let Some(MirType::ValueType { handle, .. }) =
                    self.closed_operand_sig(*token).and_then(|layout| self.slot_type(&layout))
            {
                return alloc::vec![handle];
            }
            if let Some(handles) = self.unbox_accepted_closed(&closed) {
                return handles;
            }
        }
        let Some(form) = unbox_normal_form(self.assembly, *token, self.references()) else {
            return alloc::vec![own];
        };
        let mut handles = alloc::vec![own];
        for candidate in &self.box_target_tokens {
            if *candidate != *token
                && unbox_normal_form(self.assembly, *candidate, self.references()) == Some(form)
            {
                handles.push(self.qualified_type_handle(*candidate));
            }
        }
        handles.extend(
            self.resolved_box_targets
                .iter()
                .filter(|candidate| candidate.normal_form == form)
                .map(|candidate| candidate.handle),
        );
        handles.sort_unstable_by_key(|h| h.0);
        handles.dedup_by_key(|h| h.0);
        handles
    }

    fn box_is_noop(&self, operand: &Operand) -> bool {
        let Operand::Token(token) = operand else {
            return false;
        };
        if token.table() != table::TYPE_SPEC {
            return false;
        }
        let Some(signature) = self.assembly.type_spec_signature(*token) else {
            return false;
        };
        let closed = self.apply_instantiation(&signature);
        let Some(closed) = closed else {
            return false;
        };
        is_reference_signature(&closed)
    }

    fn closed_cast_target(&self, operand: &Operand) -> Option<ClosedCastTarget> {
        let Operand::Token(token) = operand else {
            return None;
        };
        match self.closed_type_parameter(*token)? {
            SigType::Object => Some(ClosedCastTarget::Anything),
            SigType::String => Some(ClosedCastTarget::Exactly(alloc::vec![self.string_type_handle()?])),
            // Only a local argument can be used as a token in this body.
            SigType::Class(named) | SigType::ValueType(named) if self.argument_assembly.is_none() => {
                Some(ClosedCastTarget::Token(named))
            }
            SigType::Class(named) => {
                if let Some(tag) = interface_tag_of_token(
                    self.argument_world(), self.argument_world_references(), named, None,
                ) {
                    return Some(ClosedCastTarget::Interface(tag));
                }
                let handle = self.argument_type_handle(&SigType::Class(named))?;
                Some(ClosedCastTarget::Chain(handle))
            }
            value @ SigType::ValueType(_) => {
                Some(ClosedCastTarget::Exactly(alloc::vec![self.argument_type_handle(&value)?]))
            }
            // An isinst test on a boxed primitive requires its own descriptor.
            // An enum with the same storage type is a different box.
            primitive if primitive_sig_name(&primitive).is_some() => {
                Some(ClosedCastTarget::Exactly(alloc::vec![self.argument_type_handle(&primitive)?]))
            }
            _ => None,
        }
    }

    fn nullable_layout(&self, operand: &Operand) -> Result<Option<NullableLayout>, CilError> {
        let Operand::Token(token) = operand else { return Ok(None) };
        if token.table() != table::TYPE_SPEC {
            return Ok(None);
        }
        let Some(open) = self.assembly.type_spec_signature(*token) else { return Ok(None) };
        let parameter = matches!(open, SigType::Var(_) | SigType::MVar(_));
        let Some(closed) = self.closed_spec_signature(*token) else { return Ok(None) };
        let SigType::GenericInst { definition, arguments } = &closed else { return Ok(None) };
        let SigType::ValueType(definition) = **definition else { return Ok(None) };
        let (world, refs) = if parameter {
            (self.argument_world(), self.argument_world_references())
        } else {
            (self.assembly, self.references())
        };
        if !world.type_token_name(definition).is_some_and(|n| (n.namespace, n.name) == ("System", "Nullable`1"))
            || !has_core_type_scope(world, definition, refs)
        {
            return Ok(None);
        }
        let [value] = arguments.as_slice() else { return Err(CilError::BadOperand) };
        if self.argument_assembly.is_some() && parameter {
            // A type parameter closed over a `Nullable<T>` the caller wrote, in a body read out of
            // another assembly (`box !0` in `ListEnumerator<T>`, at `T = int?`): it is read in the
            // caller's world, as the caller's own box of that type is, and its identities keep the
            // mark until `build::rebase_identities` removes it.
            let caller = MetadataResolver::new(world).with_references(refs);
            let mut layout =
                caller.nullable_storage(&closed, definition, value).ok_or(CilError::BadOperand)?;
            layout.boxed.handle.0 |= ARGUMENT_WORLD_BIT;
            if let MirType::ValueType { handle, .. } = &mut layout.slot {
                handle.0 |= ARGUMENT_WORLD_BIT;
            }
            return Ok(Some(layout));
        }
        if self.argument_assembly.is_some() && crate::generics::names_a_type(value) {
            return Err(CilError::BadOperand);
        }
        self.nullable_storage(&closed, definition, value).map(Some).ok_or(CilError::BadOperand)
    }

    fn boxed_layout(&self, operand: &Operand) -> Option<ReferenceLayout> {
        let Operand::Token(token) = operand else {
            return None;
        };
        if let Some(layout) = self.constructed_box_layout(*token) {
            return Some(layout);
        }
        let handle = self.qualified_type_handle(*token);
        if let Some(SigType::ValueType(named)) = self.closed_type_parameter(*token) {
            return self.argument_box_layout(named);
        }
        // A type parameter bound to a generic struct (`box !0` at `T = KeyValuePair<string, int>`)
        // boxes that instantiation, with the size, reference offsets and identity of the slot every
        // reader types it by: the layout reading, which reads the argument in the world that wrote
        // it. A box of the class library's `Nullable<T>` holds its value instead (ECMA-335 4th ed,
        // III.4.1), which `nullable_layout` answers, so one is declined here.
        if let Some(SigType::GenericInst { definition, .. }) = self.closed_type_parameter(*token)
            && let SigType::ValueType(generic) = *definition
        {
            if is_core_nullable_definition(
                self.argument_world(),
                generic,
                self.argument_world_references(),
            ) {
                return None;
            }
            let MirType::ValueType { handle, size, refs, .. } =
                self.slot_type(&self.closed_operand_sig(*token)?)?
            else {
                return None;
            };
            return Some(ReferenceLayout {
                handle,
                size,
                reference_offsets: refs.offsets().collect(),
            });
        }
        if let Some(closed) = self.closed_operand_sig(*token) {
            if let Some((namespace, name)) = primitive_sig_name(&closed) {
                let boxed = self.primitive_box_handle(namespace, name)?;
                let size = primitive_value_size(namespace, name)?;
                return Some(ReferenceLayout {
                    handle: boxed,
                    size,
                    reference_offsets: Vec::new(),
                });
            }
        }
        if let Some(size) = self
            .assembly
            .type_token_name(*token)
            .and_then(|name| primitive_value_size(name.namespace, name.name))
        {
            return Some(ReferenceLayout {
                handle,
                size,
                reference_offsets: Vec::new(),
            });
        }
        // A box contains the entire field layout, including fields declared in another assembly
        // (ECMA-335 6th ed III.4.1).
        let layout = value_type_layout_across(self.assembly, None, *token, self.references(), &TargetLayout::ilp32())?;
        Some(ReferenceLayout {
            handle,
            size: layout.size,
            reference_offsets: layout.reference_offsets,
        })
    }

    fn boxed_value_type(&self, operand: &Operand) -> Option<MirType> {
        let Operand::Token(token) = operand else {
            return None;
        };
        if let Some(ty) = self.constructed_box_type(*token) {
            return Some(ty);
        }
        if let Some(closed) = self.closed_operand_sig(*token) {
            return self.slot_type(&closed);
        }
        if let Some(name) = self.assembly.type_token_name(*token) {
            if name.namespace == "System" {
                match name.name {
                    "Boolean" | "SByte" | "Byte" | "Int16" | "UInt16" | "Char" | "Int32"
                    | "UInt32" => return Some(MirType::I32),
                    "Single" => return Some(MirType::F32),
                    "Int64" | "UInt64" => return Some(MirType::I64),
                    "Double" => return Some(MirType::F64),
                    "IntPtr" | "UIntPtr" => return Some(MirType::NativeInt),
                    _ => {}
                }
            }
        }
        // An unboxed enum is its underlying integer wherever code runs (ECMA-335 6th ed II.14.3).
        if let Some(integer) = enum_underlying(self.assembly, *token, self.references(), &TargetLayout::ilp32()) {
            return Some(integer);
        }
        let layout = value_type_layout_across(self.assembly, None, *token, self.references(), &TargetLayout::ilp32())?;
        Some(MirType::ValueType {
            handle: TypeHandle(token.0),
            size: layout.size,
            refs: ref_words_of(&layout.reference_offsets)?,
            align: layout.alignment,
        })
    }

    fn sub_word_scalar(&self, operand: &Operand) -> Option<lamella_ir::ConvKind> {
        let Operand::Token(token) = operand else {
            return None;
        };
        let sig = match self.closed_operand_sig(*token) {
            Some(closed) => closed,
            None => self
                .assembly
                .type_token_name(*token)
                .and_then(|name| primitive_sig_type(name.namespace, name.name))
                .unwrap_or(SigType::ValueType(*token)),
        };
        declared_narrow(&sig, self.assembly, self.references())
    }

    fn type_operand_mir(&self, operand: &Operand) -> Option<MirType> {
        let Operand::Token(token) = operand else {
            return None;
        };
        if let Some(closed) = self.closed_operand_sig(*token) {
            return self.slot_type(&closed);
        }
        // A value-type instantiation spelled closed already -- `initobj Pair<int>` in an ordinary
        // method, where no instantiation is in force to close it -- is the substituted value type,
        // or no answer at all. The name matches below cannot see a `TypeSpec`, and the reference
        // answer they fall through to would type a struct as one traced word.
        if token.table() == table::TYPE_SPEC
            && let Some(spec) = self.assembly.type_spec_signature(*token)
            && crate::generics::is_value_type_instantiation(&spec)
        {
            return self.slot_type(&spec);
        }
        if let Some(name) = self.assembly.type_token_name(*token) {
            if name.namespace == "System" {
                match name.name {
                    "Boolean" | "SByte" | "Byte" | "Int16" | "UInt16" | "Char" | "Int32"
                    | "UInt32" => return Some(MirType::I32),
                    "Single" => return Some(MirType::F32),
                    "Int64" | "UInt64" => return Some(MirType::I64),
                    "Double" => return Some(MirType::F64),
                    "IntPtr" | "UIntPtr" => return Some(MirType::NativeInt),
                    _ => {}
                }
            }
        }
        // Enums use their underlying stack type (ECMA-335 6th ed II.14.3). Other structs carry their
        // full layout and reference map.
        if self.names_value_type(*token) {
            return self.slot_type(&SigType::ValueType(*token));
        }
        Some(MirType::ObjectRef)
    }

    fn virtual_slot(&self, operand: &Operand) -> Option<usize> {
        let Operand::Token(token) = operand else {
            return None;
        };
        match token.table() {
            table::METHOD_DEF => {
                let type_token = self.type_token_of(*token)?;
                if type_token.table() != table::TYPE_DEF {
                    return None;
                }
                let type_def = self.assembly.type_def(type_token.row())?;
                if type_def.is_interface() {
                    return None;
                }
                let named = (self.assembly, token.row());
                self.vtable_methods(type_def)
                    .iter()
                    .position(|slot| slot.own.iter().any(|&row| same_row(row, named)))
            }
            table::MEMBER_REF => {
                let method = self.method_owners.resolve_method(*token)?;
                let signature = method.signature.as_ref()?;
                let key = param_key(
                    self.assembly,
                    signature.generic_param_count,
                    &signature.parameters,
                );
                if let Some(member) = self.assembly.member_ref(token.row())
                    && member.parent().table() == table::TYPE_SPEC
                {
                    let (owner, type_def, _) = self.instantiated_parent(member.parent())?;
                    if type_def.is_interface() {
                        return None;
                    }
                    let name = method.name?;
                    let (slots, declared_virtual) = if core::ptr::eq(owner, self.assembly) {
                        (
                            self.vtable_methods(type_def),
                            self.declared_virtual(type_def, name, &key),
                        )
                    } else {
                        (
                            reference_vtable_slots(&self.references, &self.mono, owner, type_def),
                            reference_declared_virtual(
                                &self.references,
                                owner,
                                type_def,
                                name,
                                &key,
                                0,
                                &[],
                            ),
                        )
                    };
                    return call_site_slot(&slots, name, &key, declared_virtual);
                }
                let parent = self.assembly.member_ref(token.row())?.parent();
                let (_, reference, ref_td) = self.reference_type_of(self.assembly, parent)?;
                if ref_td.is_interface() {
                    return None;
                }
                let name = method.name?;
                call_site_slot(
                    &reference_vtable_slots(&self.references, &self.mono, reference, ref_td),
                    name,
                    &key,
                    reference_declared_virtual(&self.references, reference, ref_td, name, &key, 0, &[]),
                )
            }
            table::METHOD_SPEC => match self.virtual_generic_dispatch(*token)? {
                GenericDispatch::Slot(slot) => Some(slot),
                GenericDispatch::Tag(_) => None,
            },
            _ => None,
        }
    }

    /// The declaring type of the method a `callvirt` or `ldvirtftn` names, as the handle its
    /// descriptor symbol is spelled from: an instantiation by its canonical spelling, closed under
    /// the arguments in force; this assembly's type by its token; a referenced type by the
    /// reference-owned handle. A type this resolver cannot name in any of those ways answers
    /// `None`, which keeps the slot in every descriptor -- never a guess at a name.
    fn virtual_declaring_type(&self, operand: &Operand) -> Option<TypeHandle> {
        let Operand::Token(token) = *operand else {
            return None;
        };
        let method = if token.table() == table::METHOD_SPEC {
            self.assembly.method_spec_method(token)?
        } else {
            token
        };
        let declaring = self.type_token_of(method)?;
        match declaring.table() {
            table::TYPE_SPEC => Some(crate::generics::instantiation_handle(
                &self.spelled_spec(declaring)?,
            )),
            table::TYPE_DEF if self.type_arity(declaring) == 0 => {
                Some(self.qualified_type_handle(declaring))
            }
            table::TYPE_DEF => self
                .instantiation_in_force(declaring)
                .map(|name| crate::generics::instantiation_handle(&name)),
            table::TYPE_REF => {
                let handle = self.qualified_type_handle(declaring);
                reference_handle_parts(handle).is_some().then_some(handle)
            }
            _ => None,
        }
    }

    fn array_implements(&self, tag: u32) -> bool {
        // A vector also implements generic collection methods outside the
        // shared System.Array table (ECMA-335, 6th ed., I.8.9.1).
        if self.vector_methods.binary_search(&tag).is_ok() {
            return true;
        }
        self.system_array_meta().is_none_or(|array| {
            array.itable.iter().any(|(key, entry)| *key == tag && !matches!(entry, VtableEntry::Membership))
        })
    }

    fn interface_call_tag(&self, operand: &Operand) -> Option<u32> {
        let Operand::Token(token) = operand else {
            return None;
        };
        match token.table() {
            table::METHOD_DEF => {
                let type_token = self.type_token_of(*token)?;
                if type_token.table() != table::TYPE_DEF {
                    return None;
                }
                let type_def = self.assembly.type_def(type_token.row())?;
                if !type_def.is_interface() {
                    return None;
                }
                let method = type_def.methods().find(|m| m.rid() == token.row())?;
                let name = method.name()?;
                let params = decodable_params(&method)?;
                let identity = InterfaceIdentity::named(self.assembly, type_token)?;
                interface_method_tag(self.assembly, &identity.type_name(), name, &params)
            }
            table::MEMBER_REF => {
                let member = self.assembly.member_ref(token.row())?;
                if member.parent().table() == table::TYPE_SPEC {
                    let (_, type_def, _) = self.instantiated_parent(member.parent())?;
                    if !type_def.is_interface() {
                        return None;
                    }
                    let identity =
                        InterfaceIdentity::Spelled(self.closed_target_spelling(member.parent())?);
                    let method = self.method_owners.resolve_method(*token)?;
                    let signature = method.signature.as_ref()?;
                    return interface_method_tag(
                        self.assembly,
                        &identity.type_name(),
                        method.name?,
                        &signature.parameters,
                    );
                }
                let method = self.method_owners.resolve_method(*token)?;
                let (_, owner, ref_td) = self.reference_type_of(self.assembly, member.parent())?;
                if !ref_td.is_interface() {
                    return None;
                }
                let signature = method.signature.as_ref()?;
                let identity = InterfaceIdentity::named(owner, ref_td.token())?;
                interface_method_tag(
                    self.assembly,
                    &identity.type_name(),
                    method.name?,
                    &signature.parameters,
                )
            }
            table::METHOD_SPEC => match self.virtual_generic_dispatch(*token)? {
                GenericDispatch::Tag(tag) => Some(tag),
                GenericDispatch::Slot(_) => None,
            },
            _ => None,
        }
    }

    fn constrained_implementation_unbound(&self, constrained: &Operand, method: &Operand) -> bool {
        let (Operand::Token(type_token), Operand::Token(method_token)) = (constrained, method)
        else {
            return false;
        };
        // After direct binding fails, refuse any own implementation that this guard cannot bind.
        // For the operands handled here, only an inherited method can use the boxing fallback;
        // an own implementation must receive the original byref (ECMA-335 4th ed III.2.1).
        if method_token.table() == table::METHOD_SPEC
            && self
                .closed_spec_signature(*type_token)
                .is_some_and(|ty| crate::generics::is_value_type_instantiation(&ty))
        {
            return true;
        }
        let implementation = match type_token.table() {
            table::TYPE_SPEC => self.argument_implementation(*type_token, *method_token),
            table::TYPE_DEF => self
                .assembly
                .type_def(type_token.row())
                .filter(|type_def| type_def.is_value_type())
                .map(|type_def| {
                    self.value_type_implementation(self.assembly, type_def, *method_token)
                }),
            _ => None,
        };
        matches!(
            implementation,
            Some(
                ValueTypeImplementation::Declared(..)
                    | ValueTypeImplementation::Dispatched(_)
                    | ValueTypeImplementation::Unbound
            )
        )
    }

    fn constrained_runs_own_method(&self, constrained: &Operand, method: &Operand) -> bool {
        let (Operand::Token(type_token), Operand::Token(method_token)) = (constrained, method)
        else {
            return false;
        };
        let (declaring, type_def) = match type_token.table() {
            table::TYPE_DEF => match self.assembly.type_def(type_token.row()) {
                Some(type_def) => (self.assembly, type_def),
                None => return false,
            },
            table::TYPE_REF => match self.reference_type_of(self.assembly, *type_token) {
                Some((_, owner, type_def)) => (owner, type_def),
                None => return false,
            },
            _ => return false,
        };
        // Enums declare no methods or interfaces of their own (ECMA-335 4th ed II.14.3).
        if !type_def.is_value_type() || extends_system_enum(declaring, &type_def) {
            return false;
        }
        // A struct's interface methods are its own: System.ValueType declares no interfaces
        // (ECMA-335 4th ed IV.7.1, library XML type System.ValueType).
        if self
            .interface_call_tag(&Operand::Token(*method_token))
            .is_some()
        {
            return true;
        }
        matches!(
            self.class_virtual_override(declaring, type_def, *method_token),
            Some(Some(_))
        )
    }

    fn constrained_call(&self, constrained: &Operand, method: &Operand) -> Option<CallInfo> {
        let (Operand::Token(type_token), Operand::Token(method_token)) = (constrained, method)
        else {
            return None;
        };
        if type_token.table() == table::TYPE_SPEC {
            return self
                .constrained_instantiation_call(*type_token, *method_token)
                .or_else(|| self.constrained_argument_call(*type_token, *method_token));
        }
        if type_token.table() != table::TYPE_DEF {
            return None;
        }
        let type_def = self.assembly.type_def(type_token.row())?;
        // Direct binding here requires a value type. The CLI's reference-type constrained case
        // dereferences the receiver before callvirt (ECMA-335 4th ed III.2.1).
        if !type_def.is_value_type() {
            return None;
        }
        // Use the same selection as a type parameter bound to this struct. Interface MethodImpls
        // take precedence over name matching (ECMA-335 4th ed II.12.2); a class virtual needs an
        // override of its slot (II.10.3.1). Read the result through the call site's resolution:
        // a constructed interface's signature carries its uninstantiated parameters (II.9.8).
        self.implementation_call(
            self.value_type_implementation(self.assembly, type_def, *method_token),
            *method_token,
        )
    }
}

/// The byte width and signedness of a primitive 2-D array element (a sub-word `Get` sign- or
/// zero-extends per the flag); references and unhandled element types fall back to a 4-byte slot.
fn array_element_size(element: &SigType) -> (u32, bool) {
    match element {
        SigType::I1 => (1, true),
        SigType::Boolean | SigType::U1 => (1, false),
        SigType::I2 => (2, true),
        SigType::Char | SigType::U2 => (2, false),
        SigType::I4 => (4, true),
        SigType::U4 | SigType::R4 => (4, false),
        SigType::I8 | SigType::U8 | SigType::R8 => (8, false),
        _ => (4, false),
    }
}

/// Maps a metadata [`SigType`] to the MIR type the AOT lowers it as. `None` for `void` and
/// for types the backend does not lower yet (a value type in another assembly, arrays).
///
/// The ONE-WORLD entry point: every token in `sig` is read against `assembly`, which is what every
/// ordinary body wants. [`mir_type_across`] is the same function for a body whose type ARGUMENTS
/// were written somewhere else, and this delegates to it rather than restating the mapping, so the
/// two cannot answer differently about one signature.
fn mir_type<'x>(sig: &SigType, assembly: &'x Assembly<'x>, target: &TargetLayout) -> Option<MirType> {
    mir_type_across(sig, assembly, None, &[], target)
}

/// [`mir_type`] for a signature whose ARGUMENT-DERIVED tokens belong to another assembly -- the
/// twin of `generics::spell_sig_across`, and the same rule about when it differs: with
/// `argument_world` of `None` this is `mir_type` for every signature, because nothing is marked.
///
/// `argument_world` is the assembly the type arguments were written in, and it is `Some` only for a
/// resolver [`rebased_on_reference`](MetadataResolver::rebased_on_reference) -- where `assembly` has
/// become the definition's OWNER while the arguments stayed the CALLER's.
///
/// **THE MARK RIDES THE HANDLE ONLY WHILE THE TWO WORLDS DIFFER.** A value-type slot's handle IS its
/// token, and `build::rebase_identities` respells every such handle from the owner's numbering into
/// the caller's -- which would take a row that is ALREADY the caller's and name the owner's row of
/// that number, a real unrelated type. Leaving the mark on is what lets that pass tell the two
/// apart. Where the worlds are the same there is nothing to tell apart and no rebasing to survive,
/// so the handle is the plain token and the image is the one it always was.
fn mir_type_across<'x>(
    sig: &SigType,
    assembly: &'x Assembly<'x>,
    argument_world: Option<&'x Assembly<'x>>,
    references: &[&'x Assembly<'x>],
    target: &TargetLayout,
) -> Option<MirType> {
    Some(match sig {
        SigType::Boolean
        | SigType::Char
        | SigType::I1
        | SigType::U1
        | SigType::I2
        | SigType::U2
        | SigType::I4
        | SigType::U4 => MirType::I32,
        SigType::I8 | SigType::U8 => MirType::I64,
        SigType::R4 => MirType::F32,
        SigType::R8 => MirType::F64,
        SigType::IntPtr | SigType::UIntPtr => MirType::NativeInt,
        SigType::Pointer(_) => MirType::NativeInt,
        SigType::ByRef(_) => MirType::ManagedPtr,
        SigType::Class(_) | SigType::Object | SigType::String => MirType::ObjectRef,
        SigType::SzArray(_) | SigType::Array { .. } => MirType::ObjectRef,
        SigType::GenericInst { definition, .. } if matches!(**definition, SigType::Class(_)) => {
            MirType::ObjectRef
        }
        SigType::GenericInst { definition, .. } if matches!(**definition, SigType::ValueType(_)) => {
            return instantiated_value_type_slot_across(
                sig,
                assembly,
                argument_world,
                references,
                target,
            );
        }
        SigType::ValueType(token) => match enum_underlying(assembly, *token, references, target) {
            Some(underlying) => underlying,
            None => {
                let layout =
                    value_type_layout_across(assembly, argument_world, *token, references, target)?;
                MirType::ValueType {
                    handle: qualified_handle_across(
                        assembly,
                        marked_handle_token(*token, argument_world),
                        references,
                    ),
                    size: layout.size,
                    refs: ref_words_of(&layout.reference_offsets)?,
                    align: layout.alignment,
                }
            }
        },
        _ => return None,
    })
}

/// Static fields occupy slots in metadata order, starting at [`crate::cil::RESERVED_STATIC_SLOTS`].
/// Slots 0 and 1 hold the tag and reference of the pending exception. Literal fields have
/// no runtime storage (ECMA-335 1st ed II.15.1.2, Field Contract Attributes), so a lookup
/// of their offset fails. Both [`CallResolver::static_field_offset`] and the collector's
/// root map use this layout so that the collector visits the same words the code writes.
///
/// The width predicate is [`mir_type_across`], the SAME function [`CallResolver::field_type`] types
/// the `ldsfld`/`stsfld` value with, READ WITH THE SAME REFERENCES -- so the reservation and the
/// lowering cannot disagree about a static's width. **The references are load-bearing:** without
/// them a `SigType::ValueType` naming a cross-assembly struct answers `None`, which is
/// indistinguishable here from a scalar and takes the one-word path.
///
/// **A VALUE TYPE RESERVES ITS OWN SIZE, ROUNDED UP TO WORDS**, and a sub-word struct still takes a
/// whole one -- `div_ceil` rather than `size / 4`, because a zero-word reservation would alias the
/// static declared after it. A reservation narrower than the lowering's copy is an OVERLAP, not a
/// hole: the read spills into the neighbour and two reads of one constant can disagree.
///
/// **THE WIDTH AND THE GC ROOT RECORD ARE ONE CHANGE.** `build::assembly_statics` enumerates a
/// static as a root from its DECLARED type, and a `ValueType` is not in that match -- so a struct
/// static's interior references are enumerated there explicitly, from its layout's
/// `reference_offsets`. Reserving the words without enumerating the roots gives the collector
/// storage it does not walk, which is a collected-while-live object rather than a wrong read.
///
/// HOW MANY REGION WORDS ONE STATIC RESERVES, for every band that lays statics.
///
/// **THERE IS ONE OF THESE BECAUSE THERE WAS BRIEFLY TWO.** The non-generic band
/// ([`static_field_slots`]) and the generic band ([`constructed_statics`]) each carried their own
/// copy of this decision, and a repair applied to one of them left the other reserving a single
/// word for a struct -- the shape where a reservation narrower than the lowering's copy spills into
/// the neighbouring static. Both now take the width and the references from [`static_storage`].
///
/// `None`, or a signature this cannot type, keeps ONE word: that is what a scalar needs, and for an
/// unresolvable token the lowering refuses LOUD, so the word is a hole rather than an overlap.
fn static_slot_words<'x>(
    signature: Option<&SigType>,
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> u32 {
    signature
        .and_then(|sig| static_storage(sig, assembly, None, references))
        .map_or(1, |(words, _)| words)
}

/// How many words a static of type `sig` takes, and which of them hold a reference, counted from its first.
/// `sig` is read in `assembly`, and a type argument's token that is marked as another assembly's in
/// `argument_world`. `None` where the type has no layout.
///
/// **A STRUCTURE HAS ITS WORDS WHETHER OR NOT A VALUE CAN HAVE ITS TYPE.** No value has one whose reference
/// stands behind its 32nd word ([`ref_words_of`]), or one that a library's class builds over a type of the
/// program ([`instantiated_value_type_slot_across`]). A static field can be either, because its parts are used
/// by their addresses, and an instruction that would move one whole is refused
/// ([`CallResolver::unmovable_field`]).
pub(crate) fn static_storage<'x>(
    sig: &SigType,
    assembly: &'x Assembly<'x>,
    argument_world: Option<&'x Assembly<'x>>,
    references: &[&'x Assembly<'x>],
) -> Option<(u32, Vec<u32>)> {
    let target = TargetLayout::ilp32();
    let held = |offsets: &[u32]| offsets.iter().map(|offset| offset / 4).collect();
    match mir_type_across(sig, assembly, argument_world, references, &target) {
        Some(MirType::ObjectRef) => Some((1, alloc::vec![0])),
        Some(MirType::ValueType { size, refs, .. }) => {
            Some((static_words(size), held(&refs.offsets().collect::<Vec<u32>>())))
        }
        Some(MirType::I64 | MirType::F64) => Some((2, Vec::new())),
        Some(_) => Some((1, Vec::new())),
        None => {
            let layout = value_layout_across(sig, assembly, argument_world, references, &target)?;
            Some((static_words(layout.size), held(&layout.reference_offsets)))
        }
    }
}

pub(crate) fn static_field_slots<'x>(
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> Vec<(u32, u32, u32)> {
    let mut slots = Vec::new();
    let mut next = crate::cil::RESERVED_STATIC_SLOTS;
    for type_def in assembly.type_defs() {
        for field in type_def.fields() {
            if field.is_static() && !field.is_literal() && !field.has_data() {
                let words = static_slot_words(field.signature().as_ref(), assembly, references);
                slots.push((field.token().row(), next, words));
                next += words;
            }
        }
    }
    slots
}

/// The types this assembly declares that own an initializer, as
/// `(TypeDef row, .cctor MethodDef rid, region slot of the "already ran" flag)`, in metadata order.
///
/// A type qualifies when it declares a `.cctor`, whether or not it carries `beforefieldinit`
/// (ECMA-335 II.23.1.15, semantics I.8.9.5). **EXCLUDING THE RELAXED TYPES HERE DOES NOT MAKE THEM
/// LAZY -- IT PUTS THEM IN THE STARTUP CHAIN INSTEAD, WITH THEIR WHOLE TRANSITIVE CLOSURE.** See
/// [`type_init_cctor`] for why triggering a relaxed type at the precise sites is conformant.
///
/// This function names the types that need a TRIGGER, which is the same set as the types that need
/// initializing. Keeping them one set is the point: while the chain did the rest of the work they
/// were two, and the gap between them was a population nothing could gate.
///
/// The flag slots are numbered from the end of [`static_field_slots`] so the two cannot overlap, and
/// they are assigned HERE rather than by the caller because the region size and the offsets written
/// into it must come from one walk -- writing that condition twice is how this backend's two
/// `mir_type` twins drifted.
pub(crate) fn type_init_types<'x>(
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> Vec<(u32, u32, u32)> {
    let mut next = static_field_slots(assembly, references)
        .iter()
        .map(|(_, slot, words)| slot + words)
        .max()
        .unwrap_or(crate::cil::RESERVED_STATIC_SLOTS);
    let mut types = Vec::new();
    for type_def in assembly.type_defs() {
        let Some(cctor) = type_init_cctor(assembly, &type_def) else {
            continue;
        };
        types.push((type_def.token().row(), cctor, next));
        next += 1;
    }
    types
}

/// Which assembly declares the type a trigger site names: this one (by `TypeDef` row) or a
/// reference (by owner + its `TypeDef`). The two are kept apart because the ANSWER differs in kind
/// -- a function index here, an exported symbol there -- and collapsing them to a row would lose
/// which assembly's row it is, which is how one type would end up with two flag words.
enum NamedType<'a> {
    Own(u32),
    Reference(&'a Assembly<'a>, TypeDef<'a>),
}

/// THE predicate: the `MethodDef` rid of a type's initializer, for every type that declares one.
/// `None` when the type has no `.cctor` at all, because then no trigger is owed -- and for an OPEN
/// GENERIC DEFINITION, whose `.cctor` belongs to no type that exists at run time.
///
/// **A GENERIC TYPE IS INITIALIZED ONCE PER INSTANTIATION, AND THE DEFINITION IS NOT ONE OF THEM.**
/// `Reg<int>` and `Reg<string>` are two types with two sets of statics (ECMA-334 4th ed 25.1.4), so each
/// runs the initializer once, over its own statics, when a site first touches it. One flag for the
/// definition would run the first instantiation's initializer and skip every other, and the
/// definition's own body cannot run at all: its fields are typed by parameters no argument has
/// closed. Each instantiation gets its own flag and thunk instead ([`generic_type_init_types`]),
/// and declining the definition here is what keeps its body out of the startup chain as well.
///
/// **EXCLUDING `beforefieldinit` HERE IS A LINK-SIZE DECISION, NOT ONLY A TIMING ONE.** A type this
/// predicate declines gets no thunk, so its `.cctor` stays in the startup chain -- and `f0` then
/// holds a direct call to the initializer of every such type in every referenced assembly. The
/// reachability walk starts at `f0`, so each of those calls is a root: in corlib that reaches
/// `DateTimeFormatInfo`, `Double.ToString`, `core::num::flt2dec` with its 10,416-byte power-of-five
/// table, and the Unicode uppercase tables, from a program with no floats and no strings.
///
/// **A RELAXED TYPE HAS ONE TRIGGER, AN ACCESS TO A STATIC FIELD, AS IN .NET.** ECMA-335 I.8.9.5 lets
/// a `beforefieldinit` type initialize at any point BEFORE its first static-field access, so its
/// static methods, constructors and constrained calls ([`crate::cil::InitTrigger`]) could run the
/// initializer as well. With a second thread they must not. A site that asks for an initializer waits
/// while it runs on another thread, and a field initializer that joins a thread in a static method of
/// its own class would then never end.
///
/// **THE FLAG IS STILL LOAD-BEARING, JUST NOT HERE.** `beforefieldinit` licenses running an
/// initializer EARLY, never skipping it. A relaxed type whose initializer never runs answers from
/// zeroed storage, which is a wrong answer rather than a smaller image. Dropping a `.cctor` from
/// the startup chain is only safe because this same predicate installs the trigger that replaces
/// it.
///
/// **ONE PREDICATE BECAUSE IT IS ASKED FROM TWO DIRECTIONS.** [`type_init_types`] asks it of
/// every type in the assembly being built, to number the flag words and emit the thunks;
/// [`cross_assembly_type_init`] asks it of ONE type in a REFERENCED assembly, to decide whether an
/// access site here must call into that assembly's object. Written out twice, the two would have
/// to agree -- and a disagreement is not a lost optimization, it is an initializer whose `.cctor`
/// was dropped from the startup chain by one reading and given no trigger by the other. That
/// failure has no size signature and no missing symbol: the image links, it boots, and the type
/// answers from zeroed storage.
pub(crate) fn type_init_cctor(assembly: &Assembly, type_def: &TypeDef) -> Option<u32> {
    if is_generic_definition(assembly, type_def) {
        return None;
    }
    type_def
        .methods()
        .find(|m| m.is_static() && m.name() == Some(".cctor"))
        .map(|m| m.rid())
}

/// Whether `type_def` declares type parameters of its own, read from the `GenericParam` rows it owns
/// (ECMA-335 II.22.20) rather than from an arity suffix in its name. A type nested in a generic type
/// owns its enclosing type's parameters too, so it answers `true` as well.
fn is_generic_definition(assembly: &Assembly, type_def: &TypeDef) -> bool {
    let row = type_def.token().row();
    assembly
        .generic_params()
        .any(|(_, _, owner, _)| owner & 1 == 0 && owner >> 1 == row)
}

/// The constructed types of this module whose definition declares a type initializer, as `(canonical
/// spelling, function index of that type's .cctor body, its place in [`constructed_statics`], word of its
/// "already ran" flag in the type's block)`, in the plan's order.
///
/// The initializer that runs is the constructed type's own body of the `.cctor`, which writes that type's
/// static fields. Each object of a link has such a body for the types that it uses, and one flag for all of
/// them lets only the first run.
#[must_use]
pub(crate) fn generic_type_init_types<'x>(
    assembly: &'x Assembly<'x>,
    plan: &crate::generics::MonoPlan,
    references: &[&'x Assembly<'x>],
) -> Vec<(String, u32, u16, u32)> {
    constructed_statics(assembly, plan, references)
        .into_iter()
        .zip(0u16..)
        .filter_map(|(block, place)| {
            let cctor = type_initializer(plan, &block.name)?;
            Some((block.name, cctor, place, block.flag?))
        })
        .collect()
}

/// The index of the body that `plan` has for the static constructor of the constructed type `name`.
fn type_initializer(plan: &crate::generics::MonoPlan, name: &str) -> Option<u32> {
    let cctor = plan.bodies().iter().find(|body| {
        *body.instantiation == *name && &*body.name == ".cctor" && !body.declaration_only
    })?;
    Some(cctor.index)
}

/// What a site in ANOTHER assembly must do when it touches `type_def`, declared by `owner`: the
/// initializer's rid in the owner, and the symbol the owner's object exports its thunk under.
/// `None` when the type needs no trigger, and when the thunk cannot be NAMED (below).
///
/// **BOTH SIDES OF THE LINK ASK THIS ONE FUNCTION, AND THEY MUST.** A program's startup drops a
/// referenced `.cctor` from its chain exactly when this answers `Some`, and a trigger site calls the
/// symbol exactly when this answers `Some`. Two spellings of the rule would have to agree, and the
/// disagreement in the dropping direction is silent: an initializer with no caller, which is a wrong
/// answer rather than a later start (`static-init-corlib` scores that shape as 2 instead of 42).
///
/// A reference built from a bare metadata image ([`Assembly::from_image`]) has no file bytes, so
/// there is no content hash and no `L<hash>.` symbol family to call into. That answers `None`, which
/// keeps the type EAGER on both sides at once -- the chain keeps its `.cctor` and no site calls a
/// symbol nobody emitted.
pub(crate) fn cross_assembly_type_init(
    owner: &Assembly,
    type_def: &TypeDef,
) -> Option<(u32, String)> {
    let cctor = type_init_cctor(owner, type_def)?;
    Some((cctor, type_init_thunk_symbol(owner, type_def.token().row())?))
}

/// The symbol one type's initialization thunk is exported under by the assembly that DECLARES it:
/// `L<hash>.init<type_row>`.
///
/// **NAMED FROM METADATA, NEVER FROM AN INDEX.** `<hash>` is the fnv1a32 of the declaring
/// assembly's CIL bytes -- the same hash its internal `L<hash>.f<rid>` symbols, its descriptors and
/// its statics region already carry -- and `<type_row>` is the `TypeDef` row. Both sides of the link
/// hold the metadata, so neither computes an index: a program re-deriving the library's thunk BASE
/// (`max_rid + 1 + plan.len()`) would be two derivations that must agree, which is this backend's
/// recurring bug class and the reason `kept_regardless` and `static_field_slots` are each one
/// predicate.
///
/// `None` for an assembly with no file bytes to hash -- see [`cross_assembly_type_init`].
pub(crate) fn type_init_thunk_symbol(assembly: &Assembly, type_row: u32) -> Option<String> {
    let bytes = assembly.file()?;
    Some(alloc::format!(
        "L{:08x}.init{type_row}",
        lamella_metadata::fnv1a32(0x811c_9dc5, bytes)
    ))
}

/// What the symbols of `assembly`'s own object begin with, `L<hash>.`, or `None` for an assembly with no file
/// bytes to hash -- see [`cross_assembly_type_init`].
fn symbol_prefix(assembly: &Assembly) -> Option<String> {
    Some(alloc::format!("L{:08x}.", lamella_metadata::fnv1a32(0x811c_9dc5, assembly.file()?)))
}

/// The symbol under which the object of `library` has the body of a generic method, the one at `index` in the library's plan, or
/// of a method that no other assembly can name, by its row.
fn generic_body_symbol(library: &Assembly, index: u32) -> Option<String> {
    Some(alloc::format!("{}f{index}", symbol_prefix(library)?))
}

/// The symbol under which a library's object has the body of `method` for a constructed type of its plan:
/// `` L<hash>.Shelf`1[System.Int32]::Kind.12 ``. `rid` is the method's row in the assembly that declares the
/// generic type, which tells its overloads apart.
///
/// The library's build names the body, and another build finds it by the same three facts: the library, the
/// type's closed spelling, and the method's row. Both read them from metadata.
pub(crate) fn instantiated_body_symbol(prefix: &str, instantiation: &str, method: &str, rid: u32) -> String {
    alloc::format!("{prefix}{instantiation}::{method}.{rid}")
}

/// The word count of a FLAT image's one static region, INCLUDING the reserved words 0 and 1: the assembly's
/// own words ([`non_generic_region_words`]) and each constructed type's block behind them. The ARM and
/// RISC-V images size their statics band with it, and the WASM module lays its string literals where the
/// region it measures ends. A linked object names each of those as a region of its own instead.
pub(crate) fn static_region_words<'x>(
    assembly: &'x Assembly<'x>,
    plan: &crate::generics::MonoPlan,
    references: &[&'x Assembly<'x>],
) -> u32 {
    constructed_statics(assembly, plan, references)
        .last()
        .map_or_else(|| non_generic_region_words(assembly, references), |block| block.slot + block.words)
}

/// The static storage of one constructed type: a block of words with the type's static fields in the order of
/// their rows, and then the flag of the type's initializer, where it declares one.
///
/// Each constructed type has static fields of its own, and an initializer that runs once for them
/// (ECMA-334 4th ed 25.1.4 and 25.1.5). A link has one block for the type, a region that every object with
/// code for it names ([`crate::stackmaps::ConstructedRegion`]), so **the block depends on the metadata alone**
/// and each build of the link lays it out alike.
#[derive(Debug)]
#[cfg_attr(not(any(feature = "arm32", feature = "riscv32")), allow(dead_code))]
pub(crate) struct ConstructedStatics {
    /// The type's canonical spelling, by which the plan and each site name it.
    pub(crate) name: String,
    /// The block's first word in a FLAT image, whose one region begins with the assembly's own statics, as
    /// [`static_field_slots`] numbers them.
    pub(crate) slot: u32,
    /// The number of words in the block, the flag's included.
    pub(crate) words: u32,
    /// The type's static fields.
    pub(crate) fields: Vec<ConstructedStatic>,
    /// The flag that says whether the type's initializer has run, in words from the block's first.
    pub(crate) flag: Option<u32>,
    /// Which of the module's references declares the type's definition, or `None` for the module itself.
    declared_in: Option<usize>,
    /// The type's arguments, as the module writes them.
    arguments: Vec<SigType>,
}

#[cfg(any(feature = "arm32", feature = "riscv32"))]
impl ConstructedStatics {
    /// Calls `visit` with the assembly that declares each type which the block's name spells, in the name's
    /// order: a place in `references`, or `None` for `assembly`. Both are the module's.
    pub(crate) fn each_declaring_assembly(
        &self,
        assembly: &Assembly<'_>,
        references: &[&Assembly<'_>],
        visit: &mut dyn FnMut(Option<usize>),
    ) {
        visit(self.declared_in);
        for argument in &self.arguments {
            each_declaring_assembly(argument, assembly, references, visit);
        }
    }
}

/// [`ConstructedStatics::each_declaring_assembly`] for one type argument. A primitive type, `string` and
/// `object` name no assembly: a signature has no token for them (ECMA-335 6th ed II.23.2.12).
#[cfg(any(feature = "arm32", feature = "riscv32"))]
fn each_declaring_assembly(
    sig: &SigType,
    assembly: &Assembly<'_>,
    references: &[&Assembly<'_>],
    visit: &mut dyn FnMut(Option<usize>),
) {
    match sig {
        SigType::Class(token) | SigType::ValueType(token) => match token.table() {
            table::TYPE_DEF => visit(None),
            table::TYPE_SPEC => {
                if let Some(spelled) = assembly.type_spec_signature(*token) {
                    each_declaring_assembly(&spelled, assembly, references, visit);
                }
            }
            _ => {
                if let Some((ordinal, _)) = assembly.referenced_type(*token, references) {
                    visit(Some(ordinal));
                }
            }
        },
        SigType::GenericInst {
            definition,
            arguments,
        } => {
            each_declaring_assembly(definition, assembly, references, visit);
            for argument in arguments {
                each_declaring_assembly(argument, assembly, references, visit);
            }
        }
        SigType::SzArray(element)
        | SigType::Array { element, .. }
        | SigType::Pointer(element)
        | SigType::ByRef(element) => each_declaring_assembly(element, assembly, references, visit),
        _ => {}
    }
}

/// One static field of a constructed type.
#[derive(Debug)]
#[cfg_attr(not(any(feature = "arm32", feature = "riscv32")), allow(dead_code))]
pub(crate) struct ConstructedStatic {
    /// The field's name, which no other field of its type has.
    pub(crate) name: String,
    /// The field's first word, counted from the block's.
    pub(crate) slot: u32,
    /// The words that hold a reference, counted from the block's first.
    pub(crate) references: Vec<u32>,
}

/// The static storage of each constructed type in `plan`, in the plan's order.
///
/// **A FIELD IS FOUND BY TWO NAMES, ITS TYPE's SPELLING AND ITS OWN.** The type can be declared by another
/// assembly than the one that uses it, and a row number has a meaning in one assembly only.
///
/// **`assembly` AND `references` ARE THOSE OF THE MODULE BEING BUILT,** also while a body of a referenced
/// assembly is lowered: the plan's `TypeSpec` rows are the module's, and read in the owner's tables such a row
/// is another type or none. A resolver over the owner passes its argument world.
///
/// A type's place in the list belongs to the build, and so does its block's slot in a flat image. The code and
/// the collector's record take both from this one function.
///
/// A class of static fields alone, `static class Counter<T>`, has no method, so the plan has no body for its types
/// and does not list them. Those that the module names by a row of its own come behind the plan's, unless the build has two
/// classes of that name ([`types_of_one_name`]). A block is found by the name, so the two classes would share one, and
/// the static constructor that one of them has would not run for it. Without a block, a site that reads a field is refused.
#[must_use]
pub(crate) fn constructed_statics<'x>(
    assembly: &'x Assembly<'x>,
    plan: &crate::generics::MonoPlan,
    references: &[&'x Assembly<'x>],
) -> Vec<ConstructedStatics> {
    let mut blocks = Vec::new();
    let mut slot = non_generic_region_words(assembly, references);
    let mut types: Vec<(String, Token)> =
        plan.instantiations().into_iter().map(|(name, spec)| (String::from(name), spec)).collect();
    let planned = types.len();
    for row in 1..=assembly.tables().row_count(table::TYPE_SPEC) {
        let spec = Token::new(table::TYPE_SPEC, row);
        let named = assembly
            .type_spec_signature(spec)
            .and_then(|signature| crate::generics::sig_to_type_arg(assembly, &signature).ok());
        if let Some(named @ crate::generics::TypeArg::Instance { .. }) = named
            && named.is_closed()
            && !types.iter().any(|(name, _)| *name == named.name())
        {
            types.push((named.name(), spec));
        }
    }
    for (place, (name, spec)) in types.into_iter().enumerate() {
        let Some((ordinal, type_def, arguments)) =
            planned_definition(assembly, references, spec, plan.carried(&name))
        else {
            continue;
        };
        let declaring = ordinal.map_or(assembly, |ordinal| references[ordinal]);
        if place >= planned && types_of_one_name(declaring, type_def, assembly, references).len() > 1 {
            continue;
        }
        let initialized = type_def
            .methods()
            .any(|method| method.is_static() && method.name() == Some(".cctor"));
        if initialized && type_initializer(plan, &name).is_none() {
            continue;
        }
        let mut next = 0;
        let mut fields = Vec::new();
        for field in type_def.fields() {
            if !field.is_static() || field.is_literal() {
                continue;
            }
            let (Some(field_name), Some(declared)) = (field.name(), field.signature()) else {
                continue;
            };
            let (words, held) =
                constructed_static_storage(&declared, declaring, &arguments, assembly, references);
            fields.push(ConstructedStatic {
                name: String::from(field_name),
                slot: next,
                references: held.into_iter().map(|word| next + word).collect(),
            });
            next += words;
        }
        let flag = initialized.then_some(next);
        let words = next + u32::from(initialized);
        if words > 0 {
            blocks.push(ConstructedStatics {
                name,
                slot,
                words,
                fields,
                flag,
                declared_in: ordinal,
                arguments,
            });
            slot += words;
        }
    }
    blocks
}

/// Every type of a build that the build calls by the name of `type_def`, which `declaring` declares, each with its assembly: `type_def` itself, and
/// one of any other assembly with that name. `assembly` and `references` are the module's.
///
/// An image finds a constructed type by its canonical spelling ([`crate::generics::Instantiation::name`]), so what it has for one of these types
/// it has for all. Types of one full name have different names where the build puts the assembly before one of them ([`Assembly::qualifier`]).
fn types_of_one_name<'x>(
    declaring: &'x Assembly<'x>,
    type_def: TypeDef<'x>,
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> Vec<(&'x Assembly<'x>, TypeDef<'x>)> {
    let named = crate::generics::type_def_full_name(declaring, type_def.token());
    core::iter::once(assembly)
        .chain(references.iter().copied())
        .filter_map(|each| Some((each, each.type_of_full_name(declaring, type_def.token())?)))
        .filter(|(each, found)| crate::generics::type_def_full_name(each, found.token()) == named)
        .collect()
}

/// The definition of a constructed type in a plan and the type's arguments, as the module writes them. The
/// first part is which of `references` declares the definition, or `None` for the module itself.
///
/// `spec` is the module's row for the type. A type that only the bodies of other types reach has no such row, and
/// `carried` has its definition's name and its arguments ([`crate::generics::MonoPlan::carried`]).
fn planned_definition<'x>(
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
    spec: Token,
    carried: Option<(&str, &[SigType])>,
) -> Option<(Option<usize>, TypeDef<'x>, Vec<SigType>)> {
    if let Some(SigType::GenericInst {
        definition,
        arguments,
    }) = assembly.type_spec_signature(spec)
    {
        let token = match definition.as_ref() {
            SigType::Class(token) | SigType::ValueType(token) => *token,
            _ => return None,
        };
        return match token.table() {
            table::TYPE_DEF => Some((None, assembly.type_def(token.row())?, arguments)),
            table::TYPE_REF => {
                let (ordinal, type_def) = assembly.referenced_type(token, references)?;
                Some((Some(ordinal), type_def, arguments))
            }
            _ => None,
        };
    }
    let (definition, arguments) = carried?;
    let (ordinal, type_def) = crate::generics::definition_named(assembly, references, definition)?;
    Some((ordinal, type_def, arguments.to_vec()))
}

/// How many words a static field of a constructed type takes, and which of them hold a reference, counted
/// from the field's first. `declared` is the field's signature in `declaring`, the assembly of the
/// definition, and `arguments` are the type's, as the module `assembly` writes them.
///
/// **THE FIELD's TYPE IS READ AS AN ACCESS READS IT** ([`MetadataResolver::closed_field_sig`] and
/// [`MetadataResolver::slot_type`]): the arguments in the module's world, the rest in the definition's.
/// So an access moves the words that the field has, and the collector finds each reference in them.
fn constructed_static_storage<'x>(
    declared: &SigType,
    declaring: &'x Assembly<'x>,
    arguments: &[SigType],
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> (u32, Vec<u32>) {
    let world = (!core::ptr::eq(declaring, assembly)).then_some(assembly);
    let stored = caller_resolved_arguments(arguments, assembly, references)
        .and_then(|arguments| crate::generics::substitute_sig(declared, &arguments))
        .and_then(|sig| static_storage(&sig, declaring, world, references));
    match stored {
        Some(stored) => stored,
        None if signature_is_reference(declared, arguments) => (1, alloc::vec![0]),
        None => (1, Vec::new()),
    }
}

/// The words a struct of `size` bytes takes as a static: whole ones, and one at the least, or the static after
/// an empty struct would share its word.
fn static_words(size: u32) -> u32 {
    size.div_ceil(4).max(1)
}

/// The word count the FIELD and PRECISE-INIT bands span together -- where [`generic_static_slots`]
/// begins. Factored out of [`static_region_words`] so the two cannot disagree about the boundary.
///
/// **UNGATED, AND A GATE HERE BREAKS A BUILD RATHER THAN SHRINKING ONE.** It is read by
/// [`generic_static_slots`], which every code model reaches through `static_field_offset` -- so a
/// `#[cfg]` here is not a smaller wasm build, it is a wasm build that does not compile. Measured by
/// the code-model matrix the moment it was written that way.
pub(crate) fn non_generic_region_words<'x>(
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> u32 {
    let fields = static_field_slots(assembly, references)
        .iter()
        .map(|(_, slot, words)| slot + words)
        .max()
        .unwrap_or(crate::cil::RESERVED_STATIC_SLOTS);
    type_init_types(assembly, references)
        .last()
        .map_or(fields, |(_, _, slot)| slot + 1)
}

/// Whether a static field of this signature holds a TRACED REFERENCE, once the instantiation's
/// arguments are in hand.
///
/// **THE SHAPE TEST THE NON-GENERIC PATH USES CANNOT ANSWER THIS, AND ANSWERS `false`, WHICH IS THE
/// DANGEROUS DIRECTION.** It matches `Class`/`Object`/`String`/array and nothing else -- but the two
/// signatures a generic static actually has are neither:
///
///   * `static Cmp<T> def`  is a `GENERICINST`, whose CLASS form is a reference;
///   * `static T value`     is a `VAR`, and whether it is a reference depends on the ARGUMENT --
///     `Holder<string>` holds one and `Holder<int>` does not, from ONE field row.
///
/// Getting this wrong the `false` way writes a live object into a word the collector does not scan,
/// so the reference is freed while reachable. That is strictly worse than the refusal that preceded
/// the band, which is why ref-ness is computed HERE, per instantiation, instead of being read off a
/// row-keyed set.
fn signature_is_reference(sig: &SigType, arguments: &[SigType]) -> bool {
    match sig {
        SigType::Class(_) | SigType::Object | SigType::String => true,
        SigType::SzArray(_) | SigType::Array { .. } => true,
        SigType::GenericInst { definition, .. } => matches!(definition.as_ref(), SigType::Class(_)),
        SigType::Var(index) => arguments
            .get(*index as usize)
            .is_some_and(|argument| signature_is_reference(argument, arguments)),
        _ => false,
    }
}

/// Where a static field of a constructed type is, both by name: the type's place in
/// [`constructed_statics`] and the field's first word in its block. `assembly` and `references` are the
/// module's, never those of a resolver over the definition's owner.
fn constructed_static_place<'x>(
    assembly: &'x Assembly<'x>,
    plan: &crate::generics::MonoPlan,
    constructed: &str,
    field: &str,
    references: &[&'x Assembly<'x>],
) -> Option<(u16, u32)> {
    let blocks = constructed_statics(assembly, plan, references);
    let place = blocks.iter().position(|block| block.name == constructed)?;
    let field = blocks[place].fields.iter().find(|each| each.name == field)?;
    Some((u16::try_from(place).ok()?, field.slot))
}

/// A type's dotted full name (`namespace.name`, or just `name` in the global namespace) -- what a
/// `Class`/`ValueType` parameter contributes to an extern method symbol.
pub(crate) fn joined_full_name(name: &TypeName) -> String {
    if name.namespace.is_empty() {
        name.name.into()
    } else {
        alloc::format!("{}.{}", name.namespace, name.name)
    }
}

/// A stable cross-assembly symbol for a managed method -- its dotted full name, an encoding of each
/// parameter type, and an encoding of the RETURN type, so every overload gets a distinct symbol. A
/// primitive is one char; a `Class`/`ValueType` contributes its FULL TYPE NAME (`O<name>;` /
/// `V<name>;`), so overloads differing only by a user-defined parameter type stay distinct; an
/// array/byref/pointer is a marker plus its element's encoding. `type_full_name` resolves a type token
/// to its dotted name (`None` -> "?", so the symbol is still stable if a token cannot be resolved). A
/// cross-assembly extern call and the defining library object mangle identically, so the own linker
/// pairs them: "System.Math.Max.ii.i" (int,int -> int) vs ".ll.l" (long,long -> long) vs
/// "System.DateTime.op_Subtraction.VSystem.DateTime;VSystem.TimeSpan;.VSystem.TimeSpan;".
///
/// **The return type is part of the CLI signature (II.23.2.1), so it has to be part of the symbol.**
/// A conversion operator is where that stops being theoretical: II.10.3.3 lets `op_Implicit` and
/// `op_Explicit` overload on return type alone, and `System.Device.Gpio.PinValue` really declares
/// three -- to `byte`, to `int`, to `bool` -- which is the dotnet/iot shape, not a Lamella invention.
/// Encoding only the parameters collapsed all three onto one name, and the duplicate-name demotion in
/// `library_symbol_names` then withdrew every one of them, so a driver writing `(bool)value` across an
/// assembly boundary failed to link at all.
///
/// The return encoding is separated from the parameters by `.`, which no type code can produce (a
/// primitive is a single non-`.` char and a named type is `;`-terminated), so the mangling stays
/// injective.
pub fn extern_method_symbol(
    namespace: &str,
    type_name: &str,
    method: &str,
    params: &[SigType],
    return_type: &SigType,
    type_full_name: &dyn Fn(Token) -> Option<String>,
) -> String {
    let mut codes = String::new();
    for p in params {
        encode_type(p, type_full_name, &mut codes);
    }
    let mut ret = String::new();
    encode_type(return_type, type_full_name, &mut ret);
    if namespace.is_empty() {
        alloc::format!("{type_name}.{method}.{codes}.{ret}")
    } else {
        alloc::format!("{namespace}.{type_name}.{method}.{codes}.{ret}")
    }
}

/// The declaring type in a method symbol, e.g. `Lib::A.Stack+Node`. Two libraries
/// can export the same public type and method. Each object is built separately,
/// so the name must be independent of which other libraries are present.
/// Public core methods keep their established names for runtime imports.
pub(crate) fn symbol_type_name(declaring: &Assembly<'_>, type_def: Token) -> String {
    let rows = [type_def.row()];
    let scope = if declaring.is_core_library() { ToldApart::Hidden } else { ToldApart::Rows(&rows) };
    let library = declaring.telling_apart(scope);
    crate::generics::type_def_full_name(&library, type_def).unwrap_or_else(|| String::from("?"))
}

/// The symbol of the method `method` of a type that [`symbol_type_name`] calls `type_name`. The types in its signature are rows of
/// `assembly`, and each has its full name alone, because they only tell the overloads of one type apart.
pub(crate) fn method_symbol(
    type_name: &str,
    assembly: &Assembly<'_>,
    method: &str,
    params: &[SigType],
    return_type: &SigType,
) -> String {
    let plain = |token| {
        let name = crate::generics::type_def_full_name(assembly, token)?;
        Some(crate::generics::without_assemblies(&name))
    };
    extern_method_symbol("", type_name, method, params, return_type, &plain)
}

/// Appends `sig`'s parameter encoding to `out` (see [`extern_method_symbol`]) -- one char for a
/// primitive, a full type name for a `Class`/`ValueType` (terminated by `;`), and a marker plus a
/// recursive element encoding for an array/byref/pointer. Injective: no primitive code is a digit, so an
/// `Array`'s decimal rank ends unambiguously where its element encoding begins.
fn encode_type(sig: &SigType, type_full_name: &dyn Fn(Token) -> Option<String>, out: &mut String) {
    match sig {
        SigType::Boolean => out.push('z'),
        SigType::Char => out.push('c'),
        SigType::I1 => out.push('b'),
        SigType::U1 => out.push('B'),
        SigType::I2 => out.push('s'),
        SigType::U2 => out.push('S'),
        SigType::I4 => out.push('i'),
        SigType::U4 => out.push('I'),
        SigType::I8 => out.push('l'),
        SigType::U8 => out.push('L'),
        SigType::R4 => out.push('f'),
        SigType::R8 => out.push('d'),
        SigType::String => out.push('q'),
        SigType::Object => out.push('o'),
        SigType::IntPtr => out.push('n'),
        SigType::UIntPtr => out.push('N'),
        SigType::TypedByRef => out.push('t'),
        SigType::Class(token) => {
            out.push('O');
            out.push_str(&type_full_name(*token).unwrap_or_else(|| String::from("?")));
            out.push(';');
        }
        SigType::ValueType(token) => {
            out.push('V');
            out.push_str(&type_full_name(*token).unwrap_or_else(|| String::from("?")));
            out.push(';');
        }
        SigType::SzArray(element) => {
            out.push('a');
            encode_type(element, type_full_name, out);
        }
        SigType::Array { element, rank } => {
            out.push('A');
            out.push_str(&alloc::format!("{rank}"));
            encode_type(element, type_full_name, out);
        }
        SigType::Pointer(element) => {
            out.push('p');
            encode_type(element, type_full_name, out);
        }
        SigType::ByRef(element) => {
            out.push('r');
            encode_type(element, type_full_name, out);
        }
        SigType::Void => out.push('v'),
        _ => out.push('x'),
    }
}

/// A `ValueType` signature token resolved to the assembly that DECLARES it plus its `TypeDef`: a
/// this-assembly `TypeDef` stays put; a `TypeRef` into a referenced assembly (a parameter/field/
/// local typed as another assembly's enum or struct) resolves BY NAME through `references` to its
/// owner -- the value-type twin of [`MetadataResolver::find_reference_type`] and the cross-assembly
/// base-chain walk. `None` for a token that is neither, or a name no reference declares.
fn resolve_value_type_def<'x>(
    assembly: &'x Assembly<'x>,
    token: Token,
    references: &[&'x Assembly<'x>],
) -> Option<(&'x Assembly<'x>, TypeDef<'x>)> {
    match token.table() {
        table::TYPE_DEF => Some((assembly, assembly.type_def(token.row())?)),
        table::TYPE_REF => referenced_definition(references, assembly, token),
        _ => None,
    }
}

/// If `token` names an enum (a value type whose base is `System.Enum`), the MirType of its underlying
/// integer. An enum is erased to that integer for codegen, so its values are scalars, not structs.
/// The token is resolved through [`resolve_value_type_def`] FIRST -- so a CROSS-ASSEMBLY enum (a
/// `TypeRef` into a referenced assembly, e.g. a BSP driver method's `AdcChannelMode` parameter)
/// erases the same as a this-assembly one; before, a `TypeRef` fell straight to `None` and the enum
/// parameter became a size-0 value type the emit verify rejected (`NotWellFormed`). `None` for a
/// real struct or an unresolvable token.
pub(crate) fn enum_underlying<'x>(
    assembly: &'x Assembly<'x>,
    token: Token,
    references: &[&'x Assembly<'x>],
    target: &TargetLayout,
) -> Option<MirType> {
    let (owner, underlying) = enum_underlying_sig(assembly, token, references)?;
    mir_type(&underlying, owner, target)
}

/// The argument and local narrowing tables for one method -- ECMA-335 III.1.1.1 case (1), as
/// [`crate::cil::Narrowing`] wants them.
///
/// The argument table is indexed the way `ldarg`/`starg` index: an instance method's `this` is slot
/// zero and is never a short integer, so it contributes a `None` and the declared parameters follow
/// it. Getting that offset wrong would narrow the wrong slot, which is why it is derived from the
/// same `has_this` the argument TYPES are built from rather than assumed.
///
/// A GENERIC LOCAL IS NOT NARROWED BY THIS. The declared signature of such a local is a type
/// VARIABLE, which carries no width, so it answers `None` even where the instantiation is a short
/// integer. Narrowing that case needs the SUBSTITUTED slot type, which these tables are not built
/// from.
#[must_use]
pub fn narrowing_of<'x>(
    assembly: &'x Assembly<'x>,
    method: &Method<'x>,
    references: &[&'x Assembly<'x>],
) -> (Vec<Option<lamella_ir::ConvKind>>, Vec<Option<lamella_ir::ConvKind>>) {
    let mut args = Vec::new();
    if let Some(sig) = method.signature() {
        if sig.has_this {
            args.push(None);
        }
        for parameter in &sig.parameters {
            args.push(declared_narrow(parameter, assembly, references));
        }
    }
    let locals = method
        .local_variables()
        .iter()
        .map(|sig| declared_narrow(sig, assembly, references))
        .collect();
    (args, locals)
}

/// The width conversion a SHORT-INTEGER declared type requires on assignment, or `None` when the
/// type is not a short integer.
///
/// ECMA-335 III.1.1.1 case (1): *"Assignment to a local (`stloc`) or argument (`starg`) whose type is
/// declared to be a short integer type automatically truncates to the size specified for the local or
/// argument."* The declared type is the ONLY place that size is written down -- `MirType` collapses
/// `unsigned int8` to `I32` -- which is why this reads the SIGNATURE and why it has to be asked
/// before the type is lowered.
///
/// **THE SIGNED KINDS ARE NOT A DETAIL AND THEY ARE WHY CASE (2) NEEDS NOTHING.**
/// [`ConvKind::SignExtend8`] does not merely truncate: it takes the low 8 bits and sign-extends them
/// back across the 32-bit slot, so an `sbyte` local assigned 128 holds -128 and a later `ldloc`
/// already sees the right value. The slot stays canonical, nothing is discarded, and III.1.1.1's
/// case (2) -- sign-extend on load -- has nothing to reconstruct. Choosing the unsigned kind for a
/// signed declared type would break that quietly, in the reload rather than the store.
///
/// AN ENUM IS ITS UNDERLYING TYPE HERE, which is the case the corpus actually exercises: a
/// `enum Small : byte` local stepping past 255 must wrap to 0, and it arrives as a
/// `SigType::ValueType` whose width is one resolve away through [`enum_underlying_sig`].
#[must_use]
pub(crate) fn declared_narrow<'x>(
    sig: &SigType,
    assembly: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> Option<lamella_ir::ConvKind> {
    let resolved;
    let effective = match sig {
        SigType::ValueType(token) => {
            resolved = enum_underlying_sig(assembly, *token, references)?.1;
            &resolved
        }
        other => other,
    };
    match effective {
        SigType::I1 => Some(lamella_ir::ConvKind::SignExtend8),
        SigType::U1 | SigType::Boolean => Some(lamella_ir::ConvKind::ZeroExtend8),
        SigType::I2 => Some(lamella_ir::ConvKind::SignExtend16),
        SigType::U2 | SigType::Char => Some(lamella_ir::ConvKind::ZeroExtend16),
        _ => None,
    }
}

/// [`enum_underlying`] stopping one step earlier: the enum's underlying SIGNATURE and the assembly
/// that declares it, before anything turns it into a `MirType`.
///
/// **AN EXTRACTION RATHER THAN A SECOND READER.** Two callers need the same three facts -- resolve
/// the token, check the base is `System.Enum`, take the first instance field -- and one of them wants
/// the answer as a signature. Written out twice, the enum test would be a rule with two
/// implementations, which is the defect that shape invites; asked once, the second cannot drift.
pub(crate) fn enum_underlying_sig<'x>(
    assembly: &'x Assembly<'x>,
    token: Token,
    references: &[&'x Assembly<'x>],
) -> Option<(&'x Assembly<'x>, SigType)> {
    let (owner, type_def) = resolve_value_type_def(assembly, token, references)?;
    let base = owner.type_token_name(type_def.extends())?;
    if base.namespace != "System" || base.name != "Enum" {
        return None;
    }
    let underlying = type_def
        .fields()
        .find(|field| !field.is_static())?
        .signature()?;
    Some((owner, underlying))
}

/// The bit an ARGUMENT-DERIVED value-type token wears while it travels through a body that is read
/// against another assembly's tables. It is set at substitution, read by each layout site, and gone
/// before anything is emitted: no image byte carries it.
///
/// **AN ENUM CAN BE ERASED AND A STRUCT CANNOT, WHICH IS THE WHOLE REASON THIS EXISTS.**
/// [`caller_resolved_argument`] re-expresses an enum argument as its underlying primitive, so after
/// that substitution nothing downstream needs to know which assembly the argument came from. A
/// struct has no such form -- its size, its field offsets and its trace map only a row can supply,
/// and the row number is the CALLER's while the tables are the OWNER's. The decision has to be
/// CARRIED past substitution, and by the time it lands [`layout_value_type`]'s resolver holds only
/// the substituted field signature, with no access to the `Var(n)` provenance the deciding site held.
///
/// **IT IS SET IN THE TABLE BYTE, SO THE TOKEN KEEPS ITS OWN TABLE AND ITS OWN ROW.** ECMA-335's
/// table tags run `0x00..=0x2B`, plus `0x70` for the user-string heap, so bit 7 of that byte is not
/// a tag and cannot collide with one -- the same collision-freedom the argument-slot handle encoding
/// rests on. A marked token therefore still says whether it is a `TypeDef` or a `TypeRef`, which an
/// argument INDEX would have discarded and a second list would have had to carry back.
///
/// **A READER WITH NO ARM REFUSES RATHER THAN MIS-READING, AND THAT IS THE POINT.**
/// [`resolve_value_type_def`] and `Assembly::value_type_layout` both match on the table tag and
/// answer nothing for a tag that is not theirs, so a marker reaching an unconverted reader produces
/// a refusal -- never the plausible wrong number this whole family exists to prevent.
///
/// **SETTING IT TWICE IS SETTING IT ONCE.** A marked list can be substituted into an open `TypeSpec`
/// and re-resolved; an idempotent mark makes that harmless, where an index would have become an
/// index of an index.
pub(crate) const ARGUMENT_WORLD_BIT: u32 = 0x8000_0000;

/// `token`, marked as one to be read in the world its ARGUMENT was written in.
fn in_argument_world(token: Token) -> Token {
    Token(token.0 | ARGUMENT_WORLD_BIT)
}

/// The token a marker carries, or `None` when `token` is an ordinary one.
pub(crate) fn argument_world_token(token: Token) -> Option<Token> {
    (token.0 & ARGUMENT_WORLD_BIT != 0).then(|| Token(token.0 & !ARGUMENT_WORLD_BIT))
}

/// Whether `sig` instantiates a value type through a definition token that carries no
/// [`ARGUMENT_WORLD_BIT`]: an argument [`caller_resolved_argument`] has not re-expressed, so its rows
/// would be read in whichever assembly's tables it is substituted into.
fn unmarked_value_type_instantiation(sig: &SigType) -> bool {
    match sig {
        SigType::GenericInst { definition, .. } => matches!(
            definition.as_ref(),
            SigType::ValueType(token) if argument_world_token(*token).is_none()
        ),
        _ => false,
    }
}

/// `sig`, written in `caller`, with every type token it carries, at any depth, marked with
/// [`ARGUMENT_WORLD_BIT`], or `None` when a value type or a generic definition among them resolves
/// to nothing in `caller`. A token already marked stays as it is, so marking twice is marking once.
///
/// [`caller_resolved_argument`] re-expresses a type argument that instantiates a value type through
/// this. Every token is marked, a class's too, so the whole argument reads in one world: a layout
/// erases a class to one traced word and reads none of its tokens, and a speller reads them all.
fn marked_in_argument_world<'x>(
    sig: &SigType,
    caller: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> Option<SigType> {
    let marked = |token: Token| match argument_world_token(token) {
        Some(_) => token,
        None => in_argument_world(token),
    };
    let recurse = |inner: &SigType| marked_in_argument_world(inner, caller, references).map(Box::new);
    Some(match sig {
        SigType::ValueType(token) => {
            if argument_world_token(*token).is_none() {
                resolve_value_type_def(caller, *token, references)?;
            }
            SigType::ValueType(marked(*token))
        }
        SigType::Class(token) => SigType::Class(marked(*token)),
        SigType::GenericInst {
            definition,
            arguments,
        } => {
            let definition = match definition.as_ref() {
                SigType::ValueType(token) => {
                    if argument_world_token(*token).is_none() {
                        resolve_generic_definition(caller, *token, references)?;
                    }
                    SigType::ValueType(marked(*token))
                }
                SigType::Class(token) => SigType::Class(marked(*token)),
                _ => return None,
            };
            SigType::GenericInst {
                definition: Box::new(definition),
                arguments: arguments
                    .iter()
                    .map(|argument| marked_in_argument_world(argument, caller, references))
                    .collect::<Option<Vec<_>>>()?,
            }
        }
        SigType::SzArray(element) => SigType::SzArray(recurse(element)?),
        SigType::Array { element, rank } => SigType::Array {
            element: recurse(element)?,
            rank: *rank,
        },
        SigType::Pointer(element) => SigType::Pointer(recurse(element)?),
        SigType::ByRef(element) => SigType::ByRef(recurse(element)?),
        other => other.clone(),
    })
}

/// `sig` with the [`ARGUMENT_WORLD_BIT`] cleared from every type token it carries, at any depth.
fn unmarked_sig(sig: &SigType) -> SigType {
    let unmarked = |token: Token| argument_world_token(token).unwrap_or(token);
    match sig {
        SigType::ValueType(token) => SigType::ValueType(unmarked(*token)),
        SigType::Class(token) => SigType::Class(unmarked(*token)),
        SigType::GenericInst {
            definition,
            arguments,
        } => SigType::GenericInst {
            definition: Box::new(unmarked_sig(definition)),
            arguments: arguments.iter().map(unmarked_sig).collect(),
        },
        SigType::SzArray(element) => SigType::SzArray(Box::new(unmarked_sig(element))),
        SigType::Array { element, rank } => SigType::Array {
            element: Box::new(unmarked_sig(element)),
            rank: *rank,
        },
        SigType::Pointer(element) => SigType::Pointer(Box::new(unmarked_sig(element))),
        SigType::ByRef(element) => SigType::ByRef(Box::new(unmarked_sig(element))),
        other => other.clone(),
    }
}

/// Whether `sig` names at least one type and every type token in it carries [`ARGUMENT_WORLD_BIT`]:
/// a type written wholly in the argument world, as [`marked_in_argument_world`] leaves one.
fn wholly_marked(sig: &SigType) -> bool {
    fn each_marked(sig: &SigType) -> bool {
        match sig {
            SigType::ValueType(token) | SigType::Class(token) => {
                argument_world_token(*token).is_some()
            }
            SigType::GenericInst {
                definition,
                arguments,
            } => each_marked(definition) && arguments.iter().all(each_marked),
            SigType::SzArray(element)
            | SigType::Array { element, .. }
            | SigType::Pointer(element)
            | SigType::ByRef(element) => each_marked(element),
            _ => true,
        }
    }
    crate::generics::names_a_type(sig) && each_marked(sig)
}

/// [`argument_world_token`] over a type HANDLE, whose value for a value type IS its token.
///
/// The mark therefore rides one encoding into both spaces, which is what lets `rebase_identities`
/// tell a slot naming the CALLER's own struct from one naming the owner's without a second list.
pub(crate) fn argument_world_handle(handle: TypeHandle) -> Option<TypeHandle> {
    argument_world_token(Token(handle.0)).map(|token| TypeHandle(token.0))
}

/// The token a value-type SLOT should carry as its handle: the mark is kept while the arguments
/// were written somewhere other than where the body is read, and dropped when they were not.
///
/// The mark exists to survive as far as `build::rebase_identities`, which is the pass that would
/// otherwise respell a caller's own row as the owner's. A body that is not rebased never meets that
/// pass, so a mark left on one would reach the image -- a handle no descriptor carries.
pub(crate) fn marked_handle_token(token: Token, argument_world: Option<&Assembly>) -> Token {
    match (argument_world_token(token), argument_world) {
        (Some(argument), None) => argument,
        _ => token,
    }
}

/// [`lamella_ir::array_handle`] over an element handle that may carry [`ARGUMENT_WORLD_BIT`].
///
/// **THE LIFT KEYS ON THE TABLE BYTE AND A MARKED HANDLE'S TOP BYTE IS THE MARK**, so handing one
/// straight to `array_handle` takes its *"already an array identity, or names no class descriptor for
/// its array to collide with"* fall-through and returns the ELEMENT unchanged. The array and its
/// element then share one handle -- the exact collision that function exists to remove, arriving
/// through the repair for a different one. Unmark, lift, re-mark: `build::rebase_identities` drops
/// the mark afterwards, so the array reaches the image as the same identity the caller's own
/// `new T[n]` would mint for it.
///
/// Both marking arms of [`MetadataResolver::substituted_array_element`] consult this rather than
/// spelling the unmark-lift-remark at each, because the two arms differ in outcome only by whether a
/// CLASS descriptor already occupies the colliding handle -- so one of them fails loudly and the
/// other keeps its descriptor under the element's identity, which is a defect with no symptom.
fn argument_world_array_handle(element: TypeHandle) -> TypeHandle {
    match argument_world_handle(element) {
        Some(unmarked) => TypeHandle(lamella_ir::array_handle(unmarked).0 | ARGUMENT_WORLD_BIT),
        None => lamella_ir::array_handle(element),
    }
}

/// The layout of a value type named by a token, read in the world that token belongs to.
///
/// **ONE FUNCTION, BECAUSE THE MARK IS USELESS AT A READER THAT DOES NOT ASK ABOUT IT.** The three
/// places a substituted field type reaches [`layout_value_type`] each held their own
/// `owner.value_type_layout(..)` closure, and a rule spelled three times gains a case in none of
/// them. `argument_world` is `None` for every ordinary reader -- for which this is
/// `Assembly::value_type_layout` and nothing else -- and `Some` only where a body is read against
/// its owner while its arguments belong to the caller.
///
/// A marked token is resolved through [`resolve_value_type_def`], so a struct argument DECLARED IN A
/// THIRD ASSEMBLY resolves by name exactly as [`enum_underlying`] already makes an enum one.
pub(crate) fn value_type_layout_across<'x>(
    owner: &'x Assembly<'x>,
    argument_world: Option<&'x Assembly<'x>>,
    token: Token,
    references: &[&'x Assembly<'x>],
    target: &TargetLayout,
) -> Option<TypeLayout> {
    value_layout_across(
        &SigType::ValueType(token),
        owner,
        argument_world,
        references,
        target,
    )
}

/// The CLI's built-in types, which a signature spells by element type rather than by a token (ECMA-335
/// II.23.1.16), so an argument naming one reads the same in every assembly.
const TOKENLESS_TYPE_NAMES: &[&str] = &[
    "System.Boolean",
    "System.Char",
    "System.SByte",
    "System.Byte",
    "System.Int16",
    "System.UInt16",
    "System.Int32",
    "System.UInt32",
    "System.Int64",
    "System.UInt64",
    "System.Single",
    "System.Double",
    "System.IntPtr",
    "System.UIntPtr",
    "System.String",
    "System.Object",
    "System.TypedReference",
];

/// The first type a planned instantiation's spelled ARGUMENTS name that `owner` does not declare --
/// `Node` in ``System.Collections.Generic.List`1[Node]`` read against the corlib -- or `None` when
/// every one is `owner`'s own or a built-in type. A nested type is looked up through its outermost
/// enclosing type.
fn argument_owner_does_not_declare(owner: &Assembly<'_>, instantiation: &str) -> Option<String> {
    let open = instantiation.find('[')?;
    for part in instantiation[open..].split(['[', ']', ',']) {
        let part = part.trim();
        if part.is_empty() || TOKENLESS_TYPE_NAMES.contains(&part) {
            continue;
        }
        let outermost = part.split('+').next().unwrap_or(part);
        let (namespace, name) = outermost.rsplit_once('.').unwrap_or(("", outermost));
        if owner.find_type(namespace, name).is_none() {
            return Some(String::from(part));
        }
    }
    None
}

/// How deeply value types may nest -- a struct field inside a struct field, or an instantiation's
/// argument inside an instantiation -- before a layout is refused rather than followed. A value type
/// cannot contain itself, so a well-formed assembly never comes near it; the bound turns a cyclic or
/// hostile one into a refusal instead of a stack overflow.
const VALUE_LAYOUT_DEPTH: u32 = 32;

/// The layout of a value-type FIELD SIGNATURE -- a `ValueType` token, or a `GenericInst` whose
/// definition is a value type (`int?`, `KeyValuePair<int, string>`) -- with every token read in the
/// world it belongs to: an unmarked one in `world`, one carrying [`ARGUMENT_WORLD_BIT`] in
/// `argument_world` (or `world` when there is none).
///
/// **THE LAYOUT IS THIS RESOLVER's ALL THE WAY DOWN.** A struct's own fields, and the fields of the
/// structs inside it, are laid out by this function rather than by `Assembly::value_type_layout`,
/// which reads a single assembly and performs no substitution -- so through it a struct holding a
/// `DateTime` or an `int?` has no layout as a field of another struct.
///
/// **AN INSTANTIATION's ARGUMENTS ARE READ WHERE THE INSTANTIATION IS SPELLED, AND ITS DEFINITION's
/// FIELDS WHERE THE DEFINITION IS DECLARED.** `Nullable<Reading>` in a program is corlib's
/// `{ bool hasValue; T value; }` with `T` the PROGRAM's `Reading`, and the row that names `Reading`
/// means something only in the program's tables. So the arguments are re-expressed before they are
/// substituted: every token a layout reads is marked as an argument-world token, and the definition's
/// fields are then laid out with `argument_world` set to the one assembly those tokens came from. An
/// argument list whose tokens come from two different assemblies cannot be expressed with one mark,
/// and is refused rather than read in either.
///
/// `None` wherever the layout cannot be computed exactly: a definition or field that does not
/// resolve, a field that does not substitute, a type parameter still open, or nesting past
/// [`VALUE_LAYOUT_DEPTH`].
///
/// `None` also for a type whose declared packing or size leaves a value in it off its alignment
/// ([`TypeLayout::unaligned`]). This tier moves a halfword and a word whole, and an ARMv6-M core faults on
/// one at such an address. [`MetadataResolver::unaligned_in_body`] says which value it is.
pub(crate) fn value_layout_across<'x>(
    sig: &SigType,
    world: &'x Assembly<'x>,
    argument_world: Option<&'x Assembly<'x>>,
    references: &[&'x Assembly<'x>],
    target: &TargetLayout,
) -> Option<TypeLayout> {
    value_layout_at_depth(sig, world, argument_world, references, target, 0).filter(|layout| !layout.unaligned)
}

/// [`value_layout_across`] at a nesting depth, which bounds the recursion, and whether or not this tier can
/// read every value of it.
fn value_layout_at_depth<'x>(
    sig: &SigType,
    world: &'x Assembly<'x>,
    argument_world: Option<&'x Assembly<'x>>,
    references: &[&'x Assembly<'x>],
    target: &TargetLayout,
    depth: u32,
) -> Option<TypeLayout> {
    if depth > VALUE_LAYOUT_DEPTH {
        return None;
    }
    let read_in = |token: Token| match argument_world_token(token) {
        Some(argument) => (argument_world.unwrap_or(world), argument),
        None => (world, token),
    };
    match sig {
        SigType::ValueType(token) => {
            let (token_world, token) = read_in(*token);
            let (declaring, type_def) = resolve_value_type_def(token_world, token, references)?;
            if type_def.name().is_some_and(|name| is_native_int_struct(name.namespace, name.name)) {
                let size = target.pointer_size;
                let alignment = target.max_alignment.map_or(size, |cap| size.min(cap));
                return Some(TypeLayout {
                    size,
                    alignment,
                    natural_alignment: alignment,
                    unaligned: false,
                    field_offsets: Vec::new(),
                    reference_offsets: Vec::new(),
                });
            }
            let fields: Vec<SigType> = type_def
                .fields()
                .filter(|field| !field.is_static())
                .filter_map(|field| field.signature())
                .collect();
            layout_declared_value_type(&fields, type_def.declared_layout(), target, &|nested| {
                value_layout_at_depth(nested, declaring, None, references, target, depth + 1)
            })
            .ok()
        }
        SigType::GenericInst {
            definition,
            arguments,
        } => {
            let SigType::ValueType(token) = definition.as_ref() else {
                return None;
            };
            let (token_world, token) = read_in(*token);
            let (declaring, type_def) = resolve_generic_definition(token_world, token, references)?;
            let mut arguments_world = None;
            let located = arguments
                .iter()
                .map(|argument| located_layout_argument(argument, &read_in, &mut arguments_world))
                .collect::<Option<Vec<_>>>()?;
            let mut fields = Vec::new();
            for field in type_def.fields().filter(|field| !field.is_static()) {
                fields.push(crate::generics::substitute_sig(
                    &field.signature()?,
                    &located,
                )?);
            }
            layout_declared_value_type(&fields, type_def.declared_layout(), target, &|nested| {
                value_layout_at_depth(
                    nested,
                    declaring,
                    arguments_world,
                    references,
                    target,
                    depth + 1,
                )
            })
            .ok()
        }
        _ => None,
    }
}

/// One type argument of a value-type instantiation, re-expressed for LAYOUT so that it reads the same
/// whichever assembly's fields it is substituted into -- or `None` when it cannot be.
///
/// A reference argument erases to `object`: a layout reads no token of a reference, whose shape is one
/// traced word whatever it names. A value type, and an instantiation of one, keeps its tokens, each
/// MARKED as an argument-world token, and `world` records the single assembly they belong to; a token
/// from a second assembly refuses. A type parameter refuses too, since an open argument has no layout.
fn located_layout_argument<'x>(
    argument: &SigType,
    read_in: &impl Fn(Token) -> (&'x Assembly<'x>, Token),
    world: &mut Option<&'x Assembly<'x>>,
) -> Option<SigType> {
    Some(match argument {
        SigType::Class(_)
        | SigType::SzArray(_)
        | SigType::Array { .. }
        | SigType::String
        | SigType::Object => SigType::Object,
        SigType::GenericInst { definition, .. } if matches!(**definition, SigType::Class(_)) => {
            SigType::Object
        }
        SigType::ValueType(token) => SigType::ValueType(located_token(*token, read_in, world)?),
        SigType::GenericInst {
            definition,
            arguments,
        } => {
            let SigType::ValueType(token) = definition.as_ref() else {
                return None;
            };
            let definition = SigType::ValueType(located_token(*token, read_in, world)?);
            let mut inner = Vec::with_capacity(arguments.len());
            for argument in arguments {
                inner.push(located_layout_argument(argument, read_in, world)?);
            }
            SigType::GenericInst {
                definition: Box::new(definition),
                arguments: inner,
            }
        }
        SigType::Var(_) | SigType::MVar(_) => return None,
        other => other.clone(),
    })
}

/// The definition a generic instantiation's `TypeSpec` names, read in `assembly`: its own row for a `TypeDef`, and through
/// `references` for an imported `TypeRef` ([`Assembly::referenced_type`]).
fn resolve_generic_definition<'x>(
    assembly: &'x Assembly<'x>,
    token: Token,
    references: &[&'x Assembly<'x>],
) -> Option<(&'x Assembly<'x>, TypeDef<'x>)> {
    match token.table() {
        table::TYPE_DEF => Some((assembly, assembly.type_def(token.row())?)),
        _ => referenced_definition(references, assembly, token),
    }
}

/// `token` marked as an argument-world token, with the assembly it is read in recorded in `world` --
/// or `None` when `world` already holds a different assembly.
fn located_token<'x>(
    token: Token,
    read_in: &impl Fn(Token) -> (&'x Assembly<'x>, Token),
    world: &mut Option<&'x Assembly<'x>>,
) -> Option<Token> {
    let (token_world, token) = read_in(token);
    match *world {
        Some(seen) if !core::ptr::eq(seen, token_world) => return None,
        _ => *world = Some(token_world),
    }
    Some(in_argument_world(token))
}

/// A type ARGUMENT re-expressed so that reading it no longer depends on WHICH assembly reads it --
/// the mechanical half of *an argument resolves in the CALLER's world*.
///
/// **THE ONE SHAPE WHOSE MEANING IS A ROW LOOKUP IS A `ValueType` TOKEN**, and this resolves it
/// against the assembly that spelled the instantiation. An ENUM is its underlying integer
/// everywhere, so re-spelling it as that primitive makes it carry no assembly at all, and every
/// downstream layout reader is then correct with no provenance to track. A real STRUCT has no such
/// form -- its size, field offsets and trace map only a row can supply -- so its token is kept and
/// MARKED with [`ARGUMENT_WORLD_BIT`], which carries "read this row in the caller's tables" across
/// the substitution that would otherwise erase where it came from. An instantiation of a value type
/// (`int?`, `KeyValuePair<string, int>`) is rows too, its definition's and its arguments', and every
/// token in it is marked by [`marked_in_argument_world`]. Everything else is already
/// assembly-independent FOR LAYOUT: a primitive is itself, a reference is four bytes and one traced
/// word whatever it names.
///
/// **ONLY AN ARGUMENT THE CALLER WROTE COMES HERE.** A `TypeSpec` the owner wrote around the
/// arguments in force, such as `IEnumerator<KeyValuePair<TKey, TValue>>` in the class library's
/// `Dictionary<TKey, TValue>`, is closed over the list this has already re-expressed, by
/// [`MetadataResolver::laid_out_spec_arguments`]. Marking the closed form here would mark the owner's
/// own rows as the caller's.
///
/// **`None` IS RESERVED FOR AN ARGUMENT THAT NAMES NO VALUE TYPE AT ALL**, which its caller turns
/// into [`crate::build::MonoGap::CrossAssemblyValueTypeArgument`]. A mark this tier cannot resolve
/// is not a guess -- the reader it reaches refuses -- but an argument whose row resolves to nothing
/// in the world that wrote it is refused HERE, where the argument can still be named in the message.
///
/// **THIS IS THE LAYOUT READING AND NEVER THE SPELLING ONE.** The same argument list also
/// produces a canonical spelling, and an enum re-spelled as its underlying integer would put
/// `` Box`1[MyEnum] `` and `` Box`1[System.Int32] `` under ONE tag -- two types, one identity, which
/// is a hazard a cast cannot recover from, since a type test compares exactly that identity. Never
/// hand this to a speller; that is what [`MetadataResolver::type_arguments`] stays un-erased for.
pub(crate) fn caller_resolved_argument<'x>(
    argument: &SigType,
    caller: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> Option<SigType> {
    match argument {
        SigType::ValueType(token) if argument_world_token(*token).is_some() => {
            Some(argument.clone())
        }
        SigType::ValueType(token) => match enum_underlying_sig(caller, *token, references) {
            Some((_, underlying)) => Some(underlying),
            None => resolve_value_type_def(caller, *token, references)
                .map(|_| SigType::ValueType(in_argument_world(*token))),
        },
        // An instantiation of a value type, such as `int?` or `KeyValuePair<string, int>`, is rows of
        // the caller's too: its definition and every type among its own arguments. All of them are
        // marked, so a layout that substitutes this argument into another assembly's definition
        // reads each one in the assembly that wrote it, and a reader that spells it names the type
        // the caller wrote.
        SigType::GenericInst { definition, .. } if matches!(**definition, SigType::ValueType(_)) => {
            marked_in_argument_world(argument, caller, references)
        }
        other => Some(other.clone()),
    }
}

/// [`caller_resolved_argument`] over a whole list, or `None` if any argument has no
/// assembly-independent form.
pub(crate) fn caller_resolved_arguments<'x>(
    arguments: &[SigType],
    caller: &'x Assembly<'x>,
    references: &[&'x Assembly<'x>],
) -> Option<Vec<SigType>> {
    arguments
        .iter()
        .map(|argument| caller_resolved_argument(argument, caller, references))
        .collect()
}

/// The ECMA-335 element byte a value type NORMALIZES to for UNBOX compatibility -- a primitive is
/// itself, an enum is its underlying primitive, and anything else (a real struct) is `None`, meaning
/// only its own exact identity will do.
///
/// This is III.4.32/III.4.33's rule, and it is deliberately the SAME normalization the interpreter
/// applies (`interp.rs`'s `ElemRule::Unbox`: *"the exact type, with an enum standing for its exact
/// underlying primitive"*). The two tiers have to agree about which unbox throws, so the rule is
/// taken from the tier that already implements it rather than re-derived here.
///
/// **THE ELEMENT BYTE IS THE KEY BECAUSE THE COARSER ONES ARE WRONG HERE.** `MirType` collapses
/// `Int32` and `UInt32` to `I32`, and [`primitive_element_kind`] collapses them to one code because
/// it answers a question about WIDTH. Unbox asks about TYPE IDENTITY: an `int` box does NOT unbox as
/// `uint`. II.23.1.16 gives `I4` and `U4` distinct bytes, so it separates exactly the pairs
/// (`int`/`uint`, `byte`/`bool`, `char`/`ushort`) this rule must keep apart.
pub(crate) fn unbox_normal_form<'x>(
    assembly: &'x Assembly<'x>,
    token: Token,
    references: &[&'x Assembly<'x>],
) -> Option<u8> {
    let name = assembly.type_token_name(token)?;
    if let Some(sig) = primitive_sig_type(name.namespace, name.name)
        && has_core_type_scope(assembly, token, references)
    {
        return Some(sig_element_byte(&sig));
    }
    let scoped_owner = type_assembly_ref(assembly, token).and_then(|(_, scope)| {
        references.iter().copied().find(|owner| owner.assembly_name() == Some(scope))
    });
    let (owner, type_def) = match scoped_owner {
        Some(owner) => (owner, owner.find_type(name.namespace, name.name)?),
        None => resolve_value_type_def(assembly, token, references)?,
    };
    let base = owner.type_token_name(type_def.extends())?;
    if (base.namespace, base.name) != ("System", "Enum")
        || !has_core_type_scope(owner, type_def.extends(), references)
    {
        return None;
    }
    let underlying = type_def
        .fields()
        .find(|field| !field.is_static())?
        .signature()?;
    // ECMA-335 6th ed II.14.3 lists the permitted underlying integer types.
    // A shared metadata tag such as CLASS cannot identify the type of a box.
    match underlying {
        SigType::Boolean | SigType::Char | SigType::I1 | SigType::U1 | SigType::I2 | SigType::U2
        | SigType::I4 | SigType::U4 | SigType::I8 | SigType::U8 | SigType::IntPtr | SigType::UIntPtr => {
            Some(sig_element_byte(&underlying))
        }
        _ => None,
    }
}

/// The class two ARRAY ELEMENTS must share for a `castclass`/`isinst` between their ARRAY types to
/// succeed -- ECMA-335 4th ed, III.4.3 notes 2 and 3 ("if Foo can be cast to Bar, then Foo[] can be
/// cast to Bar[]", and "enums are treated as their underlying type"). `None` for an element whose
/// only compatible partner is its own exact identity -- a real struct, and every reference type.
///
/// **THIS IS [`unbox_normal_form`] PLUS EXACTLY ONE FOLD, AND THE DIFFERENCE IS THE POINT.** Unbox
/// asks about TYPE IDENTITY -- an `int` box does not unbox as `uint` -- so it keeps every element
/// byte apart. An array cast is looser in ONE direction: the CLR performs `(uint[])intArr`, so the
/// signed and unsigned byte of each integer width are one class here.
///
/// AND ONLY IN THAT DIRECTION. `BOOLEAN`, `CHAR`, `R4` and `R8` keep their own bytes and fold with
/// nothing, so `(bool[])byteArr` and `(char[])ushortArr` THROW -- both measured against the .NET
/// oracle rather than read off the clause, and both pinned as differential rows.
///
/// **[`primitive_element_kind`] CANNOT SERVE, AND IS WRONG IN FOUR WAYS AT ONCE.** It answers a
/// question about WIDTH, so it collapses `Byte`/`Boolean` into code 2 and `UInt16`/`Char` into code 4
/// (which must be DISTINCT here) while splitting `SByte`/`Byte` and `Int16`/`UInt16` (which must be
/// the SAME here). A cast built on it would accept and reject the wrong rows in both directions,
/// which is worse to debug than no check at all.
///
/// I.8.7 (assignment compatibility) is NOT this rule and using it fails the oracle: its array
/// clause requires both elements to be reference types or interfaces, which makes `int[]` ->
/// `uint[]` illegal -- and the CLR performs it. `castclass` is the looser RUNTIME rule.
pub(crate) fn array_element_cast_class<'x>(
    assembly: &'x Assembly<'x>,
    token: Token,
    references: &[&'x Assembly<'x>],
) -> Option<u8> {
    Some(fold_signed_unsigned(unbox_normal_form(assembly, token, references)?))
}

/// [`array_element_cast_class`] for an element named rather than tokenized -- the closed form of a
/// generic array whose element is a primitive or `String`, which the signature spells as a BYTE and
/// so names no metadata row to resolve.
///
/// `None` for `String` and for every other name that is not a primitive: a reference element's only
/// partner is its own identity, which the descriptor's `element_desc` answers instead.
pub(crate) fn array_element_cast_class_by_name(namespace: &str, name: &str) -> Option<u8> {
    Some(fold_signed_unsigned(sig_element_byte(&primitive_sig_type(
        namespace, name,
    )?)))
}

/// The one fold that separates an ARRAY cast from an UNBOX: the signed and unsigned element byte of
/// each integer width are one class. Shared by both entry points so they cannot drift.
fn fold_signed_unsigned(byte: u8) -> u8 {
    match byte {
        lamella_metadata::signature::element::U1 => lamella_metadata::signature::element::I1,
        lamella_metadata::signature::element::U2 => lamella_metadata::signature::element::I2,
        lamella_metadata::signature::element::U4 => lamella_metadata::signature::element::I4,
        lamella_metadata::signature::element::U8 => lamella_metadata::signature::element::I8,
        lamella_metadata::signature::element::U => lamella_metadata::signature::element::I,
        other => other,
    }
}

/// The array descriptor's cast-class word for an element with no class and no interface tag of its
/// own -- a class, and a real struct.
///
/// **ZERO IS FREE AND THAT IS CHECKED RATHER THAN ASSUMED**: II.23.1.16 assigns no element byte 0
/// (`END` is 0x00 and is not a type), and [`array_element_cast_class`] only ever answers a primitive
/// byte, so no value element can collide with this. A `string[]` therefore cannot match an `int[]`
/// target by carrying a class word that happens to equal one.
pub const ARRAY_CAST_CLASS_NONE: u32 = 0;

/// The `SigType` a `System` primitive's NAME denotes, so a boxed primitive can be normalized by the
/// same element-byte encoding a signature parameter uses. `None` for anything that is not one of
/// them (including `System.Enum` itself, which is abstract and never boxed as such).
fn primitive_sig_type(namespace: &str, name: &str) -> Option<SigType> {
    if namespace != "System" {
        return None;
    }
    Some(match name {
        "Boolean" => SigType::Boolean,
        "Char" => SigType::Char,
        "SByte" => SigType::I1,
        "Byte" => SigType::U1,
        "Int16" => SigType::I2,
        "UInt16" => SigType::U2,
        "Int32" => SigType::I4,
        "UInt32" => SigType::U4,
        "Int64" => SigType::I8,
        "UInt64" => SigType::U8,
        "Single" => SigType::R4,
        "Double" => SigType::R8,
        "IntPtr" => SigType::IntPtr,
        "UIntPtr" => SigType::UIntPtr,
        _ => return None,
    })
}

/// How a signature spells the class library's type of this name, where it has a spelling without a token.
pub(crate) fn sig_type_of_a_core_name(namespace: &str, name: &str) -> Option<SigType> {
    match (namespace, name) {
        ("System", "String") => Some(SigType::String),
        ("System", "Object") => Some(SigType::Object),
        _ => primitive_sig_type(namespace, name),
    }
}

/// The `System` type a closed type ARGUMENT names, for the arguments that name no metadata row: the
/// primitives [`primitive_sig_type`] knows, plus `String`. `None` for everything else, which is the
/// answer that keeps a caller on its existing path rather than guessing at a token's world.
///
/// **THE INVERSE OF [`primitive_sig_type`], AND PINNED TO IT BY TEST RATHER THAN BY READING.** Two
/// spellings of one table is how a case gets added to one and not the other; the test walks every
/// name the forward table admits and asserts the round trip, so a primitive added there fails here
/// until it is added here too. `String` is deliberately in this direction only -- it is not a
/// primitive, it has no boxed payload, and the forward table is asked about boxing.
fn primitive_sig_name(sig: &SigType) -> Option<(&'static str, &'static str)> {
    let name = match sig {
        SigType::Boolean => "Boolean",
        SigType::Char => "Char",
        SigType::I1 => "SByte",
        SigType::U1 => "Byte",
        SigType::I2 => "Int16",
        SigType::U2 => "UInt16",
        SigType::I4 => "Int32",
        SigType::U4 => "UInt32",
        SigType::I8 => "Int64",
        SigType::U8 => "UInt64",
        SigType::R4 => "Single",
        SigType::R8 => "Double",
        SigType::IntPtr => "IntPtr",
        SigType::UIntPtr => "UIntPtr",
        SigType::String => "String",
        _ => return None,
    };
    Some(("System", name))
}

/// The `System` type an array ELEMENT names when a signature spells it with one element-type byte and
/// no metadata row: everything [`primitive_sig_name`] names, plus `Object`.
///
/// **`Object` BELONGS HERE AND NOT THERE.** [`primitive_sig_name`] is pinned as the exact inverse of
/// [`primitive_sig_type`], a table `Object` is not in because it has no boxed payload. An array
/// element is asked only for a name to find, a width and a kind, and for those `object` is as
/// row-free as `string`: `ELEMENT_TYPE_OBJECT` is a single byte, so `List<object>`'s backing array
/// is found by name and rebased like `List<string>`'s.
pub(crate) fn row_free_element_name(sig: &SigType) -> Option<(&'static str, &'static str)> {
    match sig {
        SigType::Object => Some(("System", "Object")),
        other => primitive_sig_name(other),
    }
}

/// The description of an array whose element is the row-free `System` type `namespace.name`
/// ([`row_free_element_name`]), under the identity `element` a build gives that type.
///
/// The width, kind and cast class are read from the frozen tables by name rather than restated, so
/// an element allocated through a type parameter and one allocated with no instruction naming it
/// cannot disagree. `String` and `Object` are in none of the tables and take the reference answer:
/// one traced word, whose only partner in a cast is its own identity.
fn row_free_array_element(namespace: &str, name: &str, element: TypeHandle) -> ArrayElement {
    ArrayElement {
        component: None,
        handle: lamella_ir::array_handle(element),
        element: Some(element),
        element_size: primitive_value_size(namespace, name).unwrap_or(4),
        element_cast_class: array_element_cast_class_by_name(namespace, name)
            .map_or(ARRAY_CAST_CLASS_NONE, u32::from),
        element_kind: primitive_element_kind(namespace, name).unwrap_or(ELEMENT_KIND_REFERENCE),
    }
}

/// Lowers the given methods of an `assembly` to MIR as one module: a call from one of them
/// to another resolves to the callee's index in `methods` (so pass them in the order you
/// will give a module lowering such as [`crate::arm32::lower_module`], the entry first), and
/// each method's arguments and locals are typed from its signature.
///
/// Errors if a method has no CIL body, or if a body cannot be lowered.
pub fn lower_methods(assembly: &Assembly, methods: &[Method]) -> Result<Vec<Function>, CilError> {
    lower_methods_with_references(assembly, methods, &[])
}

/// As [`lower_methods`], but with the REFERENCED assemblies attached -- which is what the object
/// build does, and therefore what a diagnostic must do to reproduce the build's typing.
///
/// Without them the resolver types a program as though corlib did not exist, so a cross-assembly
/// `ValueType`/enum resolves differently and a whole family of type answers changes. That makes the
/// reference-less form capable of FINDING a verifier error and incapable of certifying one is
/// absent -- which is a distinction a tool built to explain refusals has to get right.
pub fn lower_methods_with_references<'a>(
    assembly: &'a Assembly<'a>,
    methods: &[Method<'a>],
    references: &[&'a Assembly<'a>],
) -> Result<Vec<Function>, CilError> {
    let rids: Vec<u32> = methods.iter().map(Method::rid).collect();
    let resolver = MetadataResolver::for_module(assembly, &rids).with_references(references);
    let target = TargetLayout::ilp32();
    methods
        .iter()
        .map(|method| {
            let body = method.body().ok_or(CilError::MissingBody)?;
            let (arg_types, local_types) = slot_types(assembly, method, &target)?;
            let returns = declared_return(assembly, method, &target)?;
            let (arg_narrow, local_narrow) = narrowing_of(assembly, method, references);
            lower_method_typed(
                &body,
                &resolver,
                &arg_types,
                &local_types,
                returns,
                crate::cil::Narrowing {
                    args: &arg_narrow,
                    locals: &local_narrow,
                    pointees: &[],
                },
            )
            .map(|(func, _)| func)
        })
        .collect()
}

/// Like [`lower_methods`], but also returns each method's [`crate::cil::CilSourceMap`] (the MIR-block
/// to CIL-offset map a debug line table is built from). So a whole multi-method program lowers WITH
/// debug info and its CROSS-METHOD CALLS RESOLVE -- unlike single-method `cil::lower_method_debug`,
/// which `UnresolvedCall`-panics on a call to another method. Pair with `arm32::lower_module_debug`.
pub fn lower_methods_debug(
    assembly: &Assembly,
    methods: &[Method],
) -> Result<(Vec<Function>, Vec<crate::cil::CilSourceMap>), CilError> {
    let rids: Vec<u32> = methods.iter().map(Method::rid).collect();
    let resolver = MetadataResolver::for_module(assembly, &rids);
    let target = TargetLayout::ilp32();
    let mut funcs = Vec::with_capacity(methods.len());
    let mut maps = Vec::with_capacity(methods.len());
    for method in methods {
        let body = method.body().ok_or(CilError::MissingBody)?;
        let (arg_types, local_types) = slot_types(assembly, method, &target)?;
        let returns = declared_return(assembly, method, &target)?;
        let (arg_narrow, local_narrow) = narrowing_of(assembly, method, &[]);
        let (func, map) = lower_method_typed(
            &body,
            &resolver,
            &arg_types,
            &local_types,
            returns,
            crate::cil::Narrowing {
                args: &arg_narrow,
                locals: &local_narrow,
                pointees: &[],
            },
        )?;
        funcs.push(func);
        maps.push(map);
    }
    Ok((funcs, maps))
}

/// A method's argument and local MIR types, from its signature and local-variable
/// signature; a type the backend does not lower yet falls back to `int32`.
///
/// Public so a DIAGNOSTIC types a method exactly as [`lower_methods_with_references`] does. A tool
/// that computed its own slot types would be reporting a different program from the one the build
/// lowers, which is the failure the MIR dump already paid for once by lowering without references.
///
/// **THE `int32` FALLBACK IS KEPT EVERYWHERE EXCEPT ONE SHAPE, AND THAT NARROWNESS IS DELIBERATE.**
/// `mir_type` answers `None` for `void`, `!n`, `!!n` and function pointers as well, and which of
/// those actually reach a slot in a real program is a measurement nobody has taken -- refusing them
/// all would trade one known silent wrong answer for an unknown loud one. So only the case that
/// provably miscompiles today refuses: an instantiation of a VALUE type, asked of
/// [`crate::generics::is_value_type_instantiation`] rather than spelled out here, because the build's own
/// typing path has to refuse the identical shape and two hand-written arms are how the pair drifted.
///
/// **A REFUSAL HERE IS HALF A FIX.** This function types what a diagnostic reads;
/// `build::mir_type` types what the image is emitted from. Landed here alone, the MIR dump becomes
/// honest and every image keeps miscompiling, with a unit test over this function green throughout.
pub fn slot_types(
    assembly: &Assembly,
    method: &Method,
    target: &TargetLayout,
) -> Result<(Vec<MirType>, Vec<MirType>), CilError> {
    let typed = |sig: &SigType| slot_type(sig, assembly, target);
    let mut arg_types = Vec::new();
    if let Some(signature) = method.signature() {
        if signature.has_this {
            arg_types.push(MirType::ManagedPtr);
        }
        for param in &signature.parameters {
            arg_types.push(typed(param)?);
        }
    }
    let local_types = method
        .local_variables()
        .iter()
        .map(&typed)
        .collect::<Result<Vec<MirType>, CilError>>()?;
    Ok((arg_types, local_types))
}

/// The result type a method's signature declares, typed by [`slot_types`]' rule. Public for the
/// reason that one is: a diagnostic that read the result off the body would report a method whose
/// every path throws as returning nothing, which is not the program the build lowers.
pub fn declared_return(
    assembly: &Assembly,
    method: &Method,
    target: &TargetLayout,
) -> Result<crate::cil::Returns, CilError> {
    crate::cil::Returns::declared(method.signature().as_ref(), |sig| {
        slot_type(sig, assembly, target)
    })
}

/// One slot's MIR type, by [`slot_types`]' rule.
fn slot_type(
    sig: &SigType,
    assembly: &Assembly,
    target: &TargetLayout,
) -> Result<MirType, CilError> {
    if crate::generics::is_value_type_instantiation(sig) {
        return instantiated_value_type_slot(sig, assembly, &[], target).ok_or_else(|| {
            CilError::GenericValueTypeSlot(
                crate::generics::spell_sig(assembly, sig)
                    .unwrap_or_else(|| String::from("an unnameable value-type instantiation")),
            )
        });
    }
    Ok(mir_type(sig, assembly, target).unwrap_or(MirType::I32))
}

/// The ONE table of `call` targets this backend FOLDS into an [`Intrinsic`] instead of emitting a
/// call to the method's own body. Keyed on exactly the data both a call site and the
/// `[RuntimeProvided]` seam census hold -- the declaring type's name, the method's name, and its
/// parameter signature -- so the two cannot answer differently about the same method. That matters
/// because a folded target's body is UNREACHABLE by any call: a seam left as a silent placeholder is
/// not a live wrong answer if every call to it was folded here, and a census that does not ask this
/// question reports it as one. (`synthesized_seam_body` is the same discipline for the other half of
/// a seam's fate: one place decides, and the report asks THAT place rather than restating it.)
///
/// The fold is only reachable for the call KINDS each arm of [`MetadataResolver::call_info`] admits;
/// this answers what the table claims, not which call sites reach it.
#[must_use]
pub fn folded_intrinsic(
    namespace: &str,
    type_name: &str,
    method_name: Option<&str>,
    parameters: &[SigType],
) -> Option<Intrinsic> {
    Some(match (namespace, type_name, method_name?) {
        ("System.Diagnostics", "Debug", "WriteLine") => Intrinsic::DebugWriteLine,
        ("System", "Console", "WriteLine") if matches!(parameters, [SigType::I4]) => {
            Intrinsic::ConsoleWriteLineInt
        }
        ("System", "String", "op_Equality")
            if matches!(parameters, [SigType::String, SigType::String]) =>
        {
            Intrinsic::StringEquals
        }
        ("System", "Object" | "Attribute", ".ctor") => Intrinsic::ObjectCtor,
        ("System", "Array", "GetLength") => Intrinsic::ArrayGetLength,
        ("System", "String", "Concat")
            if (2..=4).contains(&parameters.len())
                && parameters.iter().all(|p| matches!(p, SigType::String)) =>
        {
            Intrinsic::StringConcat
        }
        ("System", "Int32", "ToString") if parameters.is_empty() => Intrinsic::IntToString,
        ("System.Runtime.CompilerServices", "RuntimeHelpers", "InitializeArray") if parameters.len() == 2 => {
            Intrinsic::InitializeArray
        }
        _ => return None,
    })
}

/// [`folded_intrinsic`] asked of a resolved call target -- the form the lowering's own arms use, so
/// every predicate below is a view of the one table rather than a second copy of it.
fn intrinsic_of(method: &ResolvedMethod) -> Option<Intrinsic> {
    let declaring = method.declaring_type?;
    folded_intrinsic(
        declaring.namespace,
        declaring.name,
        method.name,
        method
            .signature
            .as_ref()
            .map_or(&[][..], |sig| sig.parameters.as_slice()),
    )
}

/// Whether a resolved method is `System.Diagnostics.Debug.WriteLine`.
fn is_debug_writeline(method: &ResolvedMethod) -> bool {
    matches!(intrinsic_of(method), Some(Intrinsic::DebugWriteLine))
}

/// Whether a resolved method is `System.Console.WriteLine(int)` -- the single-`int` overload,
/// distinguished from the many other `WriteLine` overloads by its parameter type.
fn is_console_writeline_int(method: &ResolvedMethod) -> bool {
    matches!(intrinsic_of(method), Some(Intrinsic::ConsoleWriteLineInt))
}

/// Whether a resolved method is a parameterless base-class constructor the lowering treats as a no-op:
/// `System.Object::.ctor()` (the universal base a derived ctor chains to) or `System.Attribute::.ctor()`
/// (so a user-defined attribute class -- e.g. a clean-room `[UnmanagedCallersOnly]` -- lowers; an
/// attribute's ctor is never run on this target, attributes being pure metadata).
fn is_noop_base_ctor(method: &ResolvedMethod) -> bool {
    matches!(intrinsic_of(method), Some(Intrinsic::ObjectCtor))
}

/// Whether a resolved method is `System.Array::GetLength(int)` -- the per-dimension length accessor
/// (used to loop over an array, including `int[,]`); the lowering reads it from the array header.
fn is_array_getlength(method: &ResolvedMethod) -> bool {
    matches!(intrinsic_of(method), Some(Intrinsic::ArrayGetLength))
}

/// Whether a resolved method is `System.String::op_Equality(string, string)` (the `==` operator).
fn is_string_op_equality(method: &ResolvedMethod) -> bool {
    matches!(intrinsic_of(method), Some(Intrinsic::StringEquals))
}

/// Whether a resolved method is a fixed-arity `System.String::Concat(string, ...)` -- the 2-, 3-, or
/// 4-string overloads `a + b`, `a + b + c`, `a + b + c + d` emit. The front end flattens a `+`
/// chain into ONE call at the arity of its pieces, so these three cover a chain of up to four.
fn is_string_concat(method: &ResolvedMethod) -> bool {
    matches!(intrinsic_of(method), Some(Intrinsic::StringConcat))
}

/// Whether a resolved method is `System.Int32::ToString()` -- the no-argument decimal formatter
/// (`i.ToString()`). The receiver is a managed pointer to the int. (The format-string and
/// `IFormatProvider` overloads are not recognized.)
fn is_int32_tostring(method: &ResolvedMethod) -> bool {
    matches!(intrinsic_of(method), Some(Intrinsic::IntToString))
}

/// Decodes a `#US` entry (UTF-16 code units plus a trailing flag byte) to its CODE UNITS.
///
/// Units, not a [`String`], and that is the whole point of this function's shape. Ending in
/// `String::from_utf16_lossy` and handing back text, which the `ldstr` lowering then re-encodes to
/// UTF-16, is a round trip through a type that CANNOT HOLD a lone surrogate: `"a\u{D800}b"` reached every
/// backend as `"a\u{FFFD}b"`, in EVERY tier including the default one whose storage is UTF-16 and can
/// hold it perfectly well.
///
/// The `#US` heap is UTF-16 and a Lamella string is UTF-16 at the managed level, so text is not on the
/// path at all; the one consumer that genuinely wants bytes (a semihosting console write) converts for
/// itself, where the loss is in a diagnostic rather than in the program's data.
fn decode_user_string(raw: &[u8]) -> Vec<u16> {
    let units = raw.len().saturating_sub(1) / 2;
    (0..units)
        .map(|i| u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_string_ctor_rule_distinguishes_a_repeated_unit_from_an_array() {
        use SigType::{Char, I4, SzArray};
        let arr = |t: SigType| SzArray(alloc::boxed::Box::new(t));

        assert_eq!(
            string_ctor_form(&[arr(Char)]),
            Some(StringCtorForm::WholeArray),
            "String(char[])"
        );
        assert_eq!(
            string_ctor_form(&[arr(Char), I4, I4]),
            Some(StringCtorForm::Window),
            "String(char[], int, int)"
        );

        assert_eq!(string_ctor_form(&[Char, I4]), Some(StringCtorForm::Repeat));
        assert_eq!(string_ctor_form(&[I4, I4]), None);
        assert_eq!(string_ctor_form(&[Char, I4, I4]), None);
        assert_eq!(string_ctor_form(&[arr(I4), I4, I4]), None, "int[] is not char[]");
        assert_eq!(string_ctor_form(&[SigType::String]), None, "String(string)");
        assert_eq!(string_ctor_form(&[]), None, "the parameterless form");
    }

    #[test]
    fn decodes_a_user_string() {
        assert_eq!(decode_user_string(&[0x48, 0x00, 0x69, 0x00, 0x00]), [0x48, 0x69]);
        assert_eq!(
            decode_user_string(&[0x61, 0x00, 0x00, 0xD8, 0x62, 0x00, 0x00]),
            [0x0061, 0xD800, 0x0062]
        );
    }

    #[test]
    fn extern_symbol_encodes_param_types_for_overloads() {
        let none = |_t: Token| -> Option<String> { None };
        assert_eq!(
            extern_method_symbol(
                "System",
                "Math",
                "Max",
                &[SigType::I4, SigType::I4],
                &SigType::I4,
                &none
            ),
            "System.Math.Max.ii.i"
        );
        assert_eq!(
            extern_method_symbol(
                "System",
                "Math",
                "Max",
                &[SigType::I8, SigType::I8],
                &SigType::I8,
                &none
            ),
            "System.Math.Max.ll.l"
        );
        assert_eq!(
            extern_method_symbol("", "MathLib", "Answer", &[], &SigType::I4, &none),
            "MathLib.Answer..i"
        );
        assert_eq!(
            extern_method_symbol("", "MathLib", "Reset", &[], &SigType::Void, &none),
            "MathLib.Reset..v"
        );
    }

    #[test]
    fn extern_symbol_separates_conversion_operators_that_differ_only_in_return_type() {
        let names = |t: Token| match t.0 {
            1 => Some(String::from("System.Device.Gpio.PinValue")),
            _ => None,
        };
        let pv = SigType::ValueType(Token(1));
        let symbol = |ret: SigType| {
            extern_method_symbol(
                "System.Device.Gpio",
                "PinValue",
                "op_Explicit",
                &[pv.clone()],
                &ret,
                &names,
            )
        };
        let to_byte = symbol(SigType::U1);
        let to_int = symbol(SigType::I4);
        let to_bool = symbol(SigType::Boolean);
        assert_ne!(to_byte, to_int, "byte and int conversions are distinct");
        assert_ne!(to_int, to_bool, "int and bool conversions are distinct");
        assert_ne!(to_byte, to_bool, "byte and bool conversions are distinct");
        assert_eq!(
            to_bool,
            "System.Device.Gpio.PinValue.op_Explicit.VSystem.Device.Gpio.PinValue;.z"
        );
    }

    #[test]
    fn extern_symbol_encodes_type_identity_of_reference_and_value_params() {
        let names = |t: Token| match t.0 {
            1 => Some(String::from("System.DateTime")),
            2 => Some(String::from("System.TimeSpan")),
            _ => None,
        };
        let dt = SigType::ValueType(Token(1));
        let ts = SigType::ValueType(Token(2));
        assert_eq!(
            extern_method_symbol(
                "System",
                "DateTime",
                "op_Subtraction",
                &[dt.clone(), dt.clone()],
                &ts,
                &names
            ),
            "System.DateTime.op_Subtraction.VSystem.DateTime;VSystem.DateTime;.VSystem.TimeSpan;"
        );
        assert_eq!(
            extern_method_symbol(
                "System",
                "DateTime",
                "op_Subtraction",
                &[dt.clone(), ts.clone()],
                &dt,
                &names
            ),
            "System.DateTime.op_Subtraction.VSystem.DateTime;VSystem.TimeSpan;.VSystem.DateTime;"
        );
        assert_eq!(
            extern_method_symbol(
                "System",
                "Array",
                "Sort",
                &[SigType::SzArray(Box::new(SigType::I4))],
                &SigType::Void,
                &names
            ),
            "System.Array.Sort.ai.v"
        );
        assert_eq!(
            extern_method_symbol(
                "System",
                "Int32",
                "TryParse",
                &[SigType::String, SigType::ByRef(Box::new(SigType::I4))],
                &SigType::Boolean,
                &names
            ),
            "System.Int32.TryParse.qri.z"
        );
    }



    /// THE ARRAY-ELEMENT CAST CLASS, PINNED ROW BY ROW AGAINST THE .NET ORACLE.
    ///
    /// Every row here is a cast the differential puts to .NET directly, so its expected value is
    /// measured rather than derived: ECMA-335 4th ed III.4.3 note 2 says "if Foo can be
    /// cast to Bar, then Foo[] can be cast to Bar[]" and does not enumerate which primitives those
    /// are, so the fold is fixed by the oracle and pinned here.
    ///
    /// I.8.7 (assignment compatibility) is the WRONG clause and would fail half of these: its
    /// array rule requires reference elements, making `int[]` -> `uint[]` illegal where the CLR
    /// performs it.
    /// THE FOUR SHAPES A `TypeSpec` ELEMENT CAN BE, AND WHICH OF THEM A COLLECTOR MAY TRACE.
    ///
    /// Three consumers read this one word and none of them can tell a wrong answer from a right
    /// one: the collector strides and traces by it, `Array.GetValue` boxes or reads by it, and an
    /// `(object[])` cast accepts or refuses by it. The two REFERENCE rows are the ones that were
    /// wrong, and the `Pair<int>` row is the one that must not follow them.
    #[test]
    fn a_type_spec_element_is_a_reference_only_where_the_signature_says_so() {
        let boxed = alloc::boxed::Box::new;
        let inst = |definition: SigType| SigType::GenericInst {
            definition: boxed(definition),
            arguments: alloc::vec![SigType::I4],
        };
        let class = SigType::Class(Token::new(table::TYPE_DEF, 1));
        let value = SigType::ValueType(Token::new(table::TYPE_DEF, 2));

        assert_eq!(
            type_spec_element_kind(Some(&SigType::SzArray(boxed(SigType::I4)))),
            ELEMENT_KIND_REFERENCE,
            "a nested array's elements are references, and a collector must trace them"
        );
        assert_eq!(
            type_spec_element_kind(Some(&SigType::Array {
                element: boxed(SigType::I4),
                rank: 2,
            })),
            ELEMENT_KIND_REFERENCE
        );
        assert_eq!(type_spec_element_kind(Some(&inst(class))), ELEMENT_KIND_REFERENCE);
        assert_eq!(
            type_spec_element_kind(Some(&inst(value))),
            ELEMENT_KIND_OPAQUE,
            "a generic STRUCT element is a value: tracing it would follow its first field as a pointer"
        );
        assert_eq!(type_spec_element_kind(None), ELEMENT_KIND_OPAQUE);
    }

    #[test]
    fn pointer_elements_have_the_same_untraced_kind_at_every_rank() {
        for ty in [
            SigType::Void,
            SigType::I1,
            SigType::I8,
            SigType::ValueType(Token::new(table::TYPE_DEF, 1)),
            SigType::Pointer(alloc::boxed::Box::new(SigType::I4)),
        ] {
            let pointer = SigType::Pointer(alloc::boxed::Box::new(ty));
            assert_eq!(type_spec_element_kind(Some(&pointer)), 0xFC);
            assert_eq!(sig_element_kind(&pointer), 0xFC);
            assert_eq!(sig_element_kind(&SigType::SzArray(alloc::boxed::Box::new(pointer))),
                ELEMENT_KIND_REFERENCE);
        }
    }

    /// EVERY ARRAY-FORM DESCRIPTOR IS THE SAME LENGTH, and `System.String`'s is the one that can
    /// drift: it is the only reference type whose descriptor takes the array form, and it is built
    /// from a constant rather than at an allocation site. An array's itable is found at a CONSTANT
    /// offset -- there is no `nrefs` to compute one from -- so a short string descriptor would put
    /// its count word where a reader is compiled to expect the cast class, and the reader would take
    /// the first itable ENTRY's tag for an entry count.
    #[test]
    fn the_string_descriptor_is_as_long_as_every_other_array_descriptor() {
        let words = string_descriptor_words(0x1234_5678);
        assert_eq!(
            words.len(),
            ARRAY_DESC_WORDS,
            "the itable follows the words, and its offset is this count"
        );
        assert_eq!(
            words[ARRAY_DESC_WORDS - 1],
            ARRAY_CAST_CLASS_NONE,
            "a string's storage is not an array anyone casts as one, so its cast class is NONE -- \
             and the word must be PRESENT to say so, not merely absent"
        );
        assert_eq!(
            ARRAY_ITABLE_OFFSET as usize,
            ARRAY_DESC_WORDS * 4,
            "the constant the backends read with is derived from the count, not restated"
        );
    }

    #[test]
    fn an_array_element_cast_class_folds_sign_and_nothing_else() {
        let class = |name: &str| {
            array_element_cast_class_by_name("System", name).expect("a primitive has a class")
        };
        assert_eq!(class("Int32"), class("UInt32"), "(uint[])intArr succeeds");
        assert_eq!(class("SByte"), class("Byte"), "(sbyte[])byteArr succeeds");
        assert_eq!(class("Int16"), class("UInt16"));
        assert_eq!(class("Int64"), class("UInt64"));
        assert_eq!(class("IntPtr"), class("UIntPtr"));

        assert_ne!(class("Byte"), class("Boolean"), "(bool[])byteArr THROWS");
        assert_ne!(class("UInt16"), class("Char"), "(char[])ushortArr THROWS");
        assert_ne!(class("Int32"), class("Int64"), "(long[])intArr THROWS");
        assert_ne!(class("Int32"), class("Single"), "(float[])intArr THROWS");
        assert_ne!(class("Single"), class("Double"));

        assert_eq!(array_element_cast_class_by_name("System", "String"), None);
        assert_eq!(array_element_cast_class_by_name("System", "Object"), None);
        assert_eq!(array_element_cast_class_by_name("Foo", "Int32"), None);
    }

    /// THE CONTROL, AND IT IS THE REASON THE FUNCTION ABOVE EXISTS: the element KIND cannot answer
    /// this question, and is wrong in BOTH directions at once.
    ///
    /// `primitive_element_kind` answers a question about WIDTH -- what a collector strides by -- so
    /// it must collapse types an array cast has to tell apart, and split ones it has to join. If a
    /// future change made these two agree, one of them would have stopped answering its own
    /// question.
    #[test]
    fn the_element_kind_cannot_answer_the_cast_question() {
        let kind = |name: &str| primitive_element_kind("System", name).expect("a primitive kind");
        assert_eq!(kind("Byte"), kind("Boolean"));
        assert_eq!(kind("UInt16"), kind("Char"));
        assert_ne!(kind("SByte"), kind("Byte"));
        assert_ne!(kind("Int16"), kind("UInt16"));
    }

    #[test]
    fn the_frozen_primitive_element_codes_match_the_runtime_enum() {
        for (name, code) in [
            ("SByte", 1),
            ("Byte", 2),
            ("Boolean", 2),
            ("Int16", 3),
            ("UInt16", 4),
            ("Char", 4),
            ("Int32", 5),
            ("UInt32", 5),
            ("Int64", 6),
            ("UInt64", 6),
            ("Single", 7),
            ("Double", 8),
        ] {
            assert_eq!(
                primitive_element_kind("System", name),
                Some(code),
                "System.{name} must carry the frozen code {code}"
            );
        }
        assert_eq!(primitive_element_kind("System", "String"), None);
        assert_eq!(primitive_element_kind("System", "Object"), None);
        assert_eq!(primitive_element_kind("MyApp", "Int32"), None);
    }

    #[test]
    fn the_fold_table_answers_the_seam_census_and_the_lowering_alike() {
        use SigType::{I4, Object, String as Str};
        assert_eq!(
            folded_intrinsic("System", "String", Some("Concat"), &[Str, Str]),
            Some(Intrinsic::StringConcat)
        );
        assert_eq!(
            folded_intrinsic("System", "String", Some("Concat"), &[Str, Str, Str, Str]),
            Some(Intrinsic::StringConcat)
        );
        assert_eq!(
            folded_intrinsic("System", "String", Some("Concat"), &[Object, Object]),
            None
        );
        assert_eq!(
            folded_intrinsic("System", "String", Some("Concat"), &[Str]),
            None
        );
        assert_eq!(
            folded_intrinsic("System", "Array", Some("GetLength"), &[I4]),
            Some(Intrinsic::ArrayGetLength)
        );
        assert_eq!(
            folded_intrinsic("System", "Int32", Some("ToString"), &[]),
            Some(Intrinsic::IntToString)
        );
        assert_eq!(
            folded_intrinsic("System", "Int32", Some("ToString"), &[Str]),
            None,
            "the format-string overload is a real call"
        );
        assert_eq!(
            folded_intrinsic("System.Runtime.CompilerServices", "RuntimeHelpers", Some("InitializeArray"), &[Object, I4]),
            Some(Intrinsic::InitializeArray)
        );
        assert_eq!(
            folded_intrinsic("System", "String", Some("op_Equality"), &[Str, Str]),
            Some(Intrinsic::StringEquals)
        );
        assert_eq!(
            folded_intrinsic("System", "Object", Some(".ctor"), &[]),
            Some(Intrinsic::ObjectCtor)
        );
        assert_eq!(
            folded_intrinsic("System", "Console", Some("WriteLine"), &[I4]),
            Some(Intrinsic::ConsoleWriteLineInt)
        );
        assert_eq!(
            folded_intrinsic("System", "Console", Some("WriteLine"), &[Str]),
            None,
            "only the single-int overload is folded"
        );
        assert_eq!(
            folded_intrinsic("System.Diagnostics", "Debug", Some("WriteLine"), &[Str]),
            Some(Intrinsic::DebugWriteLine)
        );
        assert_eq!(
            folded_intrinsic("MyApp", "String", Some("Concat"), &[Str, Str]),
            None
        );
        assert_eq!(folded_intrinsic("System", "String", None, &[]), None);
    }

    #[test]
    fn the_array_marker_cannot_collide_with_a_payload_or_an_element_kind() {
        assert!(
            ARRAY_DESC_MARK > 0x0010_0000,
            "the marker must sit far above any real payload size"
        );
        assert_eq!(ARRAY_DESC_MARK & ARRAY_DESC_MARK_MASK, ARRAY_DESC_MARK);
        for rank in 1u32..=8 {
            let word = ARRAY_DESC_MARK | rank;
            assert_eq!(word & ARRAY_DESC_MARK_MASK, ARRAY_DESC_MARK, "rank {rank}");
            assert_eq!(word & !ARRAY_DESC_MARK_MASK, rank, "rank {rank} round-trips");
        }
        assert_eq!(ELEMENT_KIND_REFERENCE, 0);
        for (name, _) in [("SByte", ()), ("Double", ())] {
            assert_ne!(
                primitive_element_kind("System", name),
                Some(ELEMENT_KIND_REFERENCE)
            );
        }
        assert!(
            !(1..=8).contains(&ELEMENT_KIND_OPAQUE),
            "OPAQUE must not alias a frozen primitive code"
        );
        assert_ne!(ELEMENT_KIND_OPAQUE, ELEMENT_KIND_REFERENCE);
        // Arrays of characters and unsigned 16-bit integers share an element kind.
        assert_eq!(
            ELEMENT_KIND_UTF16_UNIT,
            primitive_element_kind("System", "Char").expect("Char is a frozen primitive"),
            "the char array kind"
        );
        assert_eq!(
            primitive_element_kind("System", "UInt16"),
            Some(ELEMENT_KIND_UTF16_UNIT),
            "Char and UInt16 share one frozen code"
        );
    }

    /// `primitive_sig_name` is the INVERSE of `primitive_sig_type`, walked rather than read.
    ///
    /// Two spellings of one table is the shape where a case gets added to one and not the other, and
    /// that is easy to get wrong. The loop is over the forward table's own names, so
    /// a primitive added there and forgotten here fails HERE -- which is the direction that matters,
    /// because the reverse map is what decides an array element's width and its collector kind.
    #[test]
    fn a_primitive_name_round_trips_through_both_tables() {
        let names = [
            "Boolean", "Char", "SByte", "Byte", "Int16", "UInt16", "Int32", "UInt32", "Int64",
            "UInt64", "Single", "Double", "IntPtr", "UIntPtr",
        ];
        for name in names {
            let sig = primitive_sig_type("System", name)
                .unwrap_or_else(|| panic!("{name} is in the forward table"));
            assert_eq!(
                primitive_sig_name(&sig),
                Some(("System", name)),
                "{name} must round-trip back to its own name"
            );
        }
        assert_eq!(
            primitive_sig_name(&SigType::String),
            Some(("System", "String"))
        );
        assert_eq!(primitive_sig_type("System", "String"), None);
        assert_eq!(primitive_sig_name(&SigType::Object), None);
        assert_eq!(
            primitive_sig_name(&SigType::SzArray(Box::new(SigType::I4))),
            None
        );
        assert_eq!(primitive_sig_name(&SigType::Var(0)), None);
    }

    /// The three codes reserved for generics must not alias a byte the tag already emits, or the
    /// first generic signature would be indistinguishable from an existing overload.
    #[test]
    fn the_reserved_generic_element_codes_alias_nothing_the_tag_emits() {
        use lamella_metadata::signature::element;
        let emitted = [
            SigType::Void,
            SigType::Boolean,
            SigType::Char,
            SigType::I1,
            SigType::U1,
            SigType::I2,
            SigType::U2,
            SigType::I4,
            SigType::U4,
            SigType::I8,
            SigType::U8,
            SigType::R4,
            SigType::R8,
            SigType::String,
            SigType::Pointer(Box::new(SigType::I4)),
            SigType::ByRef(Box::new(SigType::I4)),
            SigType::ValueType(lamella_token::Token::new(2, 1)),
            SigType::Class(lamella_token::Token::new(2, 1)),
            SigType::Array {
                element: Box::new(SigType::I4),
                rank: 2,
            },
            SigType::TypedByRef,
            SigType::IntPtr,
            SigType::UIntPtr,
            SigType::Object,
            SigType::SzArray(Box::new(SigType::I4)),
        ];
        let used: Vec<u8> = emitted.iter().map(sig_element_byte).collect();
        for reserved in [element::VAR, element::GENERICINST, element::MVAR] {
            assert!(
                !used.contains(&reserved),
                "reserved generic code {reserved:#04x} already names an emitted parameter kind"
            );
        }
        let mut sorted = used.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), used.len(), "two parameter kinds share one byte");
    }
}

/// Select by parameter type. Only a character array may supply a data pointer.
pub(crate) fn string_ctor_form(params: &[SigType]) -> Option<StringCtorForm> {
    use SigType::{Char, I4, SzArray};
    match params {
        [Char, I4] => Some(StringCtorForm::Repeat),
        [SzArray(element)] if **element == Char => Some(StringCtorForm::WholeArray),
        [SzArray(element), I4, I4] if **element == Char => Some(StringCtorForm::Window),
        _ => None,
    }
}

/// The constructor a constructor body forwards its leading arguments to, in position, and how many
/// it forwards: the `call` in `ldarg.0; ldarg.1; ..; ldarg.K; call base..ctor` with `1 <= K <=
/// arity`, then any number of stores into the constructing type's OWN fields, then `ret` (`nop`s
/// ignored, which is what a Debug build emits). `None` for a body of any other shape.
///
/// **IT IS WRITTEN AS A SHAPE TEST RATHER THAN A DATA-FLOW ONE ON PURPOSE.** The question being
/// asked is narrow -- did argument 1 arrive at `System.Exception`'s constructor still being
/// argument 1 -- and a shape that does not match is not a body this can reason about, so it is
/// declined. Widening it means recognizing MORE shapes, never trusting an unrecognized one.
///
/// **THE STORES AFTER THE CALL ARE THE ONE WIDENING, AND THEY CANNOT TOUCH THE MESSAGE.** Each is
/// `ldarg.0`, one value (an argument or a constant), and a `stfld` into a field `own_fields` lists --
/// a field the constructing type declares itself, never `System.Exception`'s `_message`. That is the
/// shape of `WebException(string message) : base(message) { _status = ...; }` and of a driver's
/// `SensorError(string message, int code) : base(message) { Code = code; }`, whose message .NET
/// reports as the one passed in.
fn positional_base_forward(
    code: &[lamella_cil::Instruction],
    arity: usize,
    own_fields: &[Token],
) -> Option<(Token, usize)> {
    let mut code = code.iter().filter(|inst| inst.opcode != Opcode::Nop);
    let mut wanted = 0u16;
    let forwarded = loop {
        let inst = code.next()?;
        match argument_slot(inst) {
            Some(slot) if slot == wanted && usize::from(slot) <= arity => wanted += 1,
            None if inst.opcode == Opcode::Call && wanted >= 2 => {
                let Operand::Token(token) = inst.operand else {
                    return None;
                };
                break (token, usize::from(wanted) - 1);
            }
            _ => return None,
        }
    };
    loop {
        let inst = code.next()?;
        match (inst.opcode, argument_slot(inst)) {
            (Opcode::Ret, _) => return code.next().is_none().then_some(forwarded),
            (_, Some(0)) => {
                let value = code.next()?;
                let is_value = argument_slot(value).is_some_and(|slot| slot >= 1)
                    || matches!(
                        value.opcode,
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
                            | Opcode::LdcI8
                            | Opcode::LdcR4
                            | Opcode::LdcR8
                            | Opcode::Ldnull
                            | Opcode::Ldstr
                    );
                let store = code.next()?;
                let own = matches!(store.operand, Operand::Token(field) if own_fields.contains(&field));
                if !is_value || store.opcode != Opcode::Stfld || !own {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

/// The argument slot an instruction loads (`this` is 0), or `None` when it loads none.
fn argument_slot(inst: &lamella_cil::Instruction) -> Option<u16> {
    match inst.opcode {
        Opcode::Ldarg0 => Some(0),
        Opcode::Ldarg1 => Some(1),
        Opcode::Ldarg2 => Some(2),
        Opcode::Ldarg3 => Some(3),
        Opcode::LdargS | Opcode::Ldarg => match inst.operand {
            Operand::Variable(slot) => Some(slot),
            _ => None,
        },
        _ => None,
    }
}
