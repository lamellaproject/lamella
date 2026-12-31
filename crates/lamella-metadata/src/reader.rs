//! A navigable reader over an assembly's metadata.

use crate::bytes::Reader;
use crate::constant::{ConstantValue, decode_constant};
use crate::flags;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::heaps::{StringsHeap, read_compressed_u32};
use crate::image::{MetadataError, MetadataImage};
use crate::layout::{DeclaredLayout, LayoutError, TargetLayout, TypeLayout, layout_declared_value_type};
use crate::pe::PeImage;
use crate::rows::Tables;
use crate::signature::{
    LocalVar, MethodSig, SigType, calling, element, parse_field, parse_local_vars, parse_method,
    parse_type,
};
use crate::tables::{TableError, TablesHeader, table};
use lamella_cil::{EhKind, MethodBodyImage, instruction_offsets, read_method_body, read_method_body_sized};
use lamella_token::Token;

impl From<TableError> for MetadataError {
    fn from(_: TableError) -> MetadataError {
        MetadataError::Truncated
    }
}

/// The `CharSet` of a P/Invoke (its `DllImport` `CharSet`), decoded from the `ImplMap` MappingFlags
/// (II.23.1.8, mask `0x0006`). It selects how a `string` argument marshals to native -- `Ansi` to a
/// byte `char*`, `Unicode` to a `wchar_t*`. The calling convention (bits `0x0700`: Cdecl/StdCall/...)
/// is an x86 stack-cleanup distinction with no effect on the AOT's AAPCS targets (ARM/RISC-V), so it is
/// not modeled; `SetLastError` (`0x0040`) is likewise a later concern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharSet {
    /// Unspecified -- treated as `Ansi` by convention.
    NotSpecified,
    /// One-byte characters: a native `char*`.
    Ansi,
    /// Two-byte characters: a native `wchar_t*`.
    Unicode,
    /// Platform default (`Ansi` here; .NET historically chose per-OS).
    Auto,
}

/// A type's namespace and name (II.22.37), as borrowed `#Strings` slices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeName<'a> {
    /// The namespace, empty for the global namespace.
    pub namespace: &'a str,
    /// The unqualified type name.
    pub name: &'a str,
}

/// One exception-handling clause of a method ([`Method::exception_clauses`]), with its
/// protected and handler regions as IL BYTE offsets (II.25.4.6) -- the form an AOT/CFG
/// lowering maps onto its basic blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExceptionClause {
    /// What the handler is, and any caught type or filter it carries.
    pub kind: ExceptionHandlerKind,
    /// IL byte offset where the protected (try) region begins.
    pub try_offset: u32,
    /// Byte length of the protected region.
    pub try_length: u32,
    /// IL byte offset where the handler region begins.
    pub handler_offset: u32,
    /// Byte length of the handler region.
    pub handler_length: u32,
}

/// What an [`ExceptionClause`] handler does (II.25.4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExceptionHandlerKind {
    /// A typed `catch`, carrying the caught type's metadata token.
    Catch(Token),
    /// A filtered handler; the filter expression begins at this IL byte offset.
    Filter {
        /// The IL byte offset where the filter expression starts.
        filter_offset: u32,
    },
    /// A `finally` handler, run on both normal exit and exception.
    Finally,
    /// A `fault` handler, run only when an exception leaves the try region.
    Fault,
}

/// The exception tag for a type's `namespace` + `name`: FNV-1a 32-bit over the full name
/// (`"System" + "." + "DivideByZeroException"`), the high bit forced so every tag is a
/// nonzero failure value. The AOT computes a catch/throw tag from a token via
/// [`Assembly::exception_tag`]; the compiler computes a base-chain vector's tags by name
/// with this same function -- both agree because the formula is one.
#[must_use]
pub fn exception_tag_for_name(namespace: &str, name: &str) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    if !namespace.is_empty() {
        hash = fnv1a32(hash, namespace.as_bytes());
        hash = fnv1a32(hash, b".");
    }
    hash = fnv1a32(hash, name.as_bytes());
    hash | 0x8000_0000
}

/// FNV-1a 32-bit, folding `bytes` into the running `hash` (seed with the FNV offset basis
/// `0x811c_9dc5`). The shared hash primitive behind every decentralized name tag -- exception tags,
/// type tags, and the AOT's interface-method tags -- so all engines derive identical tags from
/// metadata with no shared registry.
pub fn fnv1a32(hash: u32, bytes: &[u8]) -> u32 {
    let mut hash = hash;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Encodes an exception base-chain tag vector as the `<ExceptionBaseChain>` attribute value
/// blob the compiler emits: a standard custom-attribute blob (II.23.3) for a single `uint[]`
/// positional argument -- a `0x0001` prolog, the array length, the little-endian `u32` tags,
/// then a zero named-argument count. The inverse of [`Assembly::exception_base_chain`]'s
/// decode, kept here so the emit and read sides share one format.
#[must_use]
pub fn encode_exception_base_chain(tags: &[u32]) -> Vec<u8> {
    let mut blob = Vec::with_capacity(8 + tags.len() * 4);
    blob.extend_from_slice(&0x0001u16.to_le_bytes());
    blob.extend_from_slice(&(tags.len() as u32).to_le_bytes());
    for tag in tags {
        blob.extend_from_slice(&tag.to_le_bytes());
    }
    blob.extend_from_slice(&0x0000u16.to_le_bytes());
    blob
}

/// Decodes a `<ExceptionBaseChain>` attribute value blob produced by
/// [`encode_exception_base_chain`]. `None` if the blob is malformed.
fn decode_exception_base_chain(blob: &[u8]) -> Option<Vec<u32>> {
    if blob.len() < 6 || blob[0] != 0x01 || blob[1] != 0x00 {
        return None;
    }
    let count = u32::from_le_bytes(blob[2..6].try_into().ok()?) as usize;
    let mut tags = Vec::with_capacity(count);
    let mut offset = 6;
    for _ in 0..count {
        let bytes = blob.get(offset..offset + 4)?;
        tags.push(u32::from_le_bytes(bytes.try_into().ok()?));
        offset += 4;
    }
    Some(tags)
}

/// The byte width of a primitive [`SigType`], when csc reuses such a type as a constant array
/// literal's RVA holder (a blob of exactly 1/2/4/8 bytes is typed `int8`/`int16`/`int32`/`int64`
/// rather than a synthesized `__StaticArrayInitTypeSize=N` struct). `None` for any non-primitive
/// type (a reference, pointer, native int, or value type), which is not a size-optimized holder.
fn primitive_field_size(sig: &SigType) -> Option<u32> {
    Some(match sig {
        SigType::Boolean | SigType::I1 | SigType::U1 => 1,
        SigType::Char | SigType::I2 | SigType::U2 => 2,
        SigType::I4 | SigType::U4 | SigType::R4 => 4,
        SigType::I8 | SigType::U8 | SigType::R8 => 8,
        _ => return None,
    })
}

/// A method a call token resolves to ([`Assembly::resolve_method`]): its name,
/// declaring type, and signature, plus where it is defined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMethod<'a> {
    /// The method's name.
    pub name: Option<&'a str>,
    /// The namespace and name of the type that declares it.
    pub declaring_type: Option<TypeName<'a>>,
    /// The decoded method signature.
    pub signature: Option<MethodSig>,
    /// Whether the method is defined here or referenced from elsewhere.
    pub kind: MethodKind,
}

/// Where a resolved method lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodKind {
    /// Defined in this assembly: the `MethodDef` row index, which an AOT lowering
    /// maps to a compiled callee.
    Definition(u32),
    /// Referenced from another assembly (a `MemberRef`) -- e.g. a BCL method an AOT
    /// backend recognizes as an intrinsic.
    Reference,
}

/// A custom attribute applied to a target (II.22.10): the constructor it invokes
/// and its raw argument blob (decoding the blob per II.23.3 is left to callers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomAttribute<'a> {
    /// The token of the attribute's constructor (a `MethodDef` or `MemberRef`).
    pub constructor: Token,
    /// The raw argument blob.
    pub value: &'a [u8],
}

/// A positional or named argument of a custom attribute (ECMA-335, sixth edition,
/// II.23.3, Custom attributes). Strings and serialized type names borrow their text
/// from the attribute. Arrays and boxes own their decoded contents.
#[derive(Debug, Clone, PartialEq)]
pub enum AttrArg<'a> {
    /// A boolean.
    Bool(bool),
    /// A character (a UTF-16 code unit).
    Char(u16),
    /// A signed integer of 8/16/32/64 bits, sign-extended to `i64` (the value an enum
    /// argument also takes -- its underlying integer).
    Int(i64),
    /// An unsigned integer of 8/16/32/64 bits, zero-extended to `u64`.
    UInt(u64),
    /// A single-precision float.
    R4(f32),
    /// A double-precision float.
    R8(f64),
    /// A `string` argument, as the borrowed UTF-8 bytes of the blob's SerString (the blob
    /// stores attribute strings as UTF-8, II.23.3, not UTF-16 like the `Constant` heap).
    Str(&'a str),
    /// A `string` argument whose text has half a surrogate pair, as `"\uD842"` has, which no `str` can hold: the bytes that the
    /// blob has for it. They are UTF-8, but for the three bytes of such a half, which are those of its number.
    Units(&'a [u8]),
    /// A null reference (a null `string` / `Type` / `object` argument: SerString length `0xFF`).
    Null,
    /// A `System.Type` argument (`typeof(X)`): the borrowed type NAME the blob serializes
    /// (its reflection name, e.g. `"Program"`). The caller resolves it to a type handle.
    Type(&'a str),
    /// A scalar passed as an object. Its tag distinguishes values with the same integer representation.
    Boxed(AttrElement<'a>, Box<AttrArg<'a>>),
    /// A single-dimension array argument (`new int[]{...}` / `new string[]{...}`): the type its
    /// elements were written at, then the decoded elements in order. A NULL array (`NumElem ==
    /// 0xFFFF_FFFF`, ECMA-335 6th ed II.23.3) decodes as [`AttrArg::Null`], not as an empty `Array`.
    Array(AttrElement<'a>, Vec<AttrArg<'a>>),
}

/// The type of an array element or a boxed value in a custom attribute.
#[derive(Debug, Clone, PartialEq)]
pub enum AttrElement<'a> {
    /// An element of this signature type: a primitive's or `string`'s own, `object`, a class (a
    /// `System.Type`, the one class an attribute argument may have besides those: ECMA-334 2nd ed
    /// 24.1.3, ECMA-335 6th ed II.23.3), or an enum as a constructor's signature names it.
    Sig(SigType),
    /// An enum named in the blob. Its value is read at the width of the underlying integer.
    Enum(&'a str),
}

/// One decoded named argument of a custom attribute (II.23.3): which member it sets and
/// its value.
#[derive(Debug, Clone, PartialEq)]
pub struct AttrNamed<'a> {
    /// Whether the named member is a field (`true`, sentinel `0x53`) or a property
    /// (`false`, sentinel `0x54`).
    pub is_field: bool,
    /// The member's name.
    pub name: &'a str,
    /// The type its value is written at, for an enum its underlying type.
    pub ty: SigType,
    /// The value to assign.
    pub value: AttrArg<'a>,
}

/// The decoded positional and named arguments of a custom-attribute value blob.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DecodedAttribute<'a> {
    /// The fixed (constructor) arguments, in declaration order.
    pub fixed: Vec<AttrArg<'a>>,
    /// The named field/property arguments.
    pub named: Vec<AttrNamed<'a>>,
}

const SERIALIZATION_TYPE: u8 = 0x50;
const SERIALIZATION_TAGGED_OBJECT: u8 = 0x51;
const SERIALIZATION_ENUM: u8 = 0x55;

/// Reads the bytes of a SerString (ECMA-335 6th ed II.23.3): a `PackedLen`-prefixed UTF-8 string, or the single byte
/// `0xFF` for a null string. Returns `Some(None)` for the null case, `Some(Some(bytes))` for a
/// present string, and `None` on a truncated blob.
fn read_ser_bytes<'a>(reader: &mut Reader<'a>) -> Option<Option<&'a [u8]>> {
    if reader.peek_u8().ok()? == 0xFF {
        reader.read_u8().ok()?;
        return Some(None);
    }
    let len = reader.read_compressed_u32().ok()? as usize;
    Some(Some(reader.read_bytes(len).ok()?))
}

/// [`read_ser_bytes`] for a SerString that names a type or a member. `None` where the name is no valid UTF-8, too.
fn read_ser_string<'a>(reader: &mut Reader<'a>) -> Option<Option<&'a str>> {
    match read_ser_bytes(reader)? {
        Some(bytes) => Some(Some(core::str::from_utf8(bytes).ok()?)),
        None => Some(None),
    }
}

/// Reads one fixed-argument value of the given element-type signature from a custom-attribute
/// blob (II.23.3). `enum_width` resolves an enum type NAME to its underlying integer
/// element-type byte (e.g. `I4`), needed because an enum value is serialized at its
/// underlying width with no inline tag. `None` on a malformed blob or an element type outside
/// the supported attribute surface.
fn read_attr_value<'a>(
    reader: &mut Reader<'a>,
    sig: &SigType,
    enum_width: &dyn Fn(&str) -> u8,
) -> Option<AttrArg<'a>> {
    Some(match sig {
        SigType::Boolean => AttrArg::Bool(reader.read_u8().ok()? != 0),
        SigType::Char => AttrArg::Char(reader.read_u16().ok()?),
        SigType::I1 => AttrArg::Int(i64::from(reader.read_u8().ok()? as i8)),
        SigType::U1 => AttrArg::UInt(u64::from(reader.read_u8().ok()?)),
        SigType::I2 => AttrArg::Int(i64::from(reader.read_u16().ok()? as i16)),
        SigType::U2 => AttrArg::UInt(u64::from(reader.read_u16().ok()?)),
        SigType::I4 => AttrArg::Int(i64::from(reader.read_u32().ok()? as i32)),
        SigType::U4 => AttrArg::UInt(u64::from(reader.read_u32().ok()?)),
        SigType::I8 => AttrArg::Int(reader.read_u64().ok()? as i64),
        SigType::U8 => AttrArg::UInt(reader.read_u64().ok()?),
        SigType::R4 => AttrArg::R4(f32::from_bits(reader.read_u32().ok()?)),
        SigType::R8 => AttrArg::R8(f64::from_bits(reader.read_u64().ok()?)),
        SigType::String => match read_ser_bytes(reader)? {
            Some(bytes) => core::str::from_utf8(bytes).map_or(AttrArg::Units(bytes), AttrArg::Str),
            None => AttrArg::Null,
        },
        SigType::ValueType(_) => read_attr_value(reader, &SigType::I4, enum_width)?,
        SigType::SzArray(element) => {
            return read_array(reader, element, AttrElement::Sig((**element).clone()), enum_width);
        }
        SigType::Class(_) => match read_ser_string(reader)? {
            Some(name) => AttrArg::Type(name),
            None => AttrArg::Null,
        },
        SigType::Object => return read_tagged_value(reader, enum_width),
        _ => return None,
    })
}

/// Reads an array argument (ECMA-335 6th ed II.23.3): `NumElem` (a u32; `0xFFFF_FFFF` is a null
/// array), then that many elements, each read at `element`; the array keeps `declared`, the element
/// type it is created at.
fn read_array<'a>(
    reader: &mut Reader<'a>,
    element: &SigType,
    declared: AttrElement<'a>,
    enum_width: &dyn Fn(&str) -> u8,
) -> Option<AttrArg<'a>> {
    let count = reader.read_u32().ok()?;
    if count == 0xFFFF_FFFF {
        return Some(AttrArg::Null);
    }
    let mut elements = Vec::with_capacity((count as usize).min(4096));
    for _ in 0..count {
        elements.push(read_attr_value(reader, element, enum_width)?);
    }
    Some(AttrArg::Array(declared, elements))
}

/// Reads a value written at a `FieldOrPropType` that [`read_field_or_prop_type`] read: at its
/// [`SigType`], except that an array keeps its element type, an enum's as the blob names it
/// (ECMA-335 6th ed II.23.3: an array is the byte `0x1D` and its element type's `FieldOrPropType`,
/// an enum the byte `0x55` and its name).
fn read_field_or_prop_value<'a>(
    reader: &mut Reader<'a>,
    (value_type, enum_name): &(SigType, Option<&'a str>),
    enum_width: &dyn Fn(&str) -> u8,
) -> Option<AttrArg<'a>> {
    match value_type {
        SigType::SzArray(element) => {
            let declared = match enum_name {
                Some(name) => AttrElement::Enum(name),
                None => AttrElement::Sig((**element).clone()),
            };
            read_array(reader, element, declared, enum_width)
        }
        _ => read_attr_value(reader, value_type, enum_width),
    }
}

/// Reads a `FieldOrPropType` (ECMA-335 6th ed II.23.3) -- the type a named argument or a boxed
/// `object` value is
/// written with -- as the [`SigType`] its value is read at: a primitive's or `string`'s own, a
/// `System.Type` (`0x50`) as a class (whose value is a SerString), a boxed value (`0x51`) as
/// `object` (whose value carries a type of its own), an enum (`0x55`, then its type name) at its
/// underlying width, and a single-dimension array (`SZARRAY`, then its element's type) of any of
/// these. Beside it, the enum's serialized type name, for an enum or an array of one. `None` for a
/// malformed type.
fn read_field_or_prop_type<'a>(
    reader: &mut Reader<'a>,
    enum_width: &dyn Fn(&str) -> u8,
) -> Option<(SigType, Option<&'a str>)> {
    let tag = reader.read_u8().ok()?;
    if tag == SERIALIZATION_ENUM {
        let name = read_ser_string(reader)??;
        let width = match enum_width(name) {
            element::I1 => SigType::I1,
            element::U1 => SigType::U1,
            element::I2 => SigType::I2,
            element::U2 => SigType::U2,
            element::U4 => SigType::U4,
            element::I8 => SigType::I8,
            element::U8 => SigType::U8,
            _ => SigType::I4,
        };
        return Some((width, Some(name)));
    }
    if tag == element::SZARRAY {
        let (element, enum_name) = read_field_or_prop_type(reader, enum_width)?;
        return Some((SigType::SzArray(Box::new(element)), enum_name));
    }
    Some((match tag {
        element::BOOLEAN => SigType::Boolean,
        element::CHAR => SigType::Char,
        element::I1 => SigType::I1,
        element::U1 => SigType::U1,
        element::I2 => SigType::I2,
        element::U2 => SigType::U2,
        element::I4 => SigType::I4,
        element::U4 => SigType::U4,
        element::I8 => SigType::I8,
        element::U8 => SigType::U8,
        element::R4 => SigType::R4,
        element::R8 => SigType::R8,
        element::STRING => SigType::String,
        SERIALIZATION_TYPE => SigType::Class(Token(0)),
        SERIALIZATION_TAGGED_OBJECT | element::OBJECT => SigType::Object,
        _ => return None,
    }, None))
}

/// Reads a tagged value (an `object` fixed argument, a named-argument value, or a boxed `object`
/// element): its `FieldOrPropType` ([`read_field_or_prop_type`]), then the value (ECMA-335 6th ed
/// II.23.3).
fn read_tagged_value<'a>(
    reader: &mut Reader<'a>,
    enum_width: &dyn Fn(&str) -> u8,
) -> Option<AttrArg<'a>> {
    let value_type = read_field_or_prop_type(reader, enum_width)?;
    let value = read_field_or_prop_value(reader, &value_type, enum_width)?;
    if matches!(
        value,
        AttrArg::Bool(_) | AttrArg::Char(_) | AttrArg::Int(_) | AttrArg::UInt(_) | AttrArg::R4(_) | AttrArg::R8(_)
    ) {
        let ty = match value_type {
            (_, Some(name)) => AttrElement::Enum(name),
            (sig, None) => AttrElement::Sig(sig),
        };
        return Some(AttrArg::Boxed(ty, Box::new(value)));
    }
    Some(value)
}

/// Decodes a custom-attribute value blob (II.23.3) against its constructor's parameter
/// signature: the `0x0001` prolog, one fixed argument per `ctor_params` entry (each read at
/// that parameter's type), then the named-argument count and that many `(FIELD|PROPERTY,
/// type, name, value)` records. `enum_width` maps an enum type NAME (as the blob serializes
/// it) to its underlying integer element-type byte, so an enum-typed argument is read at the
/// right width; return [`element::I4`] when the enum is unknown (the C# default). Returns the
/// decoded fixed and named arguments, or `None` if the blob is malformed (e.g. a wrong prolog
/// or a truncated value).
#[must_use]
pub fn decode_custom_attribute<'a>(
    blob: &'a [u8],
    ctor_params: &[SigType],
    enum_width: &dyn Fn(&str) -> u8,
) -> Option<DecodedAttribute<'a>> {
    let mut reader = Reader::new(blob);
    if reader.read_u16().ok()? != 0x0001 {
        return None;
    }
    let mut fixed = Vec::with_capacity(ctor_params.len());
    for param in ctor_params {
        fixed.push(read_attr_value(&mut reader, param, enum_width)?);
    }
    let named_count = reader.read_u16().unwrap_or(0);
    let mut named = Vec::with_capacity(named_count as usize);
    for _ in 0..named_count {
        let is_field = match reader.read_u8().ok()? {
            0x53 => true,
            0x54 => false,
            _ => return None,
        };
        let value_type = read_field_or_prop_type(&mut reader, enum_width)?;
        let name = read_ser_string(&mut reader)??;
        let value = read_field_or_prop_value(&mut reader, &value_type, enum_width)?;
        named.push(AttrNamed {
            is_field,
            name,
            ty: value_type.0,
            value,
        });
    }
    Some(DecodedAttribute { fixed, named })
}

/// How many types a walk outward from a nested one passes before it takes the metadata for malformed.
const MOST_ENCLOSING_TYPES: usize = 128;

/// How many assemblies in a row can forward a type to the next.
const MOST_FORWARDS: usize = 16;

/// Which of an assembly's own types a build of compiled code calls by the assembly's name and their full name
/// ([`Assembly::qualifier`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToldApart<'a> {
    /// None: each has its full name.
    #[default]
    None,
    /// Each that is not seen outside the assembly ([`TypeDef::is_seen_outside`]). The assembly's friends name such a type all the same, and
    /// call it as it does ([`Assembly::naming_hidden`]).
    Hidden,
    /// The ones at these `TypeDef` rows, which are in order.
    Rows(&'a [u32]),
}

/// A read-only, navigable view of one assembly's metadata.
#[derive(Debug, Clone, Copy)]
pub struct Assembly<'a> {
    image: MetadataImage<'a>,
    tables: Tables<'a>,
    /// The whole PE file, kept so method bodies (addressed by RVA) can be read.
    /// `None` when built from a bare metadata image.
    file: Option<&'a [u8]>,
    told_apart: ToldApart<'a>,
    /// The rows that [`naming_hidden`](Self::naming_hidden) was given.
    hidden_named: &'a [u32],
    /// The rows that [`naming_forwarded`](Self::naming_forwarded) was given.
    forwarded_named: &'a [(u32, Box<str>)],
}

impl<'a> Assembly<'a> {
    /// Reads a managed PE file into a navigable assembly.
    pub fn read(file: &'a [u8]) -> Result<Assembly<'a>, MetadataError> {
        let mut assembly = Assembly::from_image(MetadataImage::read(file)?)?;
        assembly.file = Some(file);
        Ok(assembly)
    }

    /// Builds the navigable view over an already-parsed metadata image. Method
    /// bodies are unavailable (no backing PE) when built this way.
    pub fn from_image(image: MetadataImage<'a>) -> Result<Assembly<'a>, MetadataError> {
        let header = TablesHeader::parse(image.tables())?;
        let tables = Tables::new(header)?;
        Ok(Assembly {
            image,
            tables,
            file: None,
            told_apart: ToldApart::None,
            hidden_named: &[],
            forwarded_named: &[],
        })
    }

    /// The same assembly, for a build that finds the types of several assemblies by their names and has to tell this one's from
    /// another's.
    ///
    /// A type's name is scoped by the assembly that has its implementation (ECMA-335 6th ed I.8.5.2). The code of an image finds a
    /// constructed type, an exception and an interface by name, though, and each assembly's code is made by itself. So the names have to
    /// come out alike wherever one type is meant, and `which` says for which types that allows the assembly's name in them.
    #[must_use]
    pub fn telling_apart(mut self, which: ToldApart<'a>) -> Assembly<'a> {
        self.told_apart = which;
        self
    }

    /// The same assembly, for a build in which its `TypeRef` rows `rows`, in order, name hidden types of assemblies that have it for a friend
    /// ([`rows_of_hidden_types`](Self::rows_of_hidden_types)). Such an assembly calls the type by its own name as well ([`ToldApart::Hidden`]),
    /// and so do these rows.
    #[must_use]
    pub fn naming_hidden(mut self, rows: &'a [u32]) -> Assembly<'a> {
        self.hidden_named = rows;
        self
    }

    /// The same assembly, for a build in which its `TypeRef` rows `rows`, in order, name types that the assembly in the row has forwarded, each to the
    /// assembly beside it ([`assembly_that_declares`](Self::assembly_that_declares)). The build tells those types from others by that assembly's name.
    #[must_use]
    pub fn naming_forwarded(mut self, rows: &'a [(u32, Box<str>)]) -> Assembly<'a> {
        self.forwarded_named = rows;
        self
    }

    /// The `TypeRef` rows of this assembly, in order, that name a type of `other` which is not seen outside it. A friend of `other` can have some
    /// (.NET's `InternalsVisibleToAttribute`), and a row says nothing of the type's visibility.
    #[must_use]
    pub fn rows_of_hidden_types(&self, other: &Assembly<'_>) -> Vec<u32> {
        let name = other.assembly_name();
        (1..=self.tables.row_count(table::TYPE_REF))
            .filter(|&row| {
                let token = Token::new(table::TYPE_REF, row);
                name.is_some()
                    && self.assembly_of_type_ref(token) == name
                    && other.type_of_full_name(self, token).is_some_and(|named| !named.is_seen_outside())
            })
            .collect()
    }

    /// The name of the assembly by which the type at `token` is called beside its own full name: this one's for a type of its own
    /// ([`telling_apart`](Self::telling_apart)), and for a type that it names the one's which hides it ([`naming_hidden`](Self::naming_hidden)).
    /// `None` for a type that has its full name alone.
    #[must_use]
    pub fn qualifier(&self, token: Token) -> Option<&'a str> {
        match token.table() {
            table::TYPE_DEF => {
                let apart = match self.told_apart {
                    ToldApart::None => false,
                    ToldApart::Hidden => self.type_def(token.row()).is_some_and(|own| !own.is_seen_outside()),
                    ToldApart::Rows(rows) => rows.binary_search(&token.row()).is_ok(),
                };
                if apart { self.assembly_name() } else { None }
            }
            table::TYPE_REF => match self.forwarded_named.binary_search_by_key(&token.row(), |(row, _)| *row) {
                Ok(at) => Some(&self.forwarded_named[at].1),
                Err(_) if self.hidden_named.binary_search(&token.row()).is_ok() => self.assembly_of_type_ref(token),
                Err(_) => None,
            },
            _ => None,
        }
    }

    /// The underlying metadata image.
    #[must_use]
    pub fn image(&self) -> &MetadataImage<'a> {
        &self.image
    }

    /// The whole assembly file buffer this was read from, if it was read via [`Assembly::read`]
    /// (as opposed to constructed from an already-parsed image). The `#Strings`, `#US`, and method
    /// IL slices the reader hands out are sub-slices of this buffer, so a consumer can record a
    /// slice's position as a byte offset (`slice.as_ptr() - file.as_ptr()`) and resolve it later
    /// against an owned copy of these bytes.
    #[must_use]
    pub fn file(&self) -> Option<&'a [u8]> {
        self.file
    }

    /// The parsed tables.
    #[must_use]
    pub fn tables(&self) -> &Tables<'a> {
        &self.tables
    }

    fn strings(&self) -> StringsHeap<'a> {
        self.image.strings()
    }

    /// The module's name (the single `Module` row, II.22.30).
    #[must_use]
    pub fn module_name(&self) -> Option<&'a str> {
        let module = self.tables.row(table::MODULE, 1)?;
        self.strings().get(module.raw(1)).ok()
    }

    /// The number of type definitions (II.22.37).
    #[must_use]
    pub fn type_count(&self) -> u32 {
        self.tables.row_count(table::TYPE_DEF)
    }

    /// The namespace and name of the 1-based `index`-th type definition. Row 1 is
    /// the `<Module>` pseudo-type (II.22.37).
    #[must_use]
    pub fn type_name(&self, index: u32) -> Option<TypeName<'a>> {
        let row = self.tables.row(table::TYPE_DEF, index)?;
        let name = self.strings().get(row.raw(1)).ok()?;
        let namespace = self.strings().get(row.raw(2)).ok()?;
        Some(TypeName { namespace, name })
    }

    /// Iterates the type definitions by namespace and name.
    pub fn types(&self) -> impl Iterator<Item = TypeName<'a>> + '_ {
        (1..=self.type_count()).filter_map(move |index| self.type_name(index))
    }

    /// The 1-based `index`-th type definition as a navigable view.
    #[must_use]
    pub fn type_def(&self, index: u32) -> Option<TypeDef<'a>> {
        if index == 0 || index > self.type_count() {
            return None;
        }
        Some(TypeDef {
            assembly: *self,
            index,
        })
    }

    /// Iterates the type definitions as navigable views.
    pub fn type_defs(&self) -> impl Iterator<Item = TypeDef<'a>> + '_ {
        (1..=self.type_count()).filter_map(move |index| self.type_def(index))
    }

    /// The type definition with the given namespace and name, if any. The binder's
    /// basic resolution step against a reference assembly.
    #[must_use]
    pub fn find_type(&self, namespace: &str, name: &str) -> Option<TypeDef<'a>> {
        self.type_defs()
            .find(|type_def| type_def.name() == Some(TypeName { namespace, name }))
    }

    /// The type definition IDENTIFIED by `namespace` and `name`: the pair
    /// [`Assembly::type_token_full_name`] answers for it, in which a NESTED type's enclosing chain
    /// stands where its namespace would be -- `("Lamella.Checks.Widget", "Nested")`. A top-level type
    /// is identified by its own pair, so for one this answers exactly what [`Assembly::find_type`]
    /// does.
    ///
    /// **[`Assembly::find_type`] MATCHES A ROW's OWN NAME, AND A NESTED ROW's NAMESPACE IS EMPTY.**
    /// So it never finds a nested type by the pair a reference to that type carries, and asked for
    /// `("", "Nested")` it finds the FIRST nested type of that simple name, whichever type it is
    /// nested in. This finds a nested type only by its enclosing chain, and so finds the one meant.
    #[must_use]
    pub fn find_type_identified(&self, namespace: &str, name: &str) -> Option<TypeDef<'a>> {
        self.type_defs().find(|type_def| {
            type_def.name().is_some_and(|own| own.name == name)
                && self
                    .type_token_full_name(type_def.token())
                    .is_some_and(|(identified, _)| identified == namespace)
        })
    }

    /// The first of `references` declaring `namespace.name`, as `(ordinal, TypeDef)`.
    ///
    /// **REFERENCE ORDER IS THE TIE-BREAK, AND THAT IS THE WHOLE RULE**: a name declared by two
    /// references resolves to the EARLIER one, exactly as the build was handed them. Ordinals are
    /// identity downstream -- a descriptor symbol, a statics region and a `TypeHandle` all encode
    /// one -- so the index returned here is the same index every later stage means.
    ///
    /// **IT IS A FREE FUNCTION ON PURPOSE.** Two callers need this rule from different crates: the
    /// AOT resolver, which turns a `TypeRef` into a qualified handle, and the generic collector,
    /// which has to decide whether an instantiation's definition is declared here or next door.
    /// Written twice it would be two rules that agree until one of them gains a case.
    #[must_use]
    pub fn find_in_references(
        references: &[&Assembly<'a>],
        namespace: &str,
        name: &str,
    ) -> Option<(usize, TypeDef<'a>)> {
        references
            .iter()
            .enumerate()
            .find_map(|(ordinal, reference)| {
                reference
                    .find_type(namespace, name)
                    .map(|type_def| (ordinal, type_def))
            })
    }

    /// [`Assembly::find_in_references`] for the pair a type is IDENTIFIED by
    /// ([`Assembly::find_type_identified`]): the first of `references` declaring it, as `(ordinal,
    /// TypeDef)`, with the same reference-order tie-break.
    ///
    /// **THE PAIR IS THE ONE A `TypeRef` CARRIES**, from [`Assembly::type_token_full_name`]: a
    /// reference to a nested type is scoped by its enclosing type's `TypeRef` (II.22.38) and has an
    /// empty namespace of its own, so its own row's pair names every nested type of that simple name
    /// alike. [`Assembly::find_in_references`] matches each definition's OWN pair, which a nested
    /// definition never answers to; this matches the pair a reference carries.
    #[must_use]
    pub fn find_in_references_identified(
        references: &[&Assembly<'a>],
        namespace: &str,
        name: &str,
    ) -> Option<(usize, TypeDef<'a>)> {
        references
            .iter()
            .enumerate()
            .find_map(|(ordinal, reference)| {
                reference
                    .find_type_identified(namespace, name)
                    .map(|type_def| (ordinal, type_def))
            })
    }

    /// The type that `type_ref`, a `TypeRef` row of this assembly, names, and which of `references` declares it.
    ///
    /// **THE ROW SAYS WHICH ASSEMBLY IT MEANS** (ECMA-335 6th ed II.22.38, ResolutionScope), and a full name that two assemblies declare is two
    /// types (I.8.5.2). So the reference of that name comes first, wherever it stands, or the one that it has forwarded the type to
    /// ([`assembly_that_declares`](Self::assembly_that_declares)). When neither is there, or declares the type, the row was written against a
    /// reference assembly (`System.Runtime`), and others declare it: the first of `references` that shows the type is meant.
    #[must_use]
    pub fn referenced_type<'x>(
        &self,
        type_ref: Token,
        references: &[&Assembly<'x>],
    ) -> Option<(usize, TypeDef<'x>)> {
        if type_ref.table() != table::TYPE_REF {
            return None;
        }
        let given = |name: &str| references.iter().find(|reference| reference.assembly_name() == Some(name)).map(|reference| **reference);
        let meant = self.assembly_that_declares(type_ref, &given);
        let declared = |(ordinal, reference): (usize, &&Assembly<'x>)| {
            Some((ordinal, reference.type_of_full_name(self, type_ref)?))
        };
        let all = || references.iter().enumerate();
        all()
            .filter(|(_, reference)| meant.is_some() && reference.assembly_name() == meant)
            .find_map(declared)
            .or_else(|| all().filter_map(declared).find(|(_, type_def)| type_def.is_seen_outside()))
    }

    /// The name of the assembly that the `TypeRef` row `type_ref` gives as the declaring one (ECMA-335 6th ed II.22.38), read
    /// through the types that enclose it. `None` where the row names no assembly.
    #[must_use]
    pub fn assembly_of_type_ref(&self, type_ref: Token) -> Option<&'a str> {
        let mut at = type_ref;
        for _ in 0..MOST_ENCLOSING_TYPES {
            let scope = self.type_ref(at.row())?.resolution_scope();
            match scope.table() {
                table::TYPE_REF => at = scope,
                table::ASSEMBLY_REF => return self.assembly_ref(scope.row())?.name(),
                _ => return None,
            }
        }
        None
    }

    /// The name of the assembly that declares the type which the `TypeRef` row `type_ref` names, as far as `given`, which finds an assembly by its
    /// name, has the assemblies to say it: the one in the row ([`assembly_of_type_ref`](Self::assembly_of_type_ref)), or the one that this has
    /// forwarded the type to (ECMA-335 6th ed II.6.8 and II.22.14).
    ///
    /// A program is compiled against a library that declares a type, and a later version of the library moves the type into another one and says so.
    #[must_use]
    pub fn assembly_that_declares<'y>(&'y self, type_ref: Token, given: &dyn Fn(&str) -> Option<Assembly<'y>>) -> Option<&'y str> {
        let mut meant = self.assembly_of_type_ref(type_ref)?;
        let (namespace, around, own) = self.type_name_chain(type_ref)?;
        let outermost = around.first().copied().unwrap_or(own);
        for _ in 0..MOST_FORWARDS {
            let Some(next) = given(meant).and_then(|assembly| assembly.forwards(namespace, outermost)) else {
                break;
            };
            meant = next;
        }
        Some(meant)
    }

    /// The name of the assembly that this one has forwarded its type `namespace`.`name` to: a row of the ExportedType table whose Implementation
    /// is an assembly (ECMA-335 6th ed II.22.14). `None` for a type that it has not forwarded.
    fn forwards(&self, namespace: &str, name: &str) -> Option<&'a str> {
        let rows = (1..=self.tables.row_count(table::EXPORTED_TYPE)).filter_map(|row| self.tables.row(table::EXPORTED_TYPE, row));
        let text = |at: u32| self.strings().get(at).ok();
        let mut moved = rows.filter(|row| text(row.raw(2)) == Some(name) && text(row.raw(3)) == Some(namespace)).map(|row| row.token(4));
        self.assembly_ref(moved.find(|to| to.table() == table::ASSEMBLY_REF)?.row())?.name()
    }

    /// The type of this assembly that has the full name of `token`, a `TypeDef` or `TypeRef` row of `other`: the same name, the same
    /// types around it, each by its name, and the same namespace around the outermost.
    ///
    /// `Entry` in a class `Log` and `Entry` in a namespace `Log` are two names: a type's row says what encloses it (ECMA-335 6th ed
    /// II.22.32 and II.22.38).
    #[must_use]
    pub fn type_of_full_name(&self, other: &Assembly<'_>, token: Token) -> Option<TypeDef<'a>> {
        let wanted = other.type_token_name(token)?;
        self.type_defs().find(|type_def| {
            type_def.name().is_some_and(|own| own.name == wanted.name)
                && self.has_the_full_name_of(type_def.token(), other, token)
        })
    }

    /// Whether the type rows `own` of this assembly and `token` of `other` have one full name ([`type_of_full_name`](Self::type_of_full_name)).
    #[must_use]
    pub fn has_the_full_name_of(&self, own: Token, other: &Assembly<'_>, token: Token) -> bool {
        let (mut own, mut token) = (own, token);
        for _ in 0..MOST_ENCLOSING_TYPES {
            let (Some(a), Some(b)) = (self.type_token_name(own), other.type_token_name(token)) else {
                return false;
            };
            if a.name != b.name {
                return false;
            }
            match (self.enclosing_token(own), other.enclosing_token(token)) {
                (None, None) => return a.namespace == b.namespace,
                (Some(outer), Some(others)) => (own, token) = (outer, others),
                _ => return false,
            }
        }
        false
    }

    /// The positions in `available` of the assemblies `root` references, directly or through one
    /// another, in `available`'s order.
    ///
    /// **A REFERENCE IS MATCHED BY NAME, TO THE FIRST OF `available` CARRYING IT.** A simple name is
    /// the one identity an `AssemblyRef` (II.22.5) and the assembly it names (II.22.2) both carry.
    /// Where two of `available` share a name the first is taken, because a reference set is
    /// first-declarer-wins, so the first is the one a program was compiled against. Only that
    /// first one's own references are followed in turn.
    ///
    /// **A NAME NOTHING ANSWERS ADDS NOTHING.** The corlib is not among `available`, and an
    /// assembly built by .NET's compiler names `System.Runtime` or `netstandard`, whose types
    /// resolve into the corlib by type name. Whether a member resolves is the build's question.
    ///
    /// An assembly carrying `root`'s own name is never in the answer, so the closure of a library
    /// that is itself one of `available` does not contain it, however its references cycle back.
    ///
    /// The answer does not depend on the order `root` lists its references in, as .NET's own build
    /// does not: MSBuild's `ResolveAssemblyReference` takes the transitive closure of a project's
    /// references, whatever order they are written in.
    #[must_use]
    pub fn referenced_assemblies(root: &Assembly<'_>, available: &[Assembly<'_>]) -> Vec<usize> {
        let names: Vec<Option<&str>> = available.iter().map(Assembly::assembly_name).collect();
        let own = root.assembly_name();
        let mut taken: Vec<usize> = Vec::new();
        let take_references_of = |assembly: &Assembly<'_>, taken: &mut Vec<usize>| {
            for reference in assembly.assembly_refs() {
                let Some(wanted) = reference.name() else {
                    continue;
                };
                if own == Some(wanted) {
                    continue;
                }
                let first = names.iter().position(|name| *name == Some(wanted));
                if let Some(position) = first.filter(|position| !taken.contains(position)) {
                    taken.push(position);
                }
            }
        };
        take_references_of(root, &mut taken);
        let mut cursor = 0;
        while let Some(&position) = taken.get(cursor) {
            cursor += 1;
            take_references_of(&available[position], &mut taken);
        }
        taken.sort_unstable();
        taken
    }

    /// A core library defines the class `System.Object` with no base type (ECMA-335 6th ed
    /// II.22.37).
    #[must_use]
    pub fn is_core_library(&self) -> bool {
        self.find_type("System", "Object")
            .is_some_and(|object| !object.is_interface() && object.extends().row() == 0)
    }

    /// This assembly's own simple name (the `Assembly` row, II.22.2), if present.
    #[must_use]
    pub fn assembly_name(&self) -> Option<&'a str> {
        let row = self.tables.row(table::ASSEMBLY, 1)?;
        self.strings().get(row.raw(7)).ok()
    }

    /// This assembly's own version `(major, minor, build, revision)` (the `Assembly` row, II.22.2).
    #[must_use]
    pub fn assembly_version(&self) -> (u16, u16, u16, u16) {
        self.tables
            .row(table::ASSEMBLY, 1)
            .map_or((0, 0, 0, 0), |row| {
                (
                    row.raw(1) as u16,
                    row.raw(2) as u16,
                    row.raw(3) as u16,
                    row.raw(4) as u16,
                )
            })
    }

    /// This assembly's full public key (the `Assembly.PublicKey` blob, II.22.2); empty if the
    /// assembly is unsigned. A reference assembly carries the FULL key here, and an `AssemblyRef`
    /// to it may hold either that key (with the `afPublicKey` flag) or its derived 8-byte token.
    #[must_use]
    pub fn assembly_public_key(&self) -> &'a [u8] {
        self.tables
            .row(table::ASSEMBLY, 1)
            .and_then(|row| self.image.blob().get(row.raw(6)).ok())
            .unwrap_or(&[])
    }

    /// This assembly's hash-algorithm id (the `Assembly.HashAlgId` column, II.22.2 -- an
    /// `AssemblyHashAlgorithm`, e.g. `0x8004` for SHA-1), or `0` (None) if absent.
    #[must_use]
    pub fn assembly_hash_algorithm(&self) -> u32 {
        self.tables
            .row(table::ASSEMBLY, 1)
            .map_or(0, |row| row.raw(0))
    }

    /// This assembly's flags (the `Assembly.Flags` column, II.22.2 / II.23.1.2), or `0` if absent.
    #[must_use]
    pub fn assembly_flags(&self) -> u32 {
        self.tables
            .row(table::ASSEMBLY, 1)
            .map_or(0, |row| row.raw(5))
    }

    /// This assembly's culture name (the `Assembly.Culture` column, II.22.2), or `None` for the
    /// neutral culture (a nil column).
    #[must_use]
    pub fn assembly_culture(&self) -> Option<&'a str> {
        let row = self.tables.row(table::ASSEMBLY, 1)?;
        match row.raw(8) {
            0 => None,
            offset => self.strings().get(offset).ok(),
        }
    }

    /// The 1-based `index`-th `TypeRef` (a referenced type, II.22.38).
    #[must_use]
    pub fn type_ref(&self, index: u32) -> Option<TypeRef<'a>> {
        if index == 0 || index > self.tables.row_count(table::TYPE_REF) {
            return None;
        }
        Some(TypeRef {
            assembly: *self,
            index,
        })
    }

    /// Iterates the referenced types.
    pub fn type_refs(&self) -> impl Iterator<Item = TypeRef<'a>> + '_ {
        (1..=self.tables.row_count(table::TYPE_REF)).filter_map(move |index| self.type_ref(index))
    }

    /// The 1-based `index`-th `AssemblyRef` (a referenced assembly, II.22.5).
    #[must_use]
    pub fn assembly_ref(&self, index: u32) -> Option<AssemblyRef<'a>> {
        if index == 0 || index > self.tables.row_count(table::ASSEMBLY_REF) {
            return None;
        }
        Some(AssemblyRef {
            assembly: *self,
            index,
        })
    }

    /// Iterates the referenced assemblies.
    pub fn assembly_refs(&self) -> impl Iterator<Item = AssemblyRef<'a>> + '_ {
        (1..=self.tables.row_count(table::ASSEMBLY_REF))
            .filter_map(move |index| self.assembly_ref(index))
    }

    /// The 1-based `index`-th `MemberRef` (a referenced method or field, II.22.25).
    #[must_use]
    pub fn member_ref(&self, index: u32) -> Option<MemberRef<'a>> {
        if index == 0 || index > self.tables.row_count(table::MEMBER_REF) {
            return None;
        }
        Some(MemberRef {
            assembly: *self,
            index,
        })
    }

    /// Iterates the referenced members.
    pub fn member_refs(&self) -> impl Iterator<Item = MemberRef<'a>> + '_ {
        (1..=self.tables.row_count(table::MEMBER_REF))
            .filter_map(move |index| self.member_ref(index))
    }

    /// The declared type parameters of a generic type or method, as
    /// `(number, flags, owner, name)` per `GenericParam` row (ECMA-335 4th ed, II.22.20).
    ///
    /// `owner` is the raw `TypeOrMethodDef` coded index, NOT a [`Token`]: it is a 1-bit tag
    /// (II.24.2.6) with `TypeDef` = 0 and `MethodDef` = 1, so a `TypeDef` row `r` reads as `r << 1`.
    /// It is returned encoded because decoding it here would silently invent a token for a row
    /// index that may not exist, and a caller comparing against a known owner does not need it
    /// decoded.
    ///
    /// **This reports the DECLARATIONS only.** It says a type has parameters named `T`; it does
    /// not make a signature mentioning `!0` decodable, which is a separate and larger piece of work.
    /// Reading this as "generics are supported" would be exactly the half-right reading the rest of
    /// this module is arranged to prevent.
    pub fn generic_params(&self) -> impl Iterator<Item = (u32, u32, u32, Option<&'a str>)> + '_ {
        (1..=self.tables.row_count(table::GENERIC_PARAM)).filter_map(move |index| {
            let row = self.tables.row(table::GENERIC_PARAM, index)?;
            Some((
                row.raw(0),
                row.raw(1),
                row.raw(2),
                self.image.strings().get(row.raw(3)).ok(),
            ))
        })
    }

    /// Every declared type parameter's CONSTRAINTS, keyed by `(owner, number)` where `owner` is the
    /// raw `TypeOrMethodDef` coded index exactly as [`Assembly::generic_params`] reports it.
    ///
    /// Each entry is `(flags, constraint_tokens)`: the `GenericParam` flag word (II.23.1.7, whose
    /// `0x001C` bits are `class`/`struct`/`new()`) and one `TypeDefOrRef` token per
    /// `GenericParamConstraint` row (II.22.21) naming a class, interface or type parameter.
    ///
    /// **BOTH HALVES OR NEITHER.** A constraint has two encodings and reading one is worse than
    /// reading none: a consumer that took only the rows would report `where T : class` as
    /// unconstrained, and one that took only the flags would miss every named constraint. Returning
    /// them together is what stops a caller choosing accidentally.
    ///
    /// **KEYED BY `(owner, number)`, NOT BY ROW.** `GenericParamConstraint.Owner` is a ROW index
    /// into `GenericParam`, and row order is not parameter order -- II.22.20's sort is a property
    /// the file asserts rather than one a reader may assume. Resolving through the row and then
    /// keying by the declared `Number` means a mis-sorted input yields the right constraints on the
    /// right parameter instead of a plausible permutation, which is the failure that would silently
    /// enforce `where T : IFoo` against `U`.
    #[must_use]
    pub fn generic_param_constraints(&self) -> BTreeMap<(u32, u32), (u32, Vec<Token>)> {
        let rows: Vec<(u32, u32, u32)> = self
            .generic_params()
            .map(|(number, flags, owner, _)| (owner, number, flags))
            .collect();
        let mut result: BTreeMap<(u32, u32), (u32, Vec<Token>)> = BTreeMap::new();
        for &(owner, number, flags) in &rows {
            result.entry((owner, number)).or_insert((flags, Vec::new()));
        }
        for index in 1..=self.tables.row_count(table::GENERIC_PARAM_CONSTRAINT) {
            let Some(row) = self.tables.row(table::GENERIC_PARAM_CONSTRAINT, index) else {
                continue;
            };
            let Some(&(owner, number, _)) = rows.get(row.raw(0).saturating_sub(1) as usize) else {
                continue;
            };
            let token = crate::CodedIndex::TypeDefOrRef.decode(row.raw(1));
            if token.table() == 0 {
                continue;
            }
            if let Some((_, constraints)) = result.get_mut(&(owner, number)) {
                constraints.push(token);
            }
        }
        result
    }

    /// Every generic METHOD's declared type-parameter names, keyed by the owning `MethodDef` row
    /// and ordered by the `Number` column -- the `!!0` half of `GenericParam`, where
    /// [`Assembly::type_parameter_names`] reads the `!0` half.
    ///
    /// **A CALLER THAT HAS ONLY THE TYPE HALF SEES EVERY IMPORTED GENERIC METHOD AS
    /// NON-GENERIC**, because the coded-index tag it filters on discards exactly these rows. That
    /// is not a missing feature that announces itself: an imported `T Id<T>(T)` read without this
    /// has an empty parameter list, so a call site naming `Id<int>(x)` is told the method is not
    /// generic at all -- a confidently wrong diagnostic rather than a gap.
    ///
    /// Same `Number` ordering discipline as the type half, for the same reason: II.22.20's sort is
    /// a property the file asserts rather than one a reader may assume.
    #[must_use]
    pub fn method_type_parameter_names(&self) -> BTreeMap<u32, Vec<&'a str>> {
        let mut by_owner: BTreeMap<u32, Vec<(u32, &'a str)>> = BTreeMap::new();
        for (number, _flags, owner, name) in self.generic_params() {
            if owner & 1 == 0 {
                continue;
            }
            if let Some(name) = name {
                by_owner.entry(owner >> 1).or_default().push((number, name));
            }
        }
        by_owner
            .into_iter()
            .map(|(owner, mut parameters)| {
                parameters.sort_by_key(|&(number, _)| number);
                (owner, parameters.into_iter().map(|(_, name)| name).collect())
            })
            .collect()
    }

    /// Every generic TYPE's declared type-parameter names, keyed by the owning `TypeDef` row and
    /// ordered by the `Number` column (II.22.20). Indexed once for the whole assembly, like
    /// [`Assembly::param_array_params`], so a caller walking every type does not rescan the table
    /// per type. Method type parameters are excluded -- the owner tag selects `TypeDef` only.
    ///
    /// **ORDERED BY `Number`, NEVER BY ROW ORDER.** II.22.20 requires the table sorted by owner
    /// then number, but that sort is a property the file ASSERTS rather than one a reader can
    /// assume, and `GenericParamConstraint` indexes `GenericParam` BY ROW -- so a future writer that
    /// re-sorts has to keep both true. Reading the number explicitly means a mis-sorted input yields
    /// the right names in the right order instead of a plausible permutation of them, which is the
    /// failure that would show up as a diagnostic naming `Box<U, T>`.
    #[must_use]
    pub fn type_parameter_names(&self) -> BTreeMap<u32, Vec<&'a str>> {
        let mut by_owner: BTreeMap<u32, Vec<(u32, &'a str)>> = BTreeMap::new();
        for (number, _flags, owner, name) in self.generic_params() {
            if owner & 1 != 0 {
                continue;
            }
            if let Some(name) = name {
                by_owner.entry(owner >> 1).or_default().push((number, name));
            }
        }
        by_owner
            .into_iter()
            .map(|(owner, mut parameters)| {
                parameters.sort_by_key(|&(number, _)| number);
                (owner, parameters.into_iter().map(|(_, name)| name).collect())
            })
            .collect()
    }

    /// The unmanaged import name of a P/Invoke method -- its `DllImport` entry point -- from the
    /// `ImplMap` table (II.22.22): `[MappingFlags(u16), MemberForwarded, ImportName, ImportScope]`.
    /// Returns the `ImportName` of the row whose `MemberForwarded` is this `MethodDef` rid, or `None`
    /// for an ordinary method. The AOT lowering turns a call to such a method into a `CallNative` to
    /// the returned symbol (the C ABI boundary the own-linker resolves).
    #[must_use]
    pub fn pinvoke_import(&self, method_rid: u32) -> Option<&'a str> {
        let forwarded = (method_rid << 1) | 1;
        (1..=self.tables.row_count(table::IMPL_MAP)).find_map(|index| {
            let row = self.tables.row(table::IMPL_MAP, index)?;
            if row.raw(1) == forwarded {
                self.strings().get(row.raw(2)).ok()
            } else {
                None
            }
        })
    }

    /// The unmanaged MODULE (DLL) name of a P/Invoke method -- its `DllImport` library --
    /// from the `ImplMap` row's `ImportScope` column, a `ModuleRef` (II.22.31) whose only
    /// column is the name. `None` for an ordinary method.
    #[must_use]
    pub fn pinvoke_module(&self, method_rid: u32) -> Option<&'a str> {
        let forwarded = (method_rid << 1) | 1;
        (1..=self.tables.row_count(table::IMPL_MAP)).find_map(|index| {
            let row = self.tables.row(table::IMPL_MAP, index)?;
            if row.raw(1) != forwarded {
                return None;
            }
            let scope = self.tables.row(table::MODULE_REF, row.raw(3))?;
            self.strings().get(scope.raw(0)).ok()
        })
    }

    /// The [`CharSet`] of a P/Invoke method, from its `ImplMap` MappingFlags (column 0, mask `0x0006`).
    /// `None` for an ordinary method (no `ImplMap` row). The string-marshaling layer reads this to pick
    /// the native encoding of a `string` argument.
    #[must_use]
    pub fn pinvoke_charset(&self, method_rid: u32) -> Option<CharSet> {
        let forwarded = (method_rid << 1) | 1;
        (1..=self.tables.row_count(table::IMPL_MAP)).find_map(|index| {
            let row = self.tables.row(table::IMPL_MAP, index)?;
            (row.raw(1) == forwarded).then(|| match row.raw(0) & 0x0006 {
                0x0002 => CharSet::Ansi,
                0x0004 => CharSet::Unicode,
                0x0006 => CharSet::Auto,
                _ => CharSet::NotSpecified,
            })
        })
    }

    /// The decoded signature of the `TypeSpec` named by `token` (II.23.2.14): the type a
    /// `TypeSpec` row stands for, e.g. `SigType::Array { element, rank }` for `int[,]`.
    /// `None` when `token` is not a `TypeSpec` or its blob does not decode. This is the
    /// seam an AOT lowering uses to recover an array's element type and rank from the
    /// `TypeSpec` that a `newobj`/`Get`/`Set` `MemberRef` points at.
    #[must_use]
    pub fn type_spec_signature(&self, token: Token) -> Option<SigType> {
        if token.table() != table::TYPE_SPEC {
            return None;
        }
        let row = self.tables.row(table::TYPE_SPEC, token.row())?;
        let blob = self.image.blob().get(row.raw(0)).ok()?;
        parse_type(blob).ok()
    }

    /// The local-variable slots that a method body's `StandAloneSig` token describes (II.23.2.6), by slot number.
    /// Empty for a token that names no local-variable signature.
    #[must_use]
    pub fn local_signature(&self, token: Token) -> Vec<LocalVar> {
        if token.table() != table::STAND_ALONE_SIG {
            return Vec::new();
        }
        self.tables
            .row(table::STAND_ALONE_SIG, token.row())
            .and_then(|row| self.image.blob().get(row.raw(0)).ok())
            .and_then(|blob| parse_local_vars(blob).ok())
            .unwrap_or_default()
    }

    /// Whether a struct of the assembly that has instance fields declares a packing or a size for a sequential
    /// layout ([`TypeDef::declared_layout`]).
    #[must_use]
    pub fn declares_a_struct_layout(&self) -> bool {
        (1..=self.tables.row_count(table::CLASS_LAYOUT))
            .filter_map(|index| self.tables.row(table::CLASS_LAYOUT, index))
            .filter_map(|row| self.type_def(row.raw(2)))
            .any(|type_def| {
                type_def.declared_layout() != DeclaredLayout::default() && type_def.fields().any(|field| !field.is_static())
            })
    }

    /// [`Assembly::type_spec_signature`], and the required custom modifiers the `TypeSpec`'s blob
    /// applies ([`crate::signature::parse_type_with_modifiers`]).
    #[must_use]
    pub fn type_spec_signature_with_modifiers(&self, token: Token) -> Option<(SigType, Vec<Token>)> {
        if token.table() != table::TYPE_SPEC {
            return None;
        }
        let row = self.tables.row(table::TYPE_SPEC, token.row())?;
        let blob = self.image.blob().get(row.raw(0)).ok()?;
        crate::signature::parse_type_with_modifiers(blob).ok()
    }

    /// The `MethodDef` at 1-based `index`, or `None` if out of range.
    #[must_use]
    pub fn method(&self, index: u32) -> Option<Method<'a>> {
        if index == 0 || index > self.tables.row_count(table::METHOD_DEF) {
            return None;
        }
        Some(Method {
            assembly: *self,
            index,
        })
    }

    /// The underlying method a `MethodSpec` token (II.22.29) instantiates: its
    /// `MethodDefOrRef` (a `MethodDef` or `MemberRef`), so a generic-method call (e.g.
    /// `Array.Empty<int>()`) can be resolved through the generic definition. `None` if the
    /// token is not a `MethodSpec` or is out of range.
    #[must_use]
    pub fn method_spec_method(&self, token: Token) -> Option<Token> {
        if token.table() != table::METHOD_SPEC {
            return None;
        }
        self.tables
            .row(table::METHOD_SPEC, token.row())
            .map(|row| row.token(0))
    }

    /// The type ARGUMENTS a `MethodSpec` token supplies at its call site (II.22.29's `Instantiation`
    /// blob, II.23.2.15) -- the `int` of `Identity<int>(..)`.
    ///
    /// The companion to [`method_spec_method`](Self::method_spec_method), which answers WHICH generic
    /// method a site instantiates; this answers WITH WHAT. A consumer needs both to substitute, and
    /// having only the first is how a call binds to the open definition and leaves `!!0` unresolved.
    ///
    /// `None` if the token is not a `MethodSpec`, is out of range, or its blob does not decode --
    /// a malformed instantiation is refused rather than reported as zero arguments, which would read
    /// as a call to a non-generic method.
    #[must_use]
    pub fn method_spec_instantiation(&self, token: Token) -> Option<Vec<SigType>> {
        if token.table() != table::METHOD_SPEC {
            return None;
        }
        let row = self.tables.row(table::METHOD_SPEC, token.row())?;
        let blob = self.image.blob().get(row.raw(1)).ok()?;
        crate::signature::parse_method_spec(blob).ok()
    }

    /// The raw initializer bytes a `Field` token's RVA points at (II.22.18 `FieldRVA`) --
    /// the data backing a `RuntimeHelpers.InitializeArray` (a constant array literal). The
    /// slice is sized exactly to the field's value-type byte size (its `ClassLayout`
    /// `ClassSize`, the compiler-synthesized `__StaticArrayInitTypeSize=N`), so the caller
    /// reads a precise blob. `None` if the field has no `FieldRVA` row, no resolvable size,
    /// or the RVA is unmapped (e.g. a bare metadata image with no backing PE).
    #[must_use]
    pub fn field_rva_data(&self, field_token: Token) -> Option<&'a [u8]> {
        if field_token.table() != table::FIELD {
            return None;
        }
        let field_index = field_token.row();
        let rva = (1..=self.tables.row_count(table::FIELD_RVA))
            .filter_map(|index| self.tables.row(table::FIELD_RVA, index))
            .find(|row| row.raw(1) == field_index)
            .map(|row| row.raw(0))
            .filter(|&rva| rva != 0)?;
        let size = self.field_rva_blob_size(field_index)? as usize;
        let file = self.file?;
        PeImage::parse(file).ok()?.slice_at_rva(rva, size).ok()
    }

    /// The byte size of an RVA-backed field's initializer blob. Two shapes occur, both emitted
    /// by csc for a constant array literal `T[] a = {...}`:
    ///   * a synthesized value type (`__StaticArrayInitTypeSize=N`) -- the size is its
    ///     `ClassLayout` `ClassSize` (any blob length);
    ///   * a PRIMITIVE field reused as the holder when the blob is exactly 1/2/4/8 bytes (csc's
    ///     size optimization types it `int8`/`int16`/`int32`/`int64` rather than minting a struct)
    ///     -- the size is the primitive's width. Without this case a power-of-two-sized literal
    ///     (e.g. `byte[]{1,2,3,4}` in an `int32` field, or `int[]{42}`) had no resolvable size, so
    ///     `field_rva_data` returned `None` and `InitializeArray` silently left the array zeroed.
    /// `None` if the field's type is neither (or its value type has no `ClassLayout`).
    fn field_rva_blob_size(&self, field_index: u32) -> Option<u32> {
        let blob = self
            .tables
            .row(table::FIELD, field_index)
            .and_then(|row| self.image.blob().get(row.raw(2)).ok())?;
        match parse_field(blob).ok()? {
            SigType::ValueType(type_token) => {
                if type_token.table() != table::TYPE_DEF {
                    return None;
                }
                (1..=self.tables.row_count(table::CLASS_LAYOUT))
                    .filter_map(|index| self.tables.row(table::CLASS_LAYOUT, index))
                    .find(|row| row.raw(2) == type_token.row())
                    .map(|row| row.raw(1))
            }
            primitive => primitive_field_size(&primitive),
        }
    }

    /// Resolves a `call`/`callvirt` method token to its target: the name, declaring
    /// type, and signature, plus whether it is defined in this assembly (a
    /// `MethodDef`) or referenced from another (a `MemberRef`). This is what a
    /// consumer of decoded CIL -- an interpreter or an AOT lowering -- needs to bind
    /// a call to its callee. Returns `None` for a token that is neither.
    #[must_use]
    pub fn resolve_method(&self, token: Token) -> Option<ResolvedMethod<'a>> {
        self.resolve_method_owned_by(token, |method_index| self.method_owner(method_index))
    }

    /// The type owning every `MethodDef` row, read in one pass, for a caller that resolves many
    /// method tokens of this assembly: [`Assembly::resolve_method`] finds a definition's owner by
    /// walking the TypeDef table, and [`MethodOwners::resolve_method`] reads it from the index.
    #[must_use]
    pub fn method_owners(&self) -> MethodOwners<'a> {
        MethodOwners::new(*self)
    }

    /// The constructors that this assembly's attributes name, for a caller that reads many attributes: each is
    /// resolved once, however many attributes it has.
    #[must_use]
    pub fn attribute_constructors(&self) -> AttributeConstructors<'a> {
        AttributeConstructors { owners: self.method_owners(), resolved: BTreeMap::new() }
    }

    /// [`Assembly::resolve_method`], with the owning type of a `MethodDef` answered by `owner`.
    ///
    /// The one resolution both forms share: a caller with a single token asks
    /// [`Assembly::method_owner`], and a pass over a whole table asks a [`MethodOwners`] index
    /// built once, so the two can differ only in how long the owner takes to find.
    fn resolve_method_owned_by(
        &self,
        token: Token,
        owner: impl Fn(u32) -> Option<TypeDef<'a>>,
    ) -> Option<ResolvedMethod<'a>> {
        match token.table() {
            table::METHOD_DEF => {
                let method = self.method(token.row())?;
                Some(ResolvedMethod {
                    name: method.name(),
                    declaring_type: owner(token.row()).and_then(|owner| owner.name()),
                    signature: method.signature(),
                    kind: MethodKind::Definition(token.row()),
                })
            }
            table::MEMBER_REF => {
                let member = self.member_ref(token.row())?;
                Some(ResolvedMethod {
                    name: member.name(),
                    declaring_type: self.type_token_name(member.parent()),
                    signature: member.method_signature(),
                    kind: MethodKind::Reference,
                })
            }
            _ => None,
        }
    }

    /// The layout of a value type (a struct or enum) named by a `TypeDef` token: its
    /// instance fields, in declaration order, placed per `target`, with the
    /// reference-offset map. Recurses into nested value-type fields. This is the one
    /// shared layout the backend (stack slots + GC stack maps) and the runtime (the
    /// flat heap + boxing) consume, so neither re-derives it. A field whose type is a
    /// value type in another assembly (a `TypeRef`) cannot be resolved here and is a
    /// `LayoutError::UnresolvedValueType`; a field whose type instantiates a generic value
    /// type (`int?`) needs a substitution this crate does not perform and is a
    /// `LayoutError::UnresolvedInstantiation`. A field instantiating a generic class is a
    /// reference and lays out here like any other.
    pub fn value_type_layout(
        &self,
        token: Token,
        target: &TargetLayout,
    ) -> Result<TypeLayout, LayoutError> {
        if token.table() != table::TYPE_DEF {
            return Err(LayoutError::UnresolvedValueType(token));
        }
        let type_def = self.type_def(token.row()).ok_or(LayoutError::UnresolvedValueType(token))?;
        let fields: Vec<SigType> = type_def
            .fields()
            .filter(|field| !field.is_static())
            .filter_map(|field| field.signature())
            .collect();
        layout_declared_value_type(&fields, type_def.declared_layout(), target, &|nested| match nested {
            SigType::ValueType(token) => self.value_type_layout(*token, target).ok(),
            _ => None,
        })
    }

    /// The byte offset of an instance field within its declaring type, by the field's
    /// token -- the seam from a `Field` token to a layout offset. Finds the type that
    /// declares the field, lays it out, and returns the offset of that field's slot
    /// (in declaration order among the instance fields). `None` if the token names no
    /// instance field of a layable type. The offset is from the type's field block;
    /// a reference type's object header, if any, is the runtime's to add.
    #[must_use]
    pub fn field_offset(&self, field: Token, target: &TargetLayout) -> Option<u32> {
        if field.table() != table::FIELD {
            return None;
        }
        for type_def in self.type_defs() {
            let mut index = 0usize;
            for candidate in type_def.fields() {
                if candidate.is_static() {
                    continue;
                }
                if candidate.token() == field {
                    let layout = self.value_type_layout(type_def.token(), target).ok()?;
                    return layout.field_offsets.get(index).copied();
                }
                index += 1;
            }
        }
        None
    }

    /// The signature type of a field, by its `Field` token -- the seam from an `ldfld`/`stfld`
    /// operand to the field's type, so the lowering can type the loaded value (a reference field
    /// reads an `ObjectRef`, not an `int`). `None` if the token names no field.
    #[must_use]
    pub fn field_signature(&self, field: Token) -> Option<SigType> {
        if field.table() != table::FIELD {
            return None;
        }
        Field {
            assembly: *self,
            index: field.row(),
        }
        .signature()
    }

    /// The `TypeDef` that owns the method at `method_index`, found by the method
    /// ranges the `TypeDef.MethodList` column delimits.
    ///
    /// This walks the TypeDef table, so a pass that asks it once per row of another table pays
    /// rows x types; such a pass builds a [`MethodOwners`] index first.
    fn method_owner(&self, method_index: u32) -> Option<TypeDef<'a>> {
        (1..=self.tables.row_count(table::TYPE_DEF)).find_map(|type_index| {
            let (first, last) = self.child_range(table::TYPE_DEF, type_index, 5, table::METHOD_DEF);
            (first..last).contains(&method_index).then_some(TypeDef {
                assembly: *self,
                index: type_index,
            })
        })
    }

    /// The `TypeDef` that declares the method definition `token` names, found by walking the TypeDef
    /// table's method runs; `None` for a token that is not a `MethodDef`.
    ///
    /// [`MethodOwners::owner_of`] answers the same from an index built once, which is the form for a
    /// caller asking about many tokens. Both read the owner from its ROW; that function says why a
    /// name does not identify one.
    #[must_use]
    pub fn method_def_owner(&self, token: Token) -> Option<TypeDef<'a>> {
        if token.table() != table::METHOD_DEF {
            return None;
        }
        self.method_owner(token.row())
    }

    /// The type declaring the attribute constructor `constructor`, with a `MethodDef`'s owner read
    /// from `owners`: the identity of an attribute in metadata, since a `CustomAttribute` row
    /// (II.22.10) names its constructor and never its type.
    fn attribute_type(&self, constructor: Token, owners: &MethodOwners<'a>) -> Option<TypeName<'a>> {
        match constructor.table() {
            table::METHOD_DEF => owners.owner(constructor.row())?.name(),
            table::MEMBER_REF => self.type_token_name(self.member_ref(constructor.row())?.parent()),
            _ => None,
        }
    }

    /// The namespace and name of a type token -- a `TypeRef` or `TypeDef` (the two
    /// `TypeDefOrRef` cases that name a concrete type, e.g. a `MemberRef` parent, a base
    /// type, or a `newarr` element); `None` for any other table (such as a `TypeSpec`,
    /// which carries a signature rather than a name). Also normalizes a signature's
    /// `Class`/`ValueType` token to a portable name for cross-assembly matching.
    #[must_use]
    pub fn type_token_name(&self, token: Token) -> Option<TypeName<'a>> {
        match token.table() {
            table::TYPE_REF => self
                .type_ref(token.row())
                .and_then(|type_ref| type_ref.name()),
            table::TYPE_DEF => self
                .type_def(token.row())
                .and_then(|type_def| type_def.name()),
            _ => None,
        }
    }

    /// The namespace, enclosing types in declaration order, and simple name.
    /// A definition names its parent through NestedClass and a reference
    /// through ResolutionScope (ECMA-335 II.22.32 and II.22.38). A repeated
    /// row means a cycle, so malformed metadata has no name.
    fn type_name_chain(&self, token: Token) -> Option<(&'a str, Vec<&'a str>, &'a str)> {
        let own = self.type_token_name(token)?;
        let mut namespace = own.namespace;
        let mut parents = Vec::new();
        let mut seen = Vec::new();
        let mut current = token;
        while let Some(outer) = self.enclosing_token(current) {
            if seen.contains(&outer) {
                return None;
            }
            seen.push(outer);
            let name = self.type_token_name(outer)?;
            parents.push(name.name);
            namespace = name.namespace;
            current = outer;
        }
        parents.reverse();
        Some((namespace, parents, own.name))
    }

    /// The dotted parent path and simple name used by member lookup. For
    /// `Ns.Outer+Inner` this returns `("Ns.Outer", "Inner")`.
    #[must_use]
    pub fn type_token_full_name(&self, token: Token) -> Option<(String, String)> {
        let (namespace, parents, name) = self.type_name_chain(token)?;
        let mut path = String::from(namespace);
        for outer in parents {
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(outer);
        }
        Some((path, String::from(name)))
    }

    /// The reflection name of a definition or reference. A plus sign separates
    /// nested types so that `Ns.Outer+Inner` and `Ns.Outer.Inner` are distinct
    /// (ECMA-335 IV.5.5, System.Type.AssemblyQualifiedName).
    #[must_use]
    pub fn type_full_name(&self, token: Token) -> Option<String> {
        let (namespace, parents, name) = self.type_name_chain(token)?;
        let mut full = String::from(namespace);
        if !namespace.is_empty() {
            full.push('.');
        }
        for outer in parents {
            full.push_str(outer);
            full.push('+');
        }
        full.push_str(name);
        Some(full)
    }

    /// The token of the type `token` is nested in, or `None` when it is top level. The enclosing
    /// type lives in a different place for each table -- `NestedClass` for a `TypeDef` (II.22.32),
    /// the `ResolutionScope` for a `TypeRef` (II.22.38) -- and a `ResolutionScope` that is NOT a
    /// `TypeRef` is an assembly or module, which means top level.
    #[must_use]
    pub fn enclosing_token(&self, token: Token) -> Option<Token> {
        match token.table() {
            table::TYPE_DEF => self
                .type_def(token.row())
                .and_then(|type_def| type_def.enclosing_type())
                .map(|outer| outer.token()),
            table::TYPE_REF => {
                let scope = self.type_ref(token.row())?.resolution_scope();
                (scope.table() == table::TYPE_REF).then_some(scope)
            }
            _ => None,
        }
    }

    /// The exception TAG for a type, for the no-GC tag-dispatch exception model: one `u32`
    /// identifying the exception type identically wherever it is named -- the throw site,
    /// every catch, and the runtime -- so the compiler, interpreter, and AOT backend never
    /// diverge. It is a deterministic FNV-1a hash of the type's full name with the high bit
    /// set, so it needs no shared table and is always a nonzero "failure" value (0 = no
    /// exception in flight). `0` if the token names no type.
    ///
    /// A per-name hash (not .NET's canonical HResults) is used because a tag-DISPATCH model
    /// needs tags UNIQUE per type, and the canonical HResults collide (e.g.
    /// ArgumentNullException and NullReferenceException are both 0x80004003). A future
    /// `[HResult(N)]` attribute will pin a chosen value; a well-known-BCL-HResult table is a
    /// later refinement layered on top.
    ///
    /// A type that a build calls by its assembly as well ([`qualifier`](Self::qualifier)) has the tag of that whole name.
    #[must_use]
    pub fn exception_tag(&self, type_token: Token) -> u32 {
        let Some(full) = self.type_full_name(type_token) else {
            return 0;
        };
        match self.qualifier(type_token) {
            Some(assembly) => exception_tag_for_name("", &alloc::format!("{assembly}::{full}")),
            None => exception_tag_for_name("", &full),
        }
    }

    /// The AOT exception base-chain tag vector for `type_token` -- `[tag(T), tag(base(T)),
    /// ..., tag(System.Exception)]`, leaf first -- read from the `<ExceptionBaseChain>`
    /// custom attribute the compiler emits on a referenced (BCL) exception type. The tags
    /// use the same formula as [`Assembly::exception_tag`].
    ///
    /// `None` for a type with no such attribute -- an in-program exception, whose chain the
    /// AOT walks itself via `extends()`. The middle-base `catch (BaseType)` subtype test is
    /// `catch_tag`'s membership in this vector (exact-match and catch-all need only the tag).
    #[must_use]
    pub fn exception_base_chain(&self, type_token: Token) -> Option<Vec<u32>> {
        for attribute in self.custom_attributes(type_token) {
            let is_chain = self
                .resolve_method(attribute.constructor)
                .and_then(|method| method.declaring_type)
                .is_some_and(|name| {
                    name.namespace.is_empty() && name.name == "<ExceptionBaseChain>"
                });
            if is_chain {
                return decode_exception_base_chain(attribute.value);
            }
        }
        None
    }

    /// The custom attributes applied to `parent`, from the `CustomAttribute`
    /// table (II.22.10): each yields the constructor token and the raw value blob.
    /// Every CustomAttribute row's constructor token (II.22.10, the `Type` column), in one table
    /// pass. A ctor is referenced ONLY from this table, never a method body, so the loader feeds
    /// these through its call-binding to make an attribute's ctor resolvable (a `const decimal`'s
    /// DecimalConstantAttribute, a `[Field]`-target attribute) even though nothing constructs it.
    pub fn custom_attribute_ctors(&self) -> impl Iterator<Item = Token> + '_ {
        (1..=self.tables.row_count(table::CUSTOM_ATTRIBUTE))
            .filter_map(move |index| self.tables.row(table::CUSTOM_ATTRIBUTE, index).map(|row| row.token(1)))
    }

    /// Whether `parent` carries the custom attribute named `namespace`.`name`.
    ///
    /// Attribute presence is asked in several crates that share no dependency but this one -- the
    /// interpreter's loader binds `[RuntimeProvided]` seams to intrinsics, and the AOT build asks the
    /// same question of the same metadata. Each grew its own copy of this walk, which is fine until
    /// the two answer differently. One implementation, so they cannot.
    ///
    /// Matches on the declaring type of the attribute's CONSTRUCTOR, which is how an attribute is
    /// identified in metadata: a `CustomAttribute` row names its ctor, not its type.
    ///
    /// **THIS IS O(CustomAttribute ROWS) AND MUST NOT BE CALLED PER MEMBER.** `custom_attributes`
    /// scans the whole table to find one parent's rows, so asking it about every method of a
    /// reference assembly is rows x members -- and on a real reference set that dominates the
    /// whole cost of loading it, by an order of magnitude over everything else put together.
    ///
    /// Use [`Assembly::tokens_with_attribute`] to index the whole assembly in ONE pass and then ask
    /// the set. This entry point is for a caller with a SINGLE token in hand.
    #[must_use]
    pub fn has_attribute(&self, parent: Token, namespace: &str, name: &str) -> bool {
        self.custom_attributes(parent).any(|attribute| {
            self.resolve_method(attribute.constructor)
                .and_then(|ctor| ctor.declaring_type)
                .is_some_and(|declaring| declaring.namespace == namespace && declaring.name == name)
        })
    }

    /// Every token carrying `[namespace.name]`, computed in ONE pass over the CustomAttribute table
    /// (II.22.10) -- the set form of [`Assembly::has_attribute`], for a caller that would otherwise
    /// ask it once per member.
    ///
    /// Same shape and the same reason as [`Assembly::param_array_params`] and
    /// [`Assembly::conditional_symbols`], which index one attribute each. Those two already carried
    /// the warning ("*catastrophic across a large reference assembly*") when three later attribute
    /// reads were written as per-member calls anyway, so this is the general form rather than a
    /// fourth special case: the attribute is a parameter, and the next one needs no new function.
    ///
    /// Keyed by TOKEN, not by row, because the parents span tables -- a `Field`, a `Property` and a
    /// `MethodDef` row all number from 1 and a row-keyed set would answer for whichever shares the
    /// number.
    #[must_use]
    pub fn tokens_with_attribute(&self, namespace: &str, name: &str) -> BTreeSet<Token> {
        self.attributes_of_type(namespace, name).map(|(parent, _)| parent).collect()
    }

    /// The value blob (II.23.3) of `[namespace.name]` on every token that carries it, read in the same one pass. Of several on
    /// one token this keeps the first.
    #[must_use]
    pub fn attribute_values(&self, namespace: &str, name: &str) -> BTreeMap<Token, &'a [u8]> {
        let mut found = BTreeMap::new();
        for (parent, attribute) in self.attributes_of_type(namespace, name) {
            found.entry(parent).or_insert(attribute.value);
        }
        found
    }

    /// Every attribute of the type `namespace`.`name` beside the token that carries it. An assembly applies an attribute type
    /// through a few constructors and many rows, so the type of each constructor is resolved once.
    fn attributes_of_type<'s>(
        &'s self,
        namespace: &'s str,
        name: &'s str,
    ) -> impl Iterator<Item = (Token, CustomAttribute<'a>)> + 's {
        let owners = MethodOwners::new(*self);
        let mut constructors: BTreeMap<Token, bool> = BTreeMap::new();
        self.all_custom_attributes().filter(move |(_, attribute)| {
            *constructors.entry(attribute.constructor).or_insert_with(|| {
                self.attribute_type(attribute.constructor, &owners)
                    .is_some_and(|declaring| declaring.namespace == namespace && declaring.name == name)
            })
        })
    }

    /// The single `string` argument of every assembly-level custom attribute of type
    /// `namespace`.`name`, in table order: the shape of every declaration a build makes ABOUT the
    /// assembly it is producing (a friend, a required capability, a compilation symbol).
    ///
    /// Attributes on the Assembly manifest row (II.22.2's row 1, II.22.10's parent), so it never
    /// sees an attribute on a type or a member. An `AllowMultiple` attribute yields one entry per
    /// application and a single-application one yields at most one; a row whose blob does not decode
    /// as one string is skipped rather than reported, because a foreign attribute of a shape this
    /// reader does not know is not an error.
    ///
    /// The constructor signature is taken to be one `string` rather than resolved, because the ctor
    /// of an attribute declared in ANOTHER assembly arrives as a `MemberRef` whose signature this
    /// reader would have to decode to learn what the caller has already told it.
    #[must_use]
    pub fn assembly_attribute_strings(&self, namespace: &str, name: &str) -> Vec<&'a str> {
        let assembly_row = Token::new(table::ASSEMBLY, 1);
        let mut values = Vec::new();
        for attribute in self.custom_attributes(assembly_row) {
            let declaring = self
                .resolve_method(attribute.constructor)
                .and_then(|ctor| ctor.declaring_type);
            let matches = declaring
                .is_some_and(|declaring| declaring.namespace == namespace && declaring.name == name);
            if !matches {
                continue;
            }
            let decoded =
                decode_custom_attribute(attribute.value, &[SigType::String], &|_| element::I4);
            if let Some(decoded) = decoded
                && let Some(AttrArg::Str(value)) = decoded.fixed.first()
            {
                values.push(*value);
            }
        }
        values
    }

    /// The simple names of the assemblies this one declares as FRIENDS: the string argument of
    /// every `[assembly: System.Runtime.CompilerServices.InternalsVisibleTo("...")]` row on the
    /// Assembly manifest (II.22.2's row 1, II.22.10's parent).
    ///
    /// THE ARGUMENT IS AN ASSEMBLY DISPLAY NAME, NOT A SIMPLE NAME. A strong-named friend is
    /// spelled `"Friend, PublicKey=0024..."`, so everything from the first comma is dropped and the
    /// remainder trimmed -- a reader that compared the whole string would match no strong-named
    /// reference assembly at all, which is the majority of the .NET reference pack.
    #[must_use]
    pub fn friend_assemblies(&self) -> Vec<&'a str> {
        self.assembly_attribute_strings(
            "System.Runtime.CompilerServices",
            "InternalsVisibleToAttribute",
        )
        .into_iter()
        .map(|display_name| display_name.split(',').next().unwrap_or(display_name).trim())
        .collect()
    }

    /// Whether `method_token` is a `[Lamella.Runtime.RuntimeProvided]` seam: a method whose body the
    /// VES supplies, carrying only a placeholder in source.
    #[must_use]
    pub fn is_runtime_provided(&self, method_token: Token) -> bool {
        self.has_attribute(method_token, "Lamella.Runtime", "RuntimeProvidedAttribute")
    }

    /// Whether `method_token` declares that its COMPILED-OUT DEFAULT IS THE INTENDED ANSWER
    /// (`[Lamella.Runtime.IntendedDefault]`) -- i.e. a build that does not synthesize this seam is
    /// still correct.
    ///
    /// This is the distinction that lets a toolchain ERROR on an unsynthesized seam whose default is
    /// a silent wrong answer, while leaving alone the seams whose absence is the truth. An UNMARKED
    /// `[RuntimeProvided]` method is therefore not "assumed fine" -- it is undeclared, and a
    /// consumer enforcing this is entitled to refuse it. See the attribute's own source for the
    /// triage rule, including why intendedness that holds on only one tier does not count.
    #[must_use]
    pub fn is_intended_default(&self, method_token: Token) -> bool {
        self.has_attribute(method_token, "Lamella.Runtime", "IntendedDefaultAttribute")
    }

    /// Every custom attribute in the assembly, paired with the token it is attached to.
    ///
    /// [`custom_attributes`](Self::custom_attributes) filters this table for ONE parent, so asking it
    /// per member walks the whole table per member. A caller that wants every attachment -- a scan,
    /// a census -- should walk it once through here instead: the cost stops being the product of two
    /// table sizes, and every parent kind is covered without enumerating which kinds to ask about.
    pub fn all_custom_attributes(&self) -> impl Iterator<Item = (Token, CustomAttribute<'a>)> + '_ {
        let blob = self.image.blob();
        (1..=self.tables.row_count(table::CUSTOM_ATTRIBUTE)).filter_map(move |index| {
            let row = self.tables.row(table::CUSTOM_ATTRIBUTE, index)?;
            Some((
                row.token(0),
                CustomAttribute {
                    constructor: row.token(1),
                    value: blob.get(row.raw(2)).unwrap_or(&[]),
                },
            ))
        })
    }

    /// Every `CustomAttribute` row (ECMA-335 6th ed II.22.10) whose parent is `parent`, in table
    /// order, each carrying its constructor token and its raw value blob (ECMA-335 6th ed II.23.3).
    ///
    /// **THIS SCANS THE WHOLE TABLE FOR ONE PARENT, so a call per member is rows x members.** It is
    /// the right entry point for a caller holding a SINGLE token; a caller asking about every member
    /// of an assembly wants [`Assembly::tokens_with_attribute`], which indexes the table in one pass.
    /// The same warning on [`Assembly::has_attribute`] records what the difference measured.
    #[must_use]
    pub fn custom_attributes(
        &self,
        parent: Token,
    ) -> impl Iterator<Item = CustomAttribute<'a>> + '_ {
        let blob = self.image.blob();
        (1..=self.tables.row_count(table::CUSTOM_ATTRIBUTE)).filter_map(move |index| {
            let row = self.tables.row(table::CUSTOM_ATTRIBUTE, index)?;
            let owner = row.token(0);
            if owner.table() == parent.table() && owner.row() == parent.row() {
                Some(CustomAttribute {
                    constructor: row.token(1),
                    value: blob.get(row.raw(2)).unwrap_or(&[]),
                })
            } else {
                None
            }
        })
    }

    /// The `Param` row indices that carry `[System.ParamArrayAttribute]` -- a C# `params`
    /// array. Computed in ONE pass over the CustomAttribute table (II.22.10), so a caller
    /// can mark every `params` method at load without an O(rows)-per-parameter scan (which
    /// is catastrophic across a large reference assembly). `resolve_method` returns `None`
    /// for an unresolvable attribute ctor, so a foreign attribute is skipped.
    #[must_use]
    pub fn param_array_params(&self) -> BTreeSet<u32> {
        let owners = MethodOwners::new(*self);
        let mut params = BTreeSet::new();
        for index in 1..=self.tables.row_count(table::CUSTOM_ATTRIBUTE) {
            let Some(row) = self.tables.row(table::CUSTOM_ATTRIBUTE, index) else {
                continue;
            };
            let parent = row.token(0);
            if parent.table() != table::PARAM {
                continue;
            }
            let is_param_array = self
                .attribute_type(row.token(1), &owners)
                .is_some_and(|name| {
                    name.namespace == "System" && name.name == "ParamArrayAttribute"
                });
            if is_param_array {
                params.insert(parent.row());
            }
        }
        params
    }

    /// Methods marked `[System.Diagnostics.Conditional("SYMBOL")]` (24.4.2), as a map from the
    /// `MethodDef` row to its symbols. A call to such a method is omitted unless one of the
    /// symbols is defined at the call site. One pass over `CustomAttribute` (like
    /// [`Assembly::param_array_params`]) to avoid an O(rows)-per-method scan of the BCL.
    #[must_use]
    pub fn conditional_symbols(&self) -> BTreeMap<u32, Vec<Box<str>>> {
        let owners = MethodOwners::new(*self);
        let mut map: BTreeMap<u32, Vec<Box<str>>> = BTreeMap::new();
        for index in 1..=self.tables.row_count(table::CUSTOM_ATTRIBUTE) {
            let Some(row) = self.tables.row(table::CUSTOM_ATTRIBUTE, index) else {
                continue;
            };
            let parent = row.token(0);
            if parent.table() != table::METHOD_DEF {
                continue;
            }
            let is_conditional = self
                .attribute_type(row.token(1), &owners)
                .is_some_and(|name| {
                    name.namespace == "System.Diagnostics" && name.name == "ConditionalAttribute"
                });
            if !is_conditional {
                continue;
            }
            let blob = self.image.blob().get(row.raw(2)).unwrap_or(&[]);
            if let Some(symbol) = conditional_attribute_symbol(blob) {
                map.entry(parent.row()).or_default().push(symbol);
            }
        }
        map
    }

    /// The methods marked `[UnmanagedCallersOnly]` (II.22.10 scan, matched by the attribute type name
    /// regardless of namespace, so a clean-room Lamella attribute of that name works too), each mapped to
    /// its EXPORT-NAME override: the attribute's `EntryPoint` named argument if present, else `None` (the
    /// AOT then uses the method's own name). Naming a method this way makes it a global symbol the linker
    /// resolves a `CallNative` against -- so a managed method can BACK a native seam: a C# `lamella_gc_alloc`
    /// the AOT's own `new` then calls. One pass over CustomAttribute (like
    /// [`Assembly::conditional_symbols`]) to avoid an O(rows)-per-method scan of the BCL.
    #[must_use]
    pub fn unmanaged_callers_only(&self) -> BTreeMap<u32, Option<Box<str>>> {
        let owners = MethodOwners::new(*self);
        let mut exports = BTreeMap::new();
        for index in 1..=self.tables.row_count(table::CUSTOM_ATTRIBUTE) {
            let Some(row) = self.tables.row(table::CUSTOM_ATTRIBUTE, index) else {
                continue;
            };
            let parent = row.token(0);
            if parent.table() != table::METHOD_DEF {
                continue;
            }
            let is_unmanaged_callers_only = self
                .attribute_type(row.token(1), &owners)
                .is_some_and(|name| name.name == "UnmanagedCallersOnlyAttribute");
            if !is_unmanaged_callers_only {
                continue;
            }
            let blob = self.image.blob().get(row.raw(2)).unwrap_or(&[]);
            let entry_point =
                decode_custom_attribute(blob, &[], &|_| element::I4).and_then(|decoded| {
                    decoded
                        .named
                        .into_iter()
                        .find_map(|named| match named.value {
                            AttrArg::Str(s) if named.name == "EntryPoint" => {
                                Some(Box::<str>::from(s))
                            }
                            _ => None,
                        })
                });
            exports.insert(parent.row(), entry_point);
        }
        exports
    }

    /// The constant value attached to `parent` (a Field/Param/Property token),
    /// from the `Constant` table (II.22.9), or `None` if it has no constant.
    ///
    /// This scans the table for one parent. A caller asking about every field or parameter of an
    /// assembly wants [`Assembly::constants`], which reads the table once.
    #[must_use]
    pub fn constant(&self, parent: Token) -> Option<ConstantValue> {
        for index in 1..=self.tables.row_count(table::CONSTANT) {
            let row = self.tables.row(table::CONSTANT, index)?;
            let owner = row.token(1);
            if owner.table() == parent.table() && owner.row() == parent.row() {
                let element_type = row.raw(0) as u8;
                let blob = self.image.blob().get(row.raw(2)).ok()?;
                return decode_constant(element_type, blob);
            }
        }
        None
    }

    /// Every [`Assembly::constant`] answer at once: the value of each Field, Param and Property
    /// that has one, keyed by its token, read in ONE pass over the `Constant` table (II.22.9).
    ///
    /// It answers exactly as asking each token would. The first row naming a parent decides it,
    /// so a parent whose first row does not decode is absent, as [`Assembly::constant`] answers
    /// `None` for it, even when a later row names the same parent; and the pass ends at a row that
    /// cannot be read, where that scan ends too.
    #[must_use]
    pub fn constants(&self) -> BTreeMap<Token, ConstantValue> {
        let mut values = BTreeMap::new();
        let mut decided = BTreeSet::new();
        for index in 1..=self.tables.row_count(table::CONSTANT) {
            let Some(row) = self.tables.row(table::CONSTANT, index) else {
                break;
            };
            let owner = row.token(1);
            if !decided.insert(owner) {
                continue;
            }
            let element_type = row.raw(0) as u8;
            if let Ok(blob) = self.image.blob().get(row.raw(2))
                && let Some(value) = decode_constant(element_type, blob)
            {
                values.insert(owner, value);
            }
        }
        values
    }

    /// The `[first, last)` child run for a type located through a map table
    /// (`PropertyMap`/`EventMap`, II.22.35/12): find the map row for the type,
    /// then take its list column to the next map row's (or the child table end).
    fn mapped_range(&self, map: u8, type_index: u32, child: u8) -> (u32, u32) {
        let map_rows = self.tables.row_count(map);
        for map_index in self.tables.rows_that_may_belong_to(map, type_index) {
            let Some(row) = self.tables.row(map, map_index) else {
                break;
            };
            if row.raw(0) == type_index {
                let first = row.raw(1);
                let last = if map_index < map_rows {
                    self.tables
                        .row(map, map_index + 1)
                        .map_or(first, |next| next.raw(1))
                } else {
                    self.tables.row_count(child) + 1
                };
                return (first, last);
            }
        }
        (1, 1)
    }

    /// The half-open `[first, last)` range of child rows owned by an owner row,
    /// from the owner's list column and the next owner's (II.22.11 run pattern).
    fn child_range(&self, owner: u8, owner_index: u32, list_col: usize, child: u8) -> (u32, u32) {
        let first = self
            .tables
            .row(owner, owner_index)
            .map_or(1, |row| row.raw(list_col));
        let last = if owner_index < self.tables.row_count(owner) {
            self.tables
                .row(owner, owner_index + 1)
                .map_or(first, |row| row.raw(list_col))
        } else {
            self.tables.row_count(child) + 1
        };
        (first, last)
    }
}

/// The `TypeDef` owning each `MethodDef` row of an assembly, read in one pass over the TypeDef
/// table's method runs (II.22.37), from [`Assembly::method_owners`]: the owner
/// [`Assembly::resolve_method`] finds by walking the types, for every row at once, so a caller can
/// resolve one method token after another without walking the types each time.
#[derive(Debug, Clone)]
pub struct MethodOwners<'a> {
    assembly: Assembly<'a>,
    /// The owning `TypeDef` row of each `MethodDef` row from 0 through the last readable one,
    /// indexed by the `MethodDef` row; 0 where no run contains the row.
    owners: Vec<u32>,
}

impl<'a> MethodOwners<'a> {
    fn new(assembly: Assembly<'a>) -> MethodOwners<'a> {
        let methods = readable_rows(&assembly.tables, table::METHOD_DEF);
        let mut owners = alloc::vec![0; methods as usize + 1];
        for type_index in 1..=assembly.tables.row_count(table::TYPE_DEF) {
            let (first, last) =
                assembly.child_range(table::TYPE_DEF, type_index, 5, table::METHOD_DEF);
            for method_index in first..last.min(methods.saturating_add(1)) {
                let owner = &mut owners[method_index as usize];
                if *owner == 0 {
                    *owner = type_index;
                }
            }
        }
        MethodOwners { assembly, owners }
    }

    /// [`Assembly::resolve_method`], with a `MethodDef`'s owner read from this index: the same
    /// answer for every token, malformed metadata included.
    #[must_use]
    pub fn resolve_method(&self, token: Token) -> Option<ResolvedMethod<'a>> {
        self.assembly
            .resolve_method_owned_by(token, |method_index| self.owner(method_index))
    }

    /// The `TypeDef` that declares the method definition `token` names, read from this index; `None`
    /// for a token that is not a `MethodDef`.
    ///
    /// **A DEFINITION's OWNER IS A ROW, NEVER A NAME.** [`ResolvedMethod::declaring_type`] carries
    /// only the owner's namespace and name, and a NESTED type's namespace is empty (II.22.32), so
    /// `A.Node` and `B.Node` carry the same pair. Turning that pair back into a type with
    /// [`Assembly::find_type`] answers whichever of the two comes first in the table.
    #[must_use]
    pub fn owner_of(&self, token: Token) -> Option<TypeDef<'a>> {
        if token.table() != table::METHOD_DEF {
            return None;
        }
        self.owner(token.row())
    }

    /// The `TypeDef` that owns the method at `method_index`, as the walk of
    /// [`Assembly::resolve_method`] answers.
    fn owner(&self, method_index: u32) -> Option<TypeDef<'a>> {
        match self.owners.get(method_index as usize) {
            Some(0) => None,
            Some(&index) => Some(TypeDef {
                assembly: self.assembly,
                index,
            }),
            None => self.assembly.method_owner(method_index),
        }
    }
}

/// The constructors that an assembly's attributes name, from [`Assembly::attribute_constructors`]. A large
/// class library has a hundred attributes for each constructor of one, and to resolve a constructor is to decode
/// its signature.
#[derive(Debug, Clone)]
pub struct AttributeConstructors<'a> {
    owners: MethodOwners<'a>,
    resolved: BTreeMap<Token, Option<ResolvedMethod<'a>>>,
}

impl<'a> AttributeConstructors<'a> {
    /// What [`MethodOwners::resolve_method`] answers for the constructor of an attribute.
    pub fn resolve(&mut self, constructor: Token) -> Option<&ResolvedMethod<'a>> {
        let Self { owners, resolved } = self;
        resolved.entry(constructor).or_insert_with(|| owners.resolve_method(constructor)).as_ref()
    }
}

/// How many of `table`'s rows read: a prefix of the table, since its rows lie end to end and a
/// header may claim more of them than its data holds.
fn readable_rows(tables: &Tables<'_>, table: u8) -> u32 {
    let (mut readable, mut at_most) = (0, tables.row_count(table));
    while readable < at_most {
        let middle = readable + (at_most - readable).div_ceil(2);
        if tables.row(table, middle).is_some() {
            readable = middle;
        } else {
            at_most = middle - 1;
        }
    }
    readable
}

/// The single string argument of a `[Conditional("X")]` value blob (II.23.3): the `0x0001`
/// prolog, then a `SerString` (a compressed length, then UTF-8 bytes). `None` if malformed.
fn conditional_attribute_symbol(blob: &[u8]) -> Option<Box<str>> {
    let rest = blob.get(2..)?;
    let (length, consumed) = read_compressed_u32(rest).ok()?;
    let bytes = rest.get(consumed..consumed + length as usize)?;
    core::str::from_utf8(bytes).ok().map(Box::from)
}

/// A navigable type definition (II.22.37).
#[derive(Debug, Clone, Copy)]
pub struct TypeDef<'a> {
    assembly: Assembly<'a>,
    index: u32,
}

impl<'a> TypeDef<'a> {
    /// The type's namespace and name.
    #[must_use]
    pub fn name(&self) -> Option<TypeName<'a>> {
        self.assembly.type_name(self.index)
    }

    /// This type's `TypeDef` token (e.g. to pass to [`Assembly::value_type_layout`]).
    #[must_use]
    pub fn token(&self) -> Token {
        Token::new(table::TYPE_DEF, self.index)
    }

    /// The type attribute flags (II.23.1.15).
    #[must_use]
    pub fn flags(&self) -> u32 {
        self.assembly
            .tables
            .row(table::TYPE_DEF, self.index)
            .map_or(0, |row| row.raw(0))
    }

    /// The base-class/interface token from the `Extends` column, nil for none.
    #[must_use]
    pub fn extends(&self) -> Token {
        self.assembly
            .tables
            .row(table::TYPE_DEF, self.index)
            .map_or(Token::new(0, 0), |row| row.token(3))
    }

    /// Whether the type is public.
    #[must_use]
    pub fn is_public(&self) -> bool {
        flags::type_is_public(self.flags())
    }

    /// Whether code of another assembly can name the type: it is public, or nested where such code or a class derived there sees it,
    /// and so is each type around it (ECMA-335 6th ed II.23.1.15, VisibilityMask). An assembly's friends see more, which this does not count.
    #[must_use]
    pub fn is_seen_outside(&self) -> bool {
        const MASK: u32 = 0x7;
        const PUBLIC: u32 = 0x1;
        // NestedPublic, NestedFamily and NestedFamORAssem.
        const NESTED: [u32; 3] = [0x2, 0x4, 0x7];
        let mut current = *self;
        for _ in 0..MOST_ENCLOSING_TYPES {
            let visibility = current.flags() & MASK;
            if visibility == PUBLIC {
                return true;
            }
            if !NESTED.contains(&visibility) {
                return false;
            }
            let Some(outer) = current.enclosing_type() else {
                return false;
            };
            current = outer;
        }
        false
    }

    /// Whether the type is nested in another type (II.23.1.15): it has no namespace of its
    /// own and is named through its enclosing type, never by a simple name.
    #[must_use]
    pub fn is_nested(&self) -> bool {
        flags::type_is_nested(self.flags())
    }

    /// Whether the type is an interface.
    #[must_use]
    pub fn is_interface(&self) -> bool {
        flags::type_is_interface(self.flags())
    }

    /// Whether this type's initializer has RELAXED timing (`beforefieldinit`) -- see
    /// [`flags::type_is_before_field_init`](crate::flags::type_is_before_field_init) for the two
    /// rules and why the difference is not observable without asking.
    #[must_use]
    pub fn is_before_field_init(&self) -> bool {
        flags::type_is_before_field_init(self.flags())
    }

    /// Whether the type is abstract.
    #[must_use]
    pub fn is_abstract(&self) -> bool {
        flags::type_is_abstract(self.flags())
    }

    /// Whether the type has explicit layout, each field at the offset its `FieldLayout` row states
    /// (`[StructLayout(LayoutKind.Explicit)]`).
    #[must_use]
    pub fn is_explicit_layout(&self) -> bool {
        flags::type_is_explicit_layout(self.flags())
    }

    /// The type's `ClassLayout` row (II.22.8) as `(packing size, class size)`: what
    /// `[StructLayout(Pack = n, Size = m)]` writes. `None` when the type has no row.
    #[must_use]
    pub fn class_layout(&self) -> Option<(u32, u32)> {
        let tables = &self.assembly.tables;
        (1..=tables.row_count(table::CLASS_LAYOUT))
            .filter_map(|index| tables.row(table::CLASS_LAYOUT, index))
            .find(|row| row.raw(2) == self.index)
            .map(|row| (row.raw(0), row.raw(1)))
    }

    /// The packing and the size that the type declares for a sequential layout, in the form
    /// [`layout_declared_value_type`] takes them. A type that declares neither gets the default, and so does one whose
    /// layout is explicit, whose fields the sequential rule does not place, and a class, whose fields follow its
    /// base's.
    #[must_use]
    pub fn declared_layout(&self) -> DeclaredLayout {
        match self.class_layout() {
            Some((packing, size)) if self.is_value_type() && !self.is_explicit_layout() => DeclaredLayout { packing, size },
            _ => DeclaredLayout::default(),
        }
    }

    /// How many values of its one field's type the struct has room for, when it declares a size: 8 for
    /// `[StructLayout(LayoutKind.Sequential, Size = 32)] struct S { int A; }`. This is the form in which a
    /// compiler writes a fixed-size buffer (`fixed int data[8];`): the field is the first element, and the
    /// declared size makes room for the rest, which only a pointer reaches.
    ///
    /// 1 for every other type: a class, an explicit layout, a struct with no field or with several, one whose
    /// field is no number of a fixed width, and one that declares no size or one that is not a whole number of
    /// the field's.
    #[must_use]
    pub fn repeated_field_count(&self) -> u32 {
        let mut fields = self.fields().filter(|field| !field.is_static());
        let (Some(field), None) = (fields.next(), fields.next()) else {
            return 1;
        };
        let width = match field.signature() {
            Some(SigType::Boolean | SigType::I1 | SigType::U1) => 1,
            Some(SigType::Char | SigType::I2 | SigType::U2) => 2,
            Some(SigType::I4 | SigType::U4 | SigType::R4) => 4,
            Some(SigType::I8 | SigType::U8 | SigType::R8) => 8,
            _ => return 1,
        };
        let size = self.declared_layout().size;
        if size > width && size.is_multiple_of(width) { size / width } else { 1 }
    }

    /// Whether the type is sealed.
    #[must_use]
    pub fn is_sealed(&self) -> bool {
        flags::type_is_sealed(self.flags())
    }

    /// Whether the base class chain reaches `System.Delegate` or `System.MulticastDelegate`.
    #[must_use]
    pub fn is_delegate(&self) -> bool {
        let mut base = self.extends();
        for _ in 0..64 {
            if base.row() == 0 {
                return false;
            }
            let Some(name) = self.assembly.type_token_name(base) else {
                return false;
            };
            if name.namespace == "System" && matches!(name.name, "MulticastDelegate" | "Delegate") {
                return true;
            }
            if base.table() != table::TYPE_DEF {
                return false;
            }
            let Some(parent) = self.assembly.type_def(base.row()) else {
                return false;
            };
            base = parent.extends();
        }
        false
    }

    /// A value type extends `System.ValueType` or `System.Enum`. The abstract class
    /// `System.Enum` itself takes a reference receiver (ECMA-335 6th ed II.10.1.3).
    #[must_use]
    pub fn is_value_type(&self) -> bool {
        let enum_base = TypeName { namespace: "System", name: "Enum" };
        match self.assembly.type_token_name(self.extends()) {
            Some(TypeName { namespace: "System", name: "ValueType" }) => {
                self.name() != Some(enum_base) || !self.assembly.is_core_library()
            }
            base => base == Some(enum_base),
        }
    }

    /// The type's fields.
    pub fn fields(&self) -> impl Iterator<Item = Field<'a>> + '_ {
        let (first, last) = self
            .assembly
            .child_range(table::TYPE_DEF, self.index, 4, table::FIELD);
        (first..last).map(move |index| Field {
            assembly: self.assembly,
            index,
        })
    }

    /// The type's methods.
    pub fn methods(&self) -> impl Iterator<Item = Method<'a>> + '_ {
        let (first, last) =
            self.assembly
                .child_range(table::TYPE_DEF, self.index, 5, table::METHOD_DEF);
        (first..last).map(move |index| Method {
            assembly: self.assembly,
            index,
        })
    }

    /// The interfaces this type implements, as `TypeDefOrRef` tokens (II.22.23).
    /// `InterfaceImpl` is a side table keyed by the implementing type: these are the
    /// rows whose `Class` is this type.
    pub fn interfaces(&self) -> impl Iterator<Item = Token> + '_ {
        self.interface_impls().map(|(_, interface)| interface)
    }

    /// [`TypeDef::interfaces`], each beside the token of its `InterfaceImpl` row, which is what an attribute about the implemented
    /// interface is attached to.
    pub fn interface_impls(&self) -> impl Iterator<Item = (Token, Token)> + '_ {
        let index = self.index;
        self.assembly.tables.rows_that_may_belong_to(table::INTERFACE_IMPL, index).filter_map(move |row_index| {
            let row = self.assembly.tables.row(table::INTERFACE_IMPL, row_index)?;
            (row.raw(0) == index).then(|| (Token::new(table::INTERFACE_IMPL, row_index), row.token(1)))
        })
    }

    /// This type's explicit method overrides (II.22.27 `MethodImpl`), each as a
    /// `(body, declaration)` pair of `MethodDefOrRef` tokens: `body` is the method
    /// in this type that implements `declaration` (the overridden virtual/interface
    /// method). `MethodImpl` is a side table keyed by the implementing type's `Class`
    /// column: these are the rows whose `Class` is this type -- the wiring an
    /// explicit interface member implementation (`int IA.Value()`) needs, since it is
    /// reachable only through the interface slot, never by its own (mangled) name.
    pub fn method_impls(&self) -> impl Iterator<Item = (Token, Token)> + '_ {
        let index = self.index;
        self.assembly.tables.rows_that_may_belong_to(table::METHOD_IMPL, index).filter_map(move |row_index| {
            let row = self.assembly.tables.row(table::METHOD_IMPL, row_index)?;
            (row.raw(0) == index).then(|| (row.token(1), row.token(2)))
        })
    }

    /// The custom attributes applied to this type.
    pub fn custom_attributes(&self) -> impl Iterator<Item = CustomAttribute<'a>> + '_ {
        self.assembly
            .custom_attributes(Token::new(table::TYPE_DEF, self.index))
    }

    /// The type's properties (II.22.34, located through `PropertyMap`).
    pub fn properties(&self) -> impl Iterator<Item = Property<'a>> + '_ {
        let (first, last) =
            self.assembly
                .mapped_range(table::PROPERTY_MAP, self.index, table::PROPERTY);
        (first..last).map(move |index| Property {
            assembly: self.assembly,
            index,
        })
    }

    /// The type's events (II.22.13, located through `EventMap`).
    pub fn events(&self) -> impl Iterator<Item = Event<'a>> + '_ {
        let (first, last) = self
            .assembly
            .mapped_range(table::EVENT_MAP, self.index, table::EVENT);
        (first..last).map(move |index| Event {
            assembly: self.assembly,
            index,
        })
    }

    /// The type this type is nested in, if any (II.22.32).
    #[must_use]
    pub fn enclosing_type(&self) -> Option<TypeDef<'a>> {
        for index in self.assembly.tables.rows_that_may_belong_to(table::NESTED_CLASS, self.index) {
            let row = self.assembly.tables.row(table::NESTED_CLASS, index)?;
            if row.raw(0) == self.index {
                return self.assembly.type_def(row.raw(1));
            }
        }
        None
    }

    /// The types nested directly within this type (II.22.32).
    pub fn nested_types(&self) -> impl Iterator<Item = TypeDef<'a>> + '_ {
        let enclosing = self.index;
        (1..=self.assembly.tables.row_count(table::NESTED_CLASS)).filter_map(move |index| {
            let row = self.assembly.tables.row(table::NESTED_CLASS, index)?;
            (row.raw(1) == enclosing).then(|| self.assembly.type_def(row.raw(0)))?
        })
    }
}

/// A navigable property definition (II.22.34).
#[derive(Debug, Clone, Copy)]
pub struct Property<'a> {
    assembly: Assembly<'a>,
    index: u32,
}

impl<'a> Property<'a> {
    /// The property's name.
    #[must_use]
    pub fn name(&self) -> Option<&'a str> {
        let row = self.assembly.tables.row(table::PROPERTY, self.index)?;
        self.assembly.strings().get(row.raw(1)).ok()
    }

    /// This property's `Property` metadata token (e.g. for its custom attributes).
    #[must_use]
    pub fn token(&self) -> Token {
        Token::new(table::PROPERTY, self.index)
    }

    /// The property attribute flags (II.23.1.14).
    #[must_use]
    pub fn flags(&self) -> u32 {
        self.assembly
            .tables
            .row(table::PROPERTY, self.index)
            .map_or(0, |row| row.raw(0))
    }
}

/// A navigable event definition (II.22.13).
#[derive(Debug, Clone, Copy)]
pub struct Event<'a> {
    assembly: Assembly<'a>,
    index: u32,
}

impl<'a> Event<'a> {
    /// The event's name.
    #[must_use]
    pub fn name(&self) -> Option<&'a str> {
        let row = self.assembly.tables.row(table::EVENT, self.index)?;
        self.assembly.strings().get(row.raw(1)).ok()
    }

    /// The event's `Event` metadata token (II.22.13), the key under which its custom attributes are recorded.
    #[must_use]
    pub fn token(&self) -> Token {
        Token::new(table::EVENT, self.index)
    }

    /// The event's delegate type, as a `TypeDefOrRef` token.
    #[must_use]
    pub fn event_type(&self) -> Token {
        self.assembly
            .tables
            .row(table::EVENT, self.index)
            .map_or(Token::new(0, 0), |row| row.token(2))
    }
}

/// A navigable field definition (II.22.15).
#[derive(Debug, Clone, Copy)]
pub struct Field<'a> {
    assembly: Assembly<'a>,
    index: u32,
}

impl<'a> Field<'a> {
    /// The field's name.
    #[must_use]
    pub fn name(&self) -> Option<&'a str> {
        let row = self.assembly.tables.row(table::FIELD, self.index)?;
        self.assembly.strings().get(row.raw(1)).ok()
    }

    /// The field attribute flags (II.23.1.5).
    #[must_use]
    pub fn flags(&self) -> u32 {
        self.assembly
            .tables
            .row(table::FIELD, self.index)
            .map_or(0, |row| row.raw(0))
    }

    /// The field's decoded type signature.
    #[must_use]
    pub fn signature(&self) -> Option<SigType> {
        let row = self.assembly.tables.row(table::FIELD, self.index)?;
        let blob = self.assembly.image.blob().get(row.raw(2)).ok()?;
        parse_field(blob).ok()
    }

    /// The field's decoded type signature and its REQUIRED custom modifiers.
    ///
    /// A field carries them -- `modreq(System.Runtime.CompilerServices.IsVolatile)` is how a
    /// `volatile` field is spelled -- and II.7.1.1 makes an unrecognized one a reason to refuse the
    /// member, so a consumer asking "may I use this field" needs both halves from one decode rather
    /// than a second walk of the same blob.
    #[must_use]
    pub fn signature_with_modifiers(&self) -> Option<(SigType, alloc::vec::Vec<Token>)> {
        let row = self.assembly.tables.row(table::FIELD, self.index)?;
        let blob = self.assembly.image.blob().get(row.raw(2)).ok()?;
        crate::signature::parse_field_with_modifiers(blob).ok()
    }

    /// Whether the field is static.
    #[must_use]
    pub fn is_static(&self) -> bool {
        flags::field_is_static(self.flags())
    }

    /// This field's `Field` token.
    #[must_use]
    pub fn token(&self) -> Token {
        Token::new(table::FIELD, self.index)
    }

    /// Whether the field is a `const` literal.
    #[must_use]
    pub fn is_literal(&self) -> bool {
        flags::field_is_literal(self.flags())
    }

    /// Whether only the type's initializer writes the field (`readonly`).
    #[must_use]
    pub fn is_init_only(&self) -> bool {
        flags::field_is_init_only(self.flags())
    }

    /// Whether the field has initial data in the program file, which [`Assembly::field_rva_data`] reads.
    #[must_use]
    pub fn has_data(&self) -> bool {
        flags::field_has_data(self.flags())
    }

    /// The field's constant value, if it has one (a `const` field or enum member).
    #[must_use]
    pub fn constant(&self) -> Option<ConstantValue> {
        self.assembly.constant(Token::new(table::FIELD, self.index))
    }
}

/// A navigable method definition (II.22.26).
#[derive(Debug, Clone, Copy)]
pub struct Method<'a> {
    assembly: Assembly<'a>,
    index: u32,
}

impl<'a> Method<'a> {
    /// The method's name.
    #[must_use]
    pub fn name(&self) -> Option<&'a str> {
        let row = self.assembly.tables.row(table::METHOD_DEF, self.index)?;
        self.assembly.strings().get(row.raw(3)).ok()
    }

    /// The method's `MethodDef` row index (its metadata rid) -- the key a Portable PDB
    /// uses for sequence points and local-variable names.
    #[must_use]
    pub fn rid(&self) -> u32 {
        self.index
    }

    /// This method's `MethodDef` metadata token -- e.g. to look up its custom attributes.
    #[must_use]
    pub fn token(&self) -> Token {
        Token::new(table::METHOD_DEF, self.index)
    }

    /// The custom attributes applied to this method (II.22.10) -- e.g. `[Obsolete]` on a
    /// constructor, or a `[RuntimeProvided]` marker a loader reads to bind an intrinsic.
    pub fn custom_attributes(&self) -> impl Iterator<Item = CustomAttribute<'a>> + '_ {
        self.assembly
            .custom_attributes(Token::new(table::METHOD_DEF, self.index))
    }

    /// The method attribute flags (II.23.1.10).
    #[must_use]
    pub fn flags(&self) -> u32 {
        self.assembly
            .tables
            .row(table::METHOD_DEF, self.index)
            .map_or(0, |row| row.raw(2))
    }

    /// The method implementation flags (II.23.1.11): the `ImplFlags` column. Its
    /// `CodeTypeMask` says whether the body is CIL, native, or provided by the runtime
    /// -- the last is the conforming seam a managed BCL method crosses to a runtime
    /// intrinsic (see [`crate::flags::method_impl`]).
    #[must_use]
    pub fn impl_flags(&self) -> u32 {
        self.assembly
            .tables
            .row(table::METHOD_DEF, self.index)
            .map_or(0, |row| row.raw(1))
    }

    /// The relative virtual address of the method body, 0 for none (abstract,
    /// extern).
    #[must_use]
    pub fn rva(&self) -> u32 {
        self.assembly
            .tables
            .row(table::METHOD_DEF, self.index)
            .map_or(0, |row| row.raw(0))
    }

    /// The method's signature as raw blob bytes, undecoded.
    ///
    /// For a caller that needs to inspect a signature this build's decoder declines -- a generic one,
    /// today -- without that refusal becoming an absence. [`Self::signature`] is the decoding
    /// accessor and answers `None` for exactly those; this answers the bytes either way, and the
    /// caller does its own walk.
    #[must_use]
    pub fn signature_blob(&self) -> &'a [u8] {
        self.assembly
            .tables
            .row(table::METHOD_DEF, self.index)
            .and_then(|row| self.assembly.image.blob().get(row.raw(4)).ok())
            .unwrap_or(&[])
    }

    /// The method's decoded signature.
    #[must_use]
    pub fn signature(&self) -> Option<MethodSig> {
        let row = self.assembly.tables.row(table::METHOD_DEF, self.index)?;
        let blob = self.assembly.image.blob().get(row.raw(4)).ok()?;
        parse_method(blob).ok()
    }

    /// The method's CIL body, decoded through [`lamella_cil`]. `None` for a method
    /// with no body (abstract, extern), or when the assembly was built from a bare
    /// metadata image with no backing PE.
    #[must_use]
    pub fn body(&self) -> Option<MethodBodyImage> {
        let file = self.assembly.file?;
        let rva = self.rva();
        if rva == 0 {
            return None;
        }
        let offset = PeImage::parse(file).ok()?.rva_to_offset(rva).ok()?;
        read_method_body(file.get(offset..)?).ok()
    }

    /// The method's raw CIL body bytes -- the exact region [`body`](Self::body) decodes (header + CIL +
    /// any exception section), or `None` for a bodyless method / a bare metadata image. A caller can
    /// store these and re-decode the body lazily with [`lamella_cil::read_method_body`], which is the
    /// foundation for keeping the corlib's bodies compact in RAM until a method is actually called.
    #[must_use]
    pub fn body_bytes(&self) -> Option<&'a [u8]> {
        let file = self.assembly.file?;
        let rva = self.rva();
        if rva == 0 {
            return None;
        }
        let offset = PeImage::parse(file).ok()?.rva_to_offset(rva).ok()?;
        let rest = file.get(offset..)?;
        let (_, len) = read_method_body_sized(rest).ok()?;
        rest.get(..len)
    }

    /// The method's decoded body AND its raw bytes in a single decode -- so a loader can scan the
    /// decoded form (for token binding) yet store the compact raw bytes for lazy re-decoding, without
    /// decoding the body twice. `None` for a bodyless method / a bare metadata image.
    #[must_use]
    pub fn body_and_bytes(&self) -> Option<(MethodBodyImage, &'a [u8])> {
        let file = self.assembly.file?;
        let rva = self.rva();
        if rva == 0 {
            return None;
        }
        let offset = PeImage::parse(file).ok()?.rva_to_offset(rva).ok()?;
        let rest = file.get(offset..)?;
        let (body, len) = read_method_body_sized(rest).ok()?;
        Some((body, rest.get(..len)?))
    }

    /// The method's local-variable types, resolving the body's local-variable
    /// signature (a `StandAloneSig`, II.23.2.6). The index in the returned vector is
    /// the local's slot number. Empty when the method declares no locals (or has no
    /// body). This is what an interpreter or AOT lowering needs to type its locals,
    /// and what `lamella-dap` needs to show them.
    ///
    /// TYPES ONLY: the `pinned` constraint a `fixed` statement's holder slot carries is not in
    /// this answer. A consumer that derives a raw address from a slot and reports roots to a
    /// MOVING collector needs [`Self::local_variable_slots`] instead -- see [`LocalVar::pinned`].
    #[must_use]
    pub fn local_variables(&self) -> Vec<SigType> {
        self.local_variable_slots()
            .into_iter()
            .map(|local| local.ty)
            .collect()
    }

    /// The method's local-variable slots COMPLETE -- each slot's type AND its `pinned`
    /// constraint (II.23.2.6), indexed by slot number. Empty when the method declares no
    /// locals (or has no body).
    ///
    /// [`Self::local_variables`] is the types-only view over the same decode. This is the one a
    /// collector-facing consumer wants: a pinned slot is a C# `fixed` statement's holder, and its
    /// promise (do not relocate this object while the slot is live) is what keeps the untracked
    /// `T*` the statement hands the program valid across a collection.
    #[must_use]
    pub fn local_variable_slots(&self) -> Vec<LocalVar> {
        self.body()
            .and_then(|body| body.local_var_sig)
            .map(|token| self.assembly.local_signature(token))
            .unwrap_or_default()
    }

    /// The method's exception-handling clauses (II.25.4.6) with regions as IL BYTE offsets
    /// -- what an AOT/CFG lowering maps to its basic blocks. (`lamella-cil` decodes the EH
    /// table into instruction-index ranges; these are mapped back to byte offsets via the
    /// instruction layout, the same round-trip the body writer uses.) Empty when the method
    /// has no body or no handlers.
    #[must_use]
    pub fn exception_clauses(&self) -> Vec<ExceptionClause> {
        let Some(body) = self.body() else {
            return Vec::new();
        };
        if body.handlers.is_empty() {
            return Vec::new();
        }
        let Some(offsets) = instruction_offsets(&body.code) else {
            return Vec::new();
        };
        let byte_at = |index: u32| {
            offsets
                .get(index as usize)
                .copied()
                .unwrap_or_else(|| offsets.last().copied().unwrap_or(0))
        };
        body.handlers
            .iter()
            .map(|handler| {
                let try_offset = byte_at(handler.try_range.start);
                let handler_offset = byte_at(handler.handler_range.start);
                ExceptionClause {
                    kind: match handler.kind {
                        EhKind::Catch(token) => ExceptionHandlerKind::Catch(token),
                        EhKind::Filter { filter_start } => ExceptionHandlerKind::Filter {
                            filter_offset: byte_at(filter_start),
                        },
                        EhKind::Finally => ExceptionHandlerKind::Finally,
                        EhKind::Fault => ExceptionHandlerKind::Fault,
                    },
                    try_offset,
                    try_length: byte_at(handler.try_range.end).saturating_sub(try_offset),
                    handler_offset,
                    handler_length: byte_at(handler.handler_range.end)
                        .saturating_sub(handler_offset),
                }
            })
            .collect()
    }

    /// Whether the method is static.
    #[must_use]
    pub fn is_static(&self) -> bool {
        flags::method_is_static(self.flags())
    }

    /// Whether the method's body is provided by the runtime (II.23.1.11 `Runtime`): a
    /// bodyless method the runtime supplies. This is the conforming seam a managed BCL
    /// method crosses to a native intrinsic (the standard alternative to the
    /// non-conforming `internalcall`).
    #[must_use]
    pub fn is_runtime_impl(&self) -> bool {
        flags::method_impl_is_runtime(self.impl_flags())
    }

    /// Whether the method is virtual.
    #[must_use]
    pub fn is_virtual(&self) -> bool {
        flags::method_is_virtual(self.flags())
    }

    /// Whether the method is abstract.
    #[must_use]
    pub fn is_abstract(&self) -> bool {
        flags::method_is_abstract(self.flags())
    }

    /// The method's declared parameters (II.22.33). Note the parameter list may
    /// include a row for the return value (sequence 0).
    pub fn params(&self) -> impl Iterator<Item = Param<'a>> + '_ {
        let (first, last) =
            self.assembly
                .child_range(table::METHOD_DEF, self.index, 5, table::PARAM);
        (first..last).map(move |index| Param {
            assembly: self.assembly,
            index,
        })
    }

    /// Whether a parameter carries `System.ParamArrayAttribute` (II.23.2) -- a C#
    /// `params` array, so the method is callable with a variable number of trailing
    /// arguments. Only the last parameter may, but any is checked.
    #[must_use]
    pub fn has_param_array(&self) -> bool {
        self.params().any(|param| {
            self.assembly
                .custom_attributes(param.token())
                .any(|attribute| {
                    self.assembly
                        .resolve_method(attribute.constructor)
                        .and_then(|target| target.declaring_type)
                        .is_some_and(|name| {
                            name.namespace == "System" && name.name == "ParamArrayAttribute"
                        })
                })
        })
    }
}

/// A navigable parameter definition (II.22.33).
#[derive(Debug, Clone, Copy)]
pub struct Param<'a> {
    assembly: Assembly<'a>,
    index: u32,
}

impl<'a> Param<'a> {
    /// The parameter's name, if recorded.
    #[must_use]
    pub fn name(&self) -> Option<&'a str> {
        let row = self.assembly.tables.row(table::PARAM, self.index)?;
        self.assembly.strings().get(row.raw(2)).ok()
    }

    /// The parameter attribute flags (II.23.1.13).
    #[must_use]
    pub fn flags(&self) -> u32 {
        self.assembly
            .tables
            .row(table::PARAM, self.index)
            .map_or(0, |row| row.raw(0))
    }

    /// The 1-based parameter position; 0 marks the return value's row.
    #[must_use]
    pub fn sequence(&self) -> u32 {
        self.assembly
            .tables
            .row(table::PARAM, self.index)
            .map_or(0, |row| row.raw(1))
    }

    /// This parameter's metadata token (for, e.g., its custom attributes).
    #[must_use]
    pub fn token(&self) -> Token {
        Token::new(table::PARAM, self.index)
    }

    /// The parameter's DEFAULT ARGUMENT, if it has one -- the `Constant` row (II.22.9) an
    /// optional parameter carries, which is how a default crosses an assembly boundary.
    ///
    /// `Constant` is keyed on a `HasConstant` coded index, so a `Param` parent reads exactly as a
    /// `Field` parent does; only the token's table differs.
    #[must_use]
    pub fn constant(&self) -> Option<ConstantValue> {
        self.assembly.constant(Token::new(table::PARAM, self.index))
    }
}

/// A navigable referenced-type row (II.22.38).
#[derive(Debug, Clone, Copy)]
pub struct TypeRef<'a> {
    assembly: Assembly<'a>,
    index: u32,
}

impl<'a> TypeRef<'a> {
    /// The referenced type's namespace and name.
    #[must_use]
    pub fn name(&self) -> Option<TypeName<'a>> {
        let row = self.assembly.tables.row(table::TYPE_REF, self.index)?;
        let name = self.assembly.strings().get(row.raw(1)).ok()?;
        let namespace = self.assembly.strings().get(row.raw(2)).ok()?;
        Some(TypeName { namespace, name })
    }

    /// The resolution scope token: where the type is defined (an `AssemblyRef`,
    /// `ModuleRef`, `Module`, or enclosing `TypeRef`).
    #[must_use]
    pub fn resolution_scope(&self) -> Token {
        self.assembly
            .tables
            .row(table::TYPE_REF, self.index)
            .map_or(Token::new(0, 0), |row| row.token(0))
    }

    /// This referenced type's `TypeRef` metadata token.
    #[must_use]
    pub fn token(&self) -> Token {
        Token::new(table::TYPE_REF, self.index)
    }
}

/// A navigable referenced-assembly row (II.22.5).
#[derive(Debug, Clone, Copy)]
pub struct AssemblyRef<'a> {
    assembly: Assembly<'a>,
    index: u32,
}

impl<'a> AssemblyRef<'a> {
    /// The referenced assembly's simple name.
    #[must_use]
    pub fn name(&self) -> Option<&'a str> {
        let row = self.assembly.tables.row(table::ASSEMBLY_REF, self.index)?;
        self.assembly.strings().get(row.raw(6)).ok()
    }

    /// The referenced assembly's version `(major, minor, build, revision)`.
    #[must_use]
    pub fn version(&self) -> (u16, u16, u16, u16) {
        self.assembly
            .tables
            .row(table::ASSEMBLY_REF, self.index)
            .map_or((0, 0, 0, 0), |row| {
                (
                    row.raw(0) as u16,
                    row.raw(1) as u16,
                    row.raw(2) as u16,
                    row.raw(3) as u16,
                )
            })
    }

    /// The reference's flags (II.23.1.2). The `afPublicKey` bit (0x0001) says
    /// [`AssemblyRef::public_key_or_token`] holds the full public key rather than its 8-byte token.
    #[must_use]
    pub fn flags(&self) -> u32 {
        self.assembly
            .tables
            .row(table::ASSEMBLY_REF, self.index)
            .map_or(0, |row| row.raw(4))
    }

    /// The reference's public key or token blob (II.22.5); empty for a tokenless name-only
    /// reference. [`AssemblyRef::flags`] `afPublicKey` distinguishes a full key from a token.
    #[must_use]
    pub fn public_key_or_token(&self) -> &'a [u8] {
        self.assembly
            .tables
            .row(table::ASSEMBLY_REF, self.index)
            .and_then(|row| self.assembly.image.blob().get(row.raw(5)).ok())
            .unwrap_or(&[])
    }
}

/// A navigable member reference (II.22.25): a method or field referenced through
/// its parent type, by name and signature. The runtime resolves a `call`/`ldfld`
/// token to this to find the target.
#[derive(Debug, Clone, Copy)]
pub struct MemberRef<'a> {
    assembly: Assembly<'a>,
    index: u32,
}

impl<'a> MemberRef<'a> {
    /// The token of the member's parent (a `TypeRef`, `TypeDef`, `ModuleRef`,
    /// `MethodDef`, or `TypeSpec`).
    #[must_use]
    pub fn parent(&self) -> Token {
        self.assembly
            .tables
            .row(table::MEMBER_REF, self.index)
            .map_or(Token::new(0, 0), |row| row.token(0))
    }

    /// The referenced member's name.
    #[must_use]
    pub fn name(&self) -> Option<&'a str> {
        let row = self.assembly.tables.row(table::MEMBER_REF, self.index)?;
        self.assembly.strings().get(row.raw(1)).ok()
    }

    /// The raw signature blob.
    #[must_use]
    pub fn signature_blob(&self) -> &'a [u8] {
        self.assembly
            .tables
            .row(table::MEMBER_REF, self.index)
            .and_then(|row| self.assembly.image.blob().get(row.raw(2)).ok())
            .unwrap_or(&[])
    }

    /// Whether the reference is to a field (its signature starts with the FIELD
    /// calling convention) rather than a method.
    #[must_use]
    pub fn is_field(&self) -> bool {
        self.signature_blob().first() == Some(&calling::FIELD)
    }

    /// The referenced method's signature, if this is a method reference.
    #[must_use]
    pub fn method_signature(&self) -> Option<MethodSig> {
        if self.is_field() {
            return None;
        }
        parse_method(self.signature_blob()).ok()
    }

    /// The referenced field's type, if this is a field reference.
    #[must_use]
    pub fn field_type(&self) -> Option<SigType> {
        if self.is_field() {
            parse_field(self.signature_blob()).ok()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::MetadataImage;
    use alloc::vec::Vec;

    const METADATA_SIGNATURE: u32 = 0x424A_5342;

    #[test]
    fn decodes_positional_int_and_string_arguments() {
        let blob = [
            0x01, 0x00, 0x2a, 0x00, 0x00, 0x00, 0x06, b'a', b'n', b's', b'w', b'e', b'r', 0x00,
            0x00,
        ];
        let decoded =
            decode_custom_attribute(&blob, &[SigType::I4, SigType::String], &|_| element::I4)
                .unwrap();
        assert_eq!(decoded.fixed, [AttrArg::Int(42), AttrArg::Str("answer")]);
        assert!(decoded.named.is_empty());
    }

    #[test]
    fn decodes_named_string_and_enum_arguments() {
        let blob = [
            0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x53, 0x0e, 0x04, b'N', b'o', b't',
            b'e', 0x02, b'h', b'i', 0x53, 0x55, 0x05, b'C', b'o', b'l', b'o', b'r', 0x05, b'S',
            b'h', b'a', b'd', b'e', 0x28, 0x00, 0x00, 0x00,
        ];
        let decoded = decode_custom_attribute(&blob, &[SigType::I4], &|name| {
            assert_eq!(name, "Color");
            element::I4
        })
        .unwrap();
        assert_eq!(decoded.fixed, [AttrArg::Int(2)]);
        assert_eq!(
            decoded.named,
            [
                AttrNamed {
                    is_field: true,
                    name: "Note",
                    ty: SigType::String,
                    value: AttrArg::Str("hi"),
                },
                AttrNamed {
                    is_field: true,
                    name: "Shade",
                    ty: SigType::I4,
                    value: AttrArg::Int(40),
                },
            ]
        );
    }

    #[test]
    fn decodes_named_typeof_argument() {
        let blob = [
            0x01, 0x00, 0x01, 0x00, 0x53, 0x50, 0x04, b'K', b'i', b'n', b'd', 0x07, b'P', b'r',
            b'o', b'g', b'r', b'a', b'm',
        ];
        let decoded = decode_custom_attribute(&blob, &[], &|_| element::I4).unwrap();
        assert!(decoded.fixed.is_empty());
        assert_eq!(
            decoded.named,
            [AttrNamed {
                is_field: true,
                name: "Kind",
                ty: SigType::Class(Token(0)),
                value: AttrArg::Type("Program"),
            }]
        );
    }

    #[test]
    fn decodes_positional_typeof_arguments_without_a_tag() {
        let type_parameter = SigType::Class(Token::new(table::TYPE_REF, 1));
        let blob = [
            0x01, 0x00, 0x07, b'P', b'r', b'o', b'g', b'r', b'a', b'm', 0x00, 0x00,
        ];
        let decoded =
            decode_custom_attribute(&blob, &[type_parameter.clone()], &|_| element::I4).unwrap();
        assert_eq!(decoded.fixed, [AttrArg::Type("Program")]);
        assert!(decoded.named.is_empty());
        let null = [0x01, 0x00, 0xFF, 0x00, 0x00];
        let decoded =
            decode_custom_attribute(&null, &[type_parameter.clone()], &|_| element::I4).unwrap();
        assert_eq!(decoded.fixed, [AttrArg::Null]);
        let mixed = [
            0x01, 0x00, 0x07, 0x00, 0x00, 0x00, 0x01, b'A', 0x05, b'a', b'f', b't', b'e', b'r',
            0x00, 0x00,
        ];
        let decoded = decode_custom_attribute(
            &mixed,
            &[SigType::I4, type_parameter.clone(), SigType::String],
            &|_| element::I4,
        )
        .unwrap();
        assert_eq!(
            decoded.fixed,
            [AttrArg::Int(7), AttrArg::Type("A"), AttrArg::Str("after")]
        );
        let array = [
            0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, b'A', 0xFF, 0x00, 0x00,
        ];
        let decoded = decode_custom_attribute(
            &array,
            &[SigType::SzArray(Box::new(type_parameter.clone()))],
            &|_| element::I4,
        )
        .unwrap();
        assert_eq!(
            decoded.fixed,
            [AttrArg::Array(AttrElement::Sig(type_parameter), alloc::vec![AttrArg::Type("A"), AttrArg::Null])]
        );
    }

    #[test]
    fn decodes_a_positional_object_typeof_argument_by_its_tag() {
        let blob = [0x01, 0x00, 0x50, 0x01, b'C', 0x00, 0x00];
        let decoded = decode_custom_attribute(&blob, &[SigType::Object], &|_| element::I4).unwrap();
        assert_eq!(decoded.fixed, [AttrArg::Type("C")]);
    }

    #[test]
    fn decodes_boxed_byte_and_enum_with_the_same_value() {
        let blob = [1, 0, element::U1, 250, 0x55, 1, b'E', 250, 0, 0];
        let parameters = [SigType::Object, SigType::Object];
        let decoded = decode_custom_attribute(&blob, &parameters, &|_| element::U1).unwrap();
        assert_eq!(
            decoded.fixed,
            [
                AttrArg::Boxed(AttrElement::Sig(SigType::U1), Box::new(AttrArg::UInt(250))),
                AttrArg::Boxed(AttrElement::Enum("E"), Box::new(AttrArg::UInt(250))),
            ]
        );
    }

    #[test]
    fn decodes_named_array_arguments() {
        let numbers = [
            0x01, 0x00, 0x01, 0x00, 0x53, 0x1D, 0x08, 0x07, b'N', b'u', b'm', b'b', b'e', b'r', b's',
            0x02, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00,
        ];
        let decoded = decode_custom_attribute(&numbers, &[], &|_| element::I4).unwrap();
        assert_eq!(
            decoded.named,
            [AttrNamed {
                is_field: true,
                name: "Numbers",
                ty: SigType::SzArray(alloc::boxed::Box::new(SigType::I4)),
                value: AttrArg::Array(AttrElement::Sig(SigType::I4), alloc::vec![AttrArg::Int(7), AttrArg::Int(12)]),
            }]
        );
        let types = [
            0x01, 0x00, 0x01, 0x00, 0x54, 0x1D, 0x50, 0x05, b'T', b'y', b'p', b'e', b's', 0x02, 0x00,
            0x00, 0x00, 0x01, b'A', 0xFF,
        ];
        let decoded = decode_custom_attribute(&types, &[], &|_| element::I4).unwrap();
        assert_eq!(
            decoded.named,
            [AttrNamed {
                is_field: false,
                name: "Types",
                ty: SigType::SzArray(alloc::boxed::Box::new(SigType::Class(Token(0)))),
                value: AttrArg::Array(
                    AttrElement::Sig(SigType::Class(Token(0))),
                    alloc::vec![AttrArg::Type("A"), AttrArg::Null],
                ),
            }]
        );
        let kinds = [
            0x01, 0x00, 0x01, 0x00, 0x53, 0x1D, 0x55, 0x05, b'S', b'm', b'a', b'l', b'l', 0x05, b'K',
            b'i', b'n', b'd', b's', 0x01, 0x00, 0x00, 0x00, 0x02,
        ];
        let decoded = decode_custom_attribute(&kinds, &[], &|name| {
            assert_eq!(name, "Small");
            element::U1
        })
        .unwrap();
        assert_eq!(decoded.named[0].value, AttrArg::Array(AttrElement::Enum("Small"), alloc::vec![AttrArg::UInt(2)]));
    }

    #[test]
    fn a_boxed_array_keeps_its_element_type() {
        let blob = [
            0x01, 0x00, 0x1D, 0x55, 0x05, b'S', b'm', b'a', b'l', b'l', 0x01, 0x00, 0x00, 0x00, 0x02, 0x00,
            0x00,
        ];
        let decoded = decode_custom_attribute(&blob, &[SigType::Object], &|_| element::U1).unwrap();
        assert_eq!(decoded.fixed, [AttrArg::Array(AttrElement::Enum("Small"), alloc::vec![AttrArg::UInt(2)])]);
        let blob = [0x01, 0x00, 0x1D, 0x08, 0x01, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00];
        let decoded = decode_custom_attribute(&blob, &[SigType::Object], &|_| element::I4).unwrap();
        assert_eq!(decoded.fixed, [AttrArg::Array(AttrElement::Sig(SigType::I4), alloc::vec![AttrArg::Int(7)])]);
    }

    #[test]
    fn a_wrong_prolog_is_rejected() {
        assert!(decode_custom_attribute(&[0x02, 0x00], &[], &|_| element::I4).is_none());
    }

    /// Builds a metadata root with a `#Strings` heap and a `#~` stream holding one
    /// Module row and two TypeDef rows (`<Module>` and `Foo.Bar`).
    fn synthetic_assembly() -> Vec<u8> {
        let mut strings = Vec::new();
        strings.push(0);
        strings.extend_from_slice(b"MyModule\0");
        strings.extend_from_slice(b"<Module>\0");
        strings.extend_from_slice(b"Bar\0");
        strings.extend_from_slice(b"Foo\0");
        strings.extend_from_slice(b"Object\0");
        strings.extend_from_slice(b"System\0");

        let mut tables = Vec::new();
        tables.extend_from_slice(&0u32.to_le_bytes());
        tables.extend_from_slice(&[2, 0, 0, 0]);
        let valid = (1u64 << table::MODULE) | (1u64 << table::TYPE_REF) | (1u64 << table::TYPE_DEF);
        tables.extend_from_slice(&valid.to_le_bytes());
        tables.extend_from_slice(&0u64.to_le_bytes());
        tables.extend_from_slice(&1u32.to_le_bytes());
        tables.extend_from_slice(&1u32.to_le_bytes());
        tables.extend_from_slice(&2u32.to_le_bytes());
        tables.extend_from_slice(&[0, 0]);
        tables.extend_from_slice(&1u16.to_le_bytes());
        tables.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        tables.extend_from_slice(&0u16.to_le_bytes());
        tables.extend_from_slice(&27u16.to_le_bytes());
        tables.extend_from_slice(&34u16.to_le_bytes());
        tables.extend_from_slice(&0u32.to_le_bytes());
        tables.extend_from_slice(&10u16.to_le_bytes());
        tables.extend_from_slice(&0u16.to_le_bytes());
        tables.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
        tables.extend_from_slice(&0u32.to_le_bytes());
        tables.extend_from_slice(&19u16.to_le_bytes());
        tables.extend_from_slice(&23u16.to_le_bytes());
        tables.extend_from_slice(&[0, 0, 1, 0, 1, 0]);

        let mut root = Vec::new();
        root.extend_from_slice(&METADATA_SIGNATURE.to_le_bytes());
        root.extend_from_slice(&[1, 0, 1, 0]);
        root.extend_from_slice(&0u32.to_le_bytes());
        root.extend_from_slice(&4u32.to_le_bytes());
        root.extend_from_slice(b"v1\0\0");
        root.extend_from_slice(&0u16.to_le_bytes());
        root.extend_from_slice(&2u16.to_le_bytes());
        let headers_len = 24 + (8 + 12) + (8 + 4);
        let strings_offset = headers_len;
        let tables_offset = headers_len + strings.len();
        root.extend_from_slice(&(strings_offset as u32).to_le_bytes());
        root.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        root.extend_from_slice(b"#Strings\0\0\0\0");
        root.extend_from_slice(&(tables_offset as u32).to_le_bytes());
        root.extend_from_slice(&(tables.len() as u32).to_le_bytes());
        root.extend_from_slice(b"#~\0\0");
        assert_eq!(root.len(), headers_len);
        root.extend_from_slice(&strings);
        root.extend_from_slice(&tables);
        root
    }

    #[test]
    fn reads_type_refs_with_scope_and_name() {
        let root = synthetic_assembly();
        let image = MetadataImage::parse_metadata_root(&root).unwrap();
        let assembly = Assembly::from_image(image).unwrap();
        let object = assembly.type_ref(1).unwrap();
        assert_eq!(
            object.name(),
            Some(TypeName {
                namespace: "System",
                name: "Object"
            })
        );
        assert!(object.resolution_scope().is_nil());
        assert_eq!(assembly.type_count(), 2);
    }

    #[test]
    fn type_def_views_expose_name_flags_and_empty_member_ranges() {
        let root = synthetic_assembly();
        let image = MetadataImage::parse_metadata_root(&root).unwrap();
        let assembly = Assembly::from_image(image).unwrap();
        let foo_bar = assembly.type_def(2).unwrap();
        assert_eq!(
            foo_bar.name(),
            Some(TypeName {
                namespace: "Foo",
                name: "Bar"
            })
        );
        assert_eq!(foo_bar.flags(), 0);
        assert!(foo_bar.extends().is_nil());
        assert_eq!(foo_bar.fields().count(), 0);
        assert_eq!(foo_bar.methods().count(), 0);
        assert_eq!(foo_bar.interfaces().count(), 0);
        assert_eq!(foo_bar.custom_attributes().count(), 0);
        assert_eq!(foo_bar.properties().count(), 0);
        assert_eq!(foo_bar.events().count(), 0);
        assert!(foo_bar.enclosing_type().is_none());
        assert_eq!(foo_bar.nested_types().count(), 0);
        assert_eq!(assembly.member_refs().count(), 0);
        assert!(assembly.member_ref(1).is_none());
        assert!(assembly.type_def(0).is_none());
        assert!(assembly.type_def(3).is_none());
    }

    #[test]
    fn enumerates_the_module_and_types() {
        let root = synthetic_assembly();
        let image = MetadataImage::parse_metadata_root(&root).unwrap();
        let assembly = Assembly::from_image(image).unwrap();
        assert_eq!(assembly.module_name(), Some("MyModule"));
        assert_eq!(assembly.type_count(), 2);
        assert!(assembly.find_type("Foo", "Bar").is_some());
        assert!(assembly.find_type("", "Nope").is_none());
        let names: Vec<_> = assembly.types().collect();
        assert_eq!(
            names,
            [
                TypeName {
                    namespace: "",
                    name: "<Module>"
                },
                TypeName {
                    namespace: "Foo",
                    name: "Bar"
                },
            ]
        );
    }

    /// A metadata root holding only `tables`, each `(table, claimed rows, row bytes)` in ascending
    /// table order, beside a `#Blob` heap of `blobs` and an empty `#Strings`.
    ///
    /// A table's bytes may hold fewer rows than it claims, as a truncated file's do -- but only the
    /// last table's, since every table starts where the rows its predecessors CLAIM would end.
    fn metadata_with_tables(tables: &[(u8, u32, Vec<u8>)], blobs: &[u8]) -> Vec<u8> {
        let strings = [0u8, 0, 0, 0];
        let mut stream = Vec::new();
        stream.extend_from_slice(&0u32.to_le_bytes());
        stream.extend_from_slice(&[2, 0, 0, 0]);
        let valid = tables.iter().fold(0u64, |valid, (table, _, _)| valid | (1u64 << table));
        stream.extend_from_slice(&valid.to_le_bytes());
        stream.extend_from_slice(&0u64.to_le_bytes());
        for (_, claimed, _) in tables {
            stream.extend_from_slice(&claimed.to_le_bytes());
        }
        for (_, _, rows) in tables {
            stream.extend_from_slice(rows);
        }
        let headers_len = 24 + (8 + 12) + (8 + 8) + (8 + 4);
        let blob_offset = headers_len + strings.len();
        let tables_offset = blob_offset + blobs.len();
        let mut root = Vec::new();
        root.extend_from_slice(&METADATA_SIGNATURE.to_le_bytes());
        root.extend_from_slice(&[1, 0, 1, 0]);
        root.extend_from_slice(&0u32.to_le_bytes());
        root.extend_from_slice(&4u32.to_le_bytes());
        root.extend_from_slice(b"v1\0\0");
        root.extend_from_slice(&0u16.to_le_bytes());
        root.extend_from_slice(&3u16.to_le_bytes());
        root.extend_from_slice(&(headers_len as u32).to_le_bytes());
        root.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        root.extend_from_slice(b"#Strings\0\0\0\0");
        root.extend_from_slice(&(blob_offset as u32).to_le_bytes());
        root.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
        root.extend_from_slice(b"#Blob\0\0\0");
        root.extend_from_slice(&(tables_offset as u32).to_le_bytes());
        root.extend_from_slice(&(stream.len() as u32).to_le_bytes());
        root.extend_from_slice(b"#~\0\0");
        assert_eq!(root.len(), headers_len);
        root.extend_from_slice(&strings);
        root.extend_from_slice(blobs);
        root.extend_from_slice(&stream);
        root
    }

    /// TypeDef rows whose `MethodList` columns are `method_lists`, over a MethodDef table that
    /// claims `claimed` rows and holds `present` of them.
    pub(super) fn methods_owned_by(method_lists: &[u16], claimed: u32, present: u32) -> Vec<u8> {
        let mut types = Vec::new();
        for list in method_lists {
            types.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
            types.extend_from_slice(&list.to_le_bytes());
        }
        let methods = alloc::vec![0u8; 14 * present as usize];
        metadata_with_tables(
            &[
                (table::TYPE_DEF, method_lists.len() as u32, types),
                (table::METHOD_DEF, claimed, methods),
            ],
            &[0],
        )
    }

    #[test]
    fn the_method_owner_index_answers_as_the_walk_for_every_row() {
        let cases: [(&[u16], u32, u32); 5] = [
            (&[1, 1, 3, 3, 6], 7, 7),
            (&[1, 4, 2, 6], 7, 7),
            (&[0, 9, 3], 5, 5),
            (&[1, 3, 5], 10, 4),
            (&[], 3, 3),
        ];
        for (method_lists, claimed, present) in cases {
            let root = methods_owned_by(method_lists, claimed, present);
            let assembly =
                Assembly::from_image(MetadataImage::parse_metadata_root(&root).unwrap()).unwrap();
            assert_eq!(readable_rows(&assembly.tables, table::METHOD_DEF), present);
            let owners = MethodOwners::new(assembly);
            for method_index in 0..=claimed + 2 {
                assert_eq!(
                    owners.owner(method_index).map(|owner| owner.token()),
                    assembly.method_owner(method_index).map(|owner| owner.token()),
                    "lists {method_lists:?}, {claimed} rows claimed and {present} present: row \
                     {method_index}"
                );
            }
        }
    }

    #[test]
    fn the_constant_index_answers_as_the_scan_for_every_parent() {
        let blobs = [0, 4, 42, 0, 0, 0, 4, 7, 0, 0, 0, 4, 0, 0, 0, 0, 1, 0xFF];
        let field = |row: u16| row << 2;
        let param = |row: u16| (row << 2) | 1;
        let property = |row: u16| (row << 2) | 2;
        let rows: [(u8, u16, u16); 8] = [
            (element::I4, field(1), 1),
            (element::I4, field(1), 6),
            (element::CLASS, param(2), 11),
            (0x99, field(3), 1),
            (element::I4, field(3), 6),
            (element::I4, property(1), 16),
            (element::I4, field(4), 1),
            (element::I4, param(5), 6),
        ];
        let mut bytes = Vec::new();
        for (element_type, parent, value) in &rows[..6] {
            bytes.extend_from_slice(&[*element_type, 0]);
            bytes.extend_from_slice(&parent.to_le_bytes());
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let root = metadata_with_tables(&[(table::CONSTANT, rows.len() as u32, bytes)], &blobs);
        let assembly =
            Assembly::from_image(MetadataImage::parse_metadata_root(&root).unwrap()).unwrap();
        let constants = assembly.constants();
        for parent_table in [table::FIELD, table::PARAM, table::PROPERTY] {
            for row in 0..=6 {
                let parent = Token::new(parent_table, row);
                assert_eq!(
                    constants.get(&parent).cloned(),
                    assembly.constant(parent),
                    "{parent:?}"
                );
            }
        }
        assert_eq!(
            constants.get(&Token::new(table::FIELD, 1)),
            Some(&ConstantValue::I4(42))
        );
        assert_eq!(
            constants.get(&Token::new(table::PARAM, 2)),
            Some(&ConstantValue::Null)
        );
        assert_eq!(constants.len(), 2, "{constants:?}");
    }
}

