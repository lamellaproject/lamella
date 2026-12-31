//! A minimal, interim module: the methods the interpreter runs and calls between,
//! the intrinsics they reach, and the strings `ldstr` loads.

use crate::interp::Vm;
use crate::object::{PrimKind, Refused};
use crate::trap::Trap;
use crate::value::Value;
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
#[cfg(all(not(feature = "code-preload"), not(feature = "code-in-place")))]
use core::cell::OnceCell;
use lamella_cil::{EhClause, Instruction, MethodBodyImage};
#[cfg(feature = "code-in-place")]
use lamella_cil::{read_body_layout, write_method_body};
#[cfg(not(feature = "code-in-place"))]
use lamella_cil::read_method_body;
use lamella_token::Token;

use crate::intrinsic_registry::MemberLookups;

#[cfg(all(feature = "code-preload", feature = "code-in-place"))]
compile_error!(
    "code_loading picks ONE representation: enable at most one of `code-preload` and `code-in-place`"
);

/// An index identifying a [`Method`] within a [`Module`].
pub type MethodId = u32;

/// An index identifying a declared reference type within a [`Module`].
pub type TypeId = u32;

/// Which members' values the code that the trim keeps can have reflection make a box of: what a field holds, and what
/// an invoked method returns.
#[cfg(feature = "code-in-place")]
#[derive(Clone, Copy, Default)]
struct BoxedByReflection {
    fields: bool,
    results: bool,
}

/// A type whose instances this runtime represents STRUCTURALLY -- a heap string, an array -- so
/// they are not field-carrying instances, carry no per-object type id, and can only name their
/// runtime type from a fact a loader recorded on the [`Module`].
///
/// **ONE MECHANISM WITH SEVERAL POSITIONS, RATHER THAN A FIELD AND AN ARM PER POSITION, AND THAT
/// IS THE WHOLE POINT OF IT.** `System.String` was given its own field and its own arm first. When
/// the array receiver needed the same fact, a second field beside it would have been this crate's
/// third instance of a rule with several implementations gaining a new case in none of them -- the
/// boxed tag, the runtime-raised exception and the string each grew an arm separately, and the
/// array and the delegate got neither. Every position is recovered through
/// [`Module::intrinsic_type_id`], and a NEW position is a variant here, which the matches below
/// then require an answer for instead of silently taking a `None`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IntrinsicType {
    /// `System.String`. A heap string is not a field-carrying instance, so a `callvirt` on one
    /// dispatches through this type's vtable -- which is how String's own `Equals` / `GetHashCode`
    /// / `ToString` overrides are reached.
    String,
    /// `System.Array`: the base every vector and every rectangular array derives from, which is
    /// what an interface member dispatched on an ARRAY receiver resolves against --
    /// `((IEnumerable)someArray).GetEnumerator()`, where the interface is the receiver's static
    /// type so the call is a real `callvirt`. (`foreach` never reaches this: csc calls
    /// `Array::GetEnumerator` directly and dispatches through no interface at all.)
    Array,
    /// `System.RuntimeType`: the class of the runtime's own `System.Type` values, as .NET does.
    /// A Type value is the token of the type it stands for, so a call to one of Type's abstract or
    /// virtual members dispatches through this type's vtable, which holds the runtime's bodies, and
    /// `typeof(int).GetType()` answers it.
    RuntimeType,
    /// `System.Exception`: what an exception the runtime raises by itself dispatches as. Such an
    /// exception has no fields, and the class library's Exception is written to answer for one that has
    /// none: its message, its inner exception and its text come from what the runtime recorded. The
    /// exception's own class is recorded beside it, for `GetType()` and `catch`.
    Exception,
}

impl IntrinsicType {
    /// Every position. A caller that must consider all of them iterates this rather than listing
    /// the variants itself, so adding one reaches that caller.
    pub const ALL: [IntrinsicType; 4] = [
        IntrinsicType::String,
        IntrinsicType::Array,
        IntrinsicType::RuntimeType,
        IntrinsicType::Exception,
    ];

    /// The stable key this position is recorded under inside a baked image.
    ///
    #[must_use]
    pub const fn key(self) -> u64 {
        match self {
            IntrinsicType::String => 0,
            IntrinsicType::Array => 1,
            IntrinsicType::RuntimeType => 2,
            IntrinsicType::Exception => 3,
        }
    }

    /// The corlib type this position names, as `(namespace, name)`.
    ///
    #[must_use]
    pub const fn qualified_name(self) -> (&'static str, &'static str) {
        match self {
            IntrinsicType::String => ("System", "String"),
            IntrinsicType::Array => ("System", "Array"),
            IntrinsicType::RuntimeType => ("System", "RuntimeType"),
            IntrinsicType::Exception => ("System", "Exception"),
        }
    }

    /// The position a corlib type name denotes, if it is one.
    #[must_use]
    pub fn from_qualified_name(namespace: &str, name: &str) -> Option<IntrinsicType> {
        IntrinsicType::ALL
            .into_iter()
            .find(|which| which.qualified_name() == (namespace, name))
    }

    /// Whether the recorded id is the object's EXACT runtime type, so `GetType()` may answer it
    /// -- not merely a base type good enough to DISPATCH through.
    ///
    /// Arrays dispatch through `System.Array`. Their exact type comes from the allocation.
    #[must_use]
    pub const fn is_exact(self) -> bool {
        match self {
            IntrinsicType::String => true,
            IntrinsicType::Array => false,
            IntrinsicType::RuntimeType => true,
            IntrinsicType::Exception => false,
        }
    }
}

/// A custom-attribute argument value, decoded from the attribute's value blob at load and
/// materialized into a runtime [`Value`] when the attribute is instantiated (`GetCustomAttributes`).
/// The blob is decoded with no heap, so a string keeps its UTF-16 units and a `typeof(X)` argument
/// its already-resolved type handle until the intrinsic (which has the [`Vm`]) turns them into a
/// heap string / a `Type` handle [`Value`].
#[derive(Clone, Debug, PartialEq)]
pub enum AttrValue {
    /// A signed integer, widened to `i64` (a `bool`/`char`/`sbyte`/.../`int`/`long`, or an enum's
    /// underlying value). The `wide` flag distinguishes a 64-bit-backed value (boxed as `int64`).
    Int {
        /// The integer value, sign-extended from its source width.
        value: i64,
        /// Whether the source type is 64-bit (`long`/`ulong`), so it materializes as `Int64`.
        wide: bool,
    },
    /// A single-precision float.
    R4(f32),
    /// A double-precision float.
    R8(f64),
    /// A `string`, as UTF-16 code units.
    Str(Box<[u16]>),
    /// A `System.Type` (`typeof(X)`): the resolved asm-folded type handle, or `0` if unresolved.
    Type(u64),
    /// A scalar passed to an object parameter, with the type of its box.
    Boxed(CastElem, Box<AttrValue>),
    /// A single-dimension array argument (`new int[]{...}`): its element type and the decoded
    /// elements in order. A NULL array decodes as [`AttrValue::Null`], never as an empty `Array`.
    Array {
        /// The element type the array is created at (ECMA-335 6th ed II.23.3 gives it), as .NET
        /// creates it: a primitive, `string` or
        /// `object` by its own shape, a `System.Type` or an enum by its handle ([`CastElem::Named`]);
        /// [`CastElem::Lenient`] where the loader named none, which leaves the array untyped.
        element: CastElem,
        /// The elements, in order.
        elements: Box<[AttrValue]>,
    },
    /// A null reference (a null `string` / `Type` / `object` argument).
    Null,
}

impl AttrValue {
    /// The string that a custom attribute's blob has as `bytes`: UTF-8 (ECMA-335 6th ed II.23.3, SerString), in which half of a
    /// surrogate pair, which a C# string can hold alone, has the three bytes of its number.
    #[must_use]
    pub fn string_of(bytes: &[u8]) -> AttrValue {
        let mut units: Vec<u16> = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while let Some((code, width)) = lamella_wtf8::next_code_point(bytes, at) {
            match char::from_u32(code) {
                Some(character) => units.extend_from_slice(character.encode_utf16(&mut [0; 2])),
                None => units.push(u16::try_from(code).unwrap_or(0xFFFD)),
            }
            at += width;
        }
        AttrValue::Str(units.into_boxed_slice())
    }
}

/// One custom attribute applied to a target, decoded and resolved at load: the constructor to
/// run, its positional arguments, and the named arguments to apply after. The interpreter
/// instantiates it by allocating the attribute type, running `ctor` with `positional`, then
/// applying each `named` argument in turn ([`crate::intrinsics`]). Only attribute types with an
/// instantiable [`MethodId`] ctor are recorded.
#[derive(Clone, Debug)]
pub struct LoadedAttribute {
    /// The attribute's constructor.
    pub ctor: MethodId,
    /// The [`TypeId`] of the attribute, for allocating its instance.
    pub type_id: TypeId,
    /// The positional (constructor) argument values, in declaration order.
    pub positional: Vec<AttrValue>,
    /// The named arguments, in the order the attribute's blob lists them (ECMA-335 6th ed II.23.3),
    /// applied after the ctor one at a time in that order (ECMA-334 2nd ed 24.3.2: each named
    /// argument, in order, sets its field or property of the constructed instance), as .NET
    /// applies them: a property setter that writes a field sees a later named argument of that field
    /// replace its value.
    pub named: Vec<(NamedMember, AttrValue)>,
}

/// The little-endian words of a record, read one after another.
#[derive(Clone, Copy)]
pub(crate) struct Words<'m>(&'m [u8]);

impl Words<'_> {
    /// The next word; `None` behind the last one.
    pub(crate) fn word(&mut self) -> Option<u32> {
        let (word, rest) = self.0.split_first_chunk()?;
        self.0 = rest;
        Some(u32::from_le_bytes(*word))
    }

    /// The next two words, the low one first.
    pub(crate) fn long(&mut self) -> Option<u64> {
        Some(u64::from(self.word()?) | (u64::from(self.word()?) << 32))
    }
}

/// How a value begins in an attribute's record: its kind in the low byte, and above it the number of a string's UTF-16
/// units or of an array's elements.
pub(crate) mod attribute_value {
    /// A null reference. Nothing follows.
    pub(crate) const NULL: u32 = 0;
    /// A number of 32 bits or fewer. One word follows.
    pub(crate) const INT: u32 = 1;
    /// A number of 64 bits. Two words follow.
    pub(crate) const LONG: u32 = 2;
    /// A `float`'s bits. One word follows.
    pub(crate) const SINGLE: u32 = 3;
    /// A `double`'s bits. Two words follow.
    pub(crate) const DOUBLE: u32 = 4;
    /// A string. Its units follow, two in a word.
    pub(crate) const TEXT: u32 = 5;
    /// A type. The two words of its handle follow.
    pub(crate) const TYPE: u32 = 6;
    /// A value in a box. The two words of the declared type follow, then the value.
    pub(crate) const BOXED: u32 = 7;
    /// An array. The two words of its element type follow, then the elements.
    pub(crate) const ARRAY: u32 = 8;
}

/// One custom attribute, as the record of its target has it. The loader wrote it ([`LoadedAttribute::write`]).
#[derive(Clone, Copy)]
pub(crate) struct AttributeRecord<'m> {
    /// The attribute's constructor.
    pub(crate) ctor: MethodId,
    /// The attribute's class.
    pub(crate) type_id: TypeId,
    /// The number of positional arguments, those arguments, and then each named argument: a word that says which member
    /// it assigns, twice a field's slot or twice a setter's number and one more, and its value.
    pub(crate) arguments: Words<'m>,
}

impl AttrValue {
    /// Appends this value to a record ([`attribute_value`]). A number in an array is written with 64 bits where a signed
    /// one of 32 does not hold it, because the array's element type decides there what the number is.
    fn write(&self, in_array: bool, out: &mut Vec<u8>) {
        use attribute_value::{ARRAY, BOXED, DOUBLE, INT, LONG, NULL, SINGLE, TEXT, TYPE};
        let mut words = |words: &[u32]| words.iter().for_each(|word| out.extend_from_slice(&word.to_le_bytes()));
        let halves = |long: u64| [long as u32, (long >> 32) as u32];
        let typed = |element: &CastElem| element.frozen_record().unwrap_or((CAST_LEAF_LENIENT << 8, 0));
        match self {
            AttrValue::Null | AttrValue::Type(0) => words(&[NULL]),
            AttrValue::Int { value, wide } if *wide || (in_array && i32::try_from(*value).is_err()) => {
                words(&[LONG]);
                words(&halves(*value as u64));
            }
            AttrValue::Int { value, .. } => words(&[INT, *value as u32]),
            AttrValue::R4(value) => words(&[SINGLE, value.to_bits()]),
            AttrValue::R8(value) => {
                words(&[DOUBLE]);
                words(&halves(value.to_bits()));
            }
            AttrValue::Str(units) => {
                words(&[TEXT | (units.len() as u32) << 8]);
                for pair in units.chunks(2) {
                    words(&[pair.iter().rev().fold(0, |word, unit| word << 16 | u32::from(*unit))]);
                }
            }
            AttrValue::Type(handle) => {
                words(&[TYPE]);
                words(&halves(*handle));
            }
            AttrValue::Boxed(declared, value) => {
                let (shape, token) = typed(declared);
                words(&[BOXED, shape, token]);
                value.write(false, out);
            }
            AttrValue::Array { element, elements } => {
                let (shape, token) = typed(element);
                words(&[ARRAY | (elements.len() as u32) << 8, shape, token]);
                for value in elements {
                    value.write(true, out);
                }
            }
        }
    }
}

#[cfg(test)]
impl AttrValue {
    /// The words that a record has for this value.
    pub(crate) fn recorded<'m>(&self, out: &'m mut Vec<u8>) -> Words<'m> {
        self.write(false, out);
        Words(out)
    }
}

impl LoadedAttribute {
    /// Appends this attribute to its target's record: the bytes of the attribute itself, its constructor, its class, and
    /// its arguments ([`AttributeRecord::arguments`]).
    fn write(&self, out: &mut Vec<u8>) {
        let start = out.len();
        let word = |word: u32, out: &mut Vec<u8>| out.extend_from_slice(&word.to_le_bytes());
        for each in [0, self.ctor, self.type_id, self.positional.len() as u32] {
            word(each, out);
        }
        self.positional.iter().for_each(|value| value.write(false, out));
        for (member, value) in &self.named {
            word(match *member {
                NamedMember::Field(slot) => slot << 1,
                NamedMember::Property(setter) => setter << 1 | 1,
            }, out);
            value.write(false, out);
        }
        let length = (out.len() - start - 4) as u32;
        out[start..start + 4].copy_from_slice(&length.to_le_bytes());
    }
}

/// The attributes of a target's record, in the order the program lists them.
fn attributes_in(record: &[u8]) -> impl Iterator<Item = AttributeRecord<'_>> {
    let mut rest = Words(record);
    core::iter::from_fn(move || {
        let length = rest.word()? as usize;
        let (own, behind) = rest.0.split_at_checked(length)?;
        rest = Words(behind);
        let mut own = Words(own);
        Some(AttributeRecord { ctor: own.word()?, type_id: own.word()?, arguments: own })
    })
}

// The blob table holds more than the initial bytes of fields. Each of these bits stands in no handle, and marks a key
// for what is recorded of the handle beside it. A runtime that does not know a bit never asks for its keys.
/// The custom attributes applied to a type, a member, a parameter, an assembly or a module
/// ([`LoadedAttribute::write`]).
const ATTRIBUTES_OF: u64 = 1 << 62;
/// What the `[AttributeUsage]` of an attribute class says: a byte for whether its attributes are inherited, then one
/// for whether a target may have several.
const USAGE_OF: u64 = 1 << 61;
/// The dispatch signature of an abstract method, its interned number in four bytes.
const ABSTRACT_SIGNATURE_OF: u64 = 1 << 60;

/// The member one named argument of a custom attribute assigns (ECMA-335 6th ed II.23.3: a FIELD
/// or a PROPERTY of the attribute class).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedMember {
    /// An instance field, by its slot: the value is stored into it.
    Field(u32),
    /// A property, by its setter: the setter is INVOKED with the value (ECMA-334 2nd ed 24.3.2 sets
    /// the property), so an explicit property's hand-written setter runs (not just an
    /// auto-property's backing field).
    Property(MethodId),
}

/// The exact CTS primitive a cast-test token names -- unlike [`PrimKind`] (which folds
/// signed/unsigned and `bool`/`byte`, `char`/`ushort` onto shared storage widths), this keeps
/// the full identity, because `unbox.any` and array-element compatibility (I.8.7.1) both
/// distinguish them: unboxing an `int` box as `uint` throws InvalidCastException, and a
/// `bool[]` is not castable to `byte[]` even though both pack 1-byte elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CastPrim {
    /// `bool`.
    Bool = 1,
    /// `char`.
    Char = 2,
    /// `sbyte`.
    I1 = 3,
    /// `byte`.
    U1 = 4,
    /// `short`.
    I2 = 5,
    /// `ushort`.
    U2 = 6,
    /// `int`.
    I4 = 7,
    /// `uint`.
    U4 = 8,
    /// `long`.
    I8 = 9,
    /// `ulong`.
    U8 = 10,
    /// `float`.
    F4 = 11,
    /// `double`.
    F8 = 12,
    /// `native int`.
    I = 13,
    /// `native uint`.
    U = 14,
}

impl CastPrim {
    /// The byte width of an INTEGER primitive (array-element compatibility treats same-width
    /// signed/unsigned integers as interchangeable), or `None` for `bool`/`char`/floats --
    /// which match only themselves.
    #[must_use]
    pub fn integer_width(self) -> Option<u8> {
        match self {
            CastPrim::I1 | CastPrim::U1 => Some(1),
            CastPrim::I2 | CastPrim::U2 => Some(2),
            CastPrim::I4 | CastPrim::U4 => Some(4),
            CastPrim::I8 | CastPrim::U8 => Some(8),
            CastPrim::I | CastPrim::U => Some(4),
            CastPrim::Bool | CastPrim::Char | CastPrim::F4 | CastPrim::F8 => None,
        }
    }

    /// The packed element kind that stores this primitive (a `bool` as a `byte`, a `char` as a
    /// `ushort`, either signedness of an integer as its width), or `None` for a native int, whose
    /// width is the target's.
    #[must_use]
    pub fn prim_kind(self) -> Option<PrimKind> {
        Some(match self {
            CastPrim::I1 => PrimKind::I1,
            CastPrim::Bool | CastPrim::U1 => PrimKind::U1,
            CastPrim::I2 => PrimKind::I2,
            CastPrim::Char | CastPrim::U2 => PrimKind::U2,
            CastPrim::I4 | CastPrim::U4 => PrimKind::I4,
            CastPrim::I8 | CastPrim::U8 => PrimKind::I8,
            CastPrim::F4 => PrimKind::F4,
            CastPrim::F8 => PrimKind::F8,
            CastPrim::I | CastPrim::U => return None,
        })
    }

    /// The stable frozen-image code (the enum discriminant).
    #[must_use]
    pub fn code(self) -> u8 {
        self as u8
    }

    /// The primitive for a frozen-image code, `None` for an unknown one (a future image on an older
    /// runtime, whose shape is then matched leniently rather than misread).
    #[must_use]
    pub fn from_code(code: u8) -> Option<CastPrim> {
        Some(match code {
            1 => CastPrim::Bool,
            2 => CastPrim::Char,
            3 => CastPrim::I1,
            4 => CastPrim::U1,
            5 => CastPrim::I2,
            6 => CastPrim::U2,
            7 => CastPrim::I4,
            8 => CastPrim::U4,
            9 => CastPrim::I8,
            10 => CastPrim::U8,
            11 => CastPrim::F4,
            12 => CastPrim::F8,
            13 => CastPrim::I,
            14 => CastPrim::U,
            _ => return None,
        })
    }
}

/// The leaf kinds of a frozen [`CastElem`] record, in bits 8-15 of its shape word. Stable codes: an
/// image stores them.
const CAST_LEAF_PRIM: u32 = 1;
const CAST_LEAF_STRING: u32 = 2;
const CAST_LEAF_OBJECT: u32 = 3;
const CAST_LEAF_NAMED: u32 = 4;
const CAST_LEAF_LENIENT: u32 = 5;
const CAST_LEAF_GENERIC_VALUE_TYPE: u32 = 6;
/// [`CastElem::VectorInterface`]: its element's shape rides in the rest of the record -- the depth
/// byte, the element's own leaf kind in bits 16-23 and its payload in bits 24-31 -- and an older
/// runtime, which knows no kind 7, reads the whole record as none.
const CAST_LEAF_VECTOR_INTERFACE: u32 = 7;
/// [`CastElem::Named`] for a type every array is an instance of -- `System.Array`, or one of the
/// interfaces it implements -- which [`Module::cast_names_array_base`] reports. Every other reader
/// decodes it as plain `Named`; an older runtime, which knows no kind 8, reads the record as none
/// and matches it leniently.
const CAST_LEAF_NAMED_ARRAY_BASE: u32 = 8;
/// An arena-backed shape: `token` is the offset of a wrapper count, a compact leaf record, then
/// `(kind, rank)` word pairs from outermost to innermost. Kinds 0, 1 and 2 denote a vector,
/// rectangular array and vector interface respectively; kind 3 denotes a pointer.
/// Older readers treat kind 9 as unknown.
const CAST_SHAPE_SEQUENCE: u32 = 9;
/// The `void` leaf of an unmanaged pointer signature.
const CAST_LEAF_VOID: u32 = 10;

impl CastElem {
    /// This shape as a frozen-image record `(shape, token)`: the shape word packs the array depth
    /// (bits 0-7), the leaf's kind (bits 8-15) and the leaf's payload (bits 16-23: a primitive's
    /// code, or a named type's assembly), and `token` is a named type's token. Shapes that do not
    /// fit this compact record use [`Self::write_frozen_record`]'s arena-backed representation.
    #[must_use]
    fn frozen_record(&self) -> Option<(u32, u32)> {
        if let CastElem::VectorInterface(element) = self {
            let (inner, token) = element.frozen_record()?;
            let kind = (inner >> 8) & 0xFF;
            if kind == CAST_LEAF_VECTOR_INTERFACE {
                return None;
            }
            let shape = (inner & 0xFF) | (CAST_LEAF_VECTOR_INTERFACE << 8) | (kind << 16);
            return Some((shape | (((inner >> 16) & 0xFF) << 24), token));
        }
        let mut depth = 0u32;
        let mut leaf = self;
        while let CastElem::Array(inner) = leaf {
            depth += 1;
            leaf = inner;
        }
        if depth > 0xFF {
            return None;
        }
        let (kind, payload, token) = match leaf {
            CastElem::Prim(prim) => (CAST_LEAF_PRIM, u32::from(prim.code()), 0),
            CastElem::String => (CAST_LEAF_STRING, 0, 0),
            CastElem::Object => (CAST_LEAF_OBJECT, 0, 0),
            CastElem::Void => (CAST_LEAF_VOID, 0, 0),
            CastElem::Named(handle) => (CAST_LEAF_NAMED, (*handle >> 32) as u32 & 0xFF, *handle as u32),
            CastElem::Lenient => (CAST_LEAF_LENIENT, 0, 0),
            CastElem::GenericValueType => (CAST_LEAF_GENERIC_VALUE_TYPE, 0, 0),
            CastElem::Array(_) | CastElem::MdArray { .. } | CastElem::VectorInterface(_)
            | CastElem::Pointer(_) => return None,
        };
        Some((depth | (kind << 8) | (payload << 16), token))
    }

    /// The shape a [`Self::frozen_record`] record stores, or `None` for a leaf kind or primitive
    /// code this runtime does not know -- a later image's, which is then matched leniently.
    #[must_use]
    pub(crate) fn from_frozen_record(shape: u32, token: u32) -> Option<CastElem> {
        if (shape >> 8) & 0xFF == CAST_LEAF_VECTOR_INTERFACE {
            let inner = (shape & 0xFF) | (((shape >> 16) & 0xFF) << 8) | (((shape >> 24) & 0xFF) << 16);
            if (inner >> 8) & 0xFF == CAST_LEAF_VECTOR_INTERFACE {
                return None;
            }
            return Some(CastElem::VectorInterface(Box::new(Self::from_frozen_record(inner, token)?)));
        }
        let payload = (shape >> 16) & 0xFF;
        let mut elem = match (shape >> 8) & 0xFF {
            CAST_LEAF_PRIM => CastElem::Prim(CastPrim::from_code(payload as u8)?),
            CAST_LEAF_STRING => CastElem::String,
            CAST_LEAF_OBJECT => CastElem::Object,
            CAST_LEAF_VOID => CastElem::Void,
            CAST_LEAF_NAMED | CAST_LEAF_NAMED_ARRAY_BASE => {
                CastElem::Named((u64::from(payload) << 32) | u64::from(token))
            }
            CAST_LEAF_LENIENT => CastElem::Lenient,
            CAST_LEAF_GENERIC_VALUE_TYPE => CastElem::GenericValueType,
            _ => return None,
        };
        for _ in 0..(shape & 0xFF) {
            elem = CastElem::Array(Box::new(elem));
        }
        Some(elem)
    }

    fn write_frozen_record(&self, arena: &mut TableArena) -> Option<(u32, u32)> {
        if let Some(record) = self.frozen_record() {
            return Some(record);
        }
        let mut wrappers = Vec::new();
        let mut leaf = self;
        loop {
            match leaf {
                CastElem::Array(element) => {
                    wrappers.push((0, 0));
                    leaf = element;
                }
                CastElem::MdArray { element, rank } => {
                    wrappers.push((1, *rank));
                    leaf = element;
                }
                CastElem::VectorInterface(element) => {
                    wrappers.push((2, 0));
                    leaf = element;
                }
                CastElem::Pointer(element) => {
                    wrappers.push((3, 0));
                    leaf = element;
                }
                _ => break,
            }
        }
        let (shape, token) = leaf.frozen_record()?;
        let count = u32::try_from(wrappers.len()).ok()?;
        let offset = u32::try_from(arena.bytes.len()).ok()?;
        arena.push_u32(count);
        arena.push_u32(shape);
        arena.push_u32(token);
        for (kind, rank) in wrappers {
            arena.push_u32(kind);
            arena.push_u32(rank);
        }
        Some((CAST_SHAPE_SEQUENCE << 8, offset))
    }

    fn read_frozen_record(arena: &TableArena, shape: u32, token: u32) -> Option<CastElem> {
        if shape != CAST_SHAPE_SEQUENCE << 8 {
            return Self::from_frozen_record(shape, token);
        }
        let offset = token as usize;
        let count = arena.read_u32(offset)? as usize;
        let end = offset.checked_add(12)?.checked_add(count.checked_mul(8)?)?;
        arena.bytes.get(offset..end)?;
        let leaf_shape = arena.read_u32(offset + 4)?;
        if leaf_shape & 0xFF != 0 || (leaf_shape >> 8) & 0xFF == CAST_LEAF_VECTOR_INTERFACE {
            return None;
        }
        let mut elem = Self::from_frozen_record(leaf_shape, arena.read_u32(offset + 8)?)?;
        for index in (0..count).rev() {
            let at = offset + 12 + index * 8;
            let kind = arena.read_u32(at)?;
            let rank = arena.read_u32(at + 4)?;
            elem = match (kind, rank) {
                (0, 0) => CastElem::Array(Box::new(elem)),
                (1, rank) => CastElem::MdArray { element: Box::new(elem), rank },
                (2, 0) => CastElem::VectorInterface(Box::new(elem)),
                (3, 0) => CastElem::Pointer(Box::new(elem)),
                _ => return None,
            };
        }
        Some(elem)
    }
}

/// What a cast-test token (`castclass` / `isinst` / `unbox.any` operand, a `newarr`
/// element or a rectangular-array constructor) names, in the shape the runtime cast checks compare:
/// the loader classifies each token once (decoding an array `TypeSpec`'s signature blob where
/// needed), and `castclass`
/// on an array or `unbox.any` on a box matches the operand's recorded shape against the
/// target's. A token with no recorded shape is matched leniently (unverified), as is every token
/// of an image baked before the shapes were carried.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CastElem {
    /// An exact CTS primitive.
    Prim(CastPrim),
    /// `System.String`.
    String,
    /// `System.Object`.
    Object,
    /// The `void` type, including the element of `void*`.
    Void,
    /// A named class / value type / interface / enum: its asm-folded token handle.
    Named(u64),
    /// A single-dimensional zero-based array of the element shape.
    Array(Box<CastElem>),
    /// An unmanaged pointer to the exact element type.
    Pointer(Box<CastElem>),
    /// A rectangular array of the element shape and rank, distinct from a vector even at rank 1.
    MdArray {
        /// The array's element type, which can itself be an array.
        element: Box<CastElem>,
        /// The number of dimensions.
        rank: u32,
    },
    /// A shape the checks do not model (byref, a generic
    /// instantiation of a class or an interface): matched leniently.
    Lenient,
    /// An instantiation of a generic VALUE type -- `KeyValuePair<int, string>`, `int?` -- which a
    /// signature marks as one. Its instantiation is not carried, only that it is a value type: an
    /// array of one holds exactly that type, so no primitive, string, object or array element array
    /// is an array of it, and it is none of theirs.
    GenericValueType,
    /// A generic interface every VECTOR implements at its element type (ECMA-335 I.8.9.1) --
    /// `IEnumerable<X>` -- carrying X's shape, so an array is tested against it by its element: an
    /// int[] is an IEnumerable<int>, a string[] an IEnumerable<object> by array covariance, and an
    /// int[] is not an IEnumerable<long>. Only a type test's own target takes this shape; as an
    /// array's element the interface stays [`CastElem::Lenient`].
    VectorInterface(Box<CastElem>),
}

/// Reflection metadata for a type, keyed by its asm-folded handle (the `System.Type` a `typeof`
/// or `GetType` yields). The `System.Type` introspection members (`Namespace`, `FullName`, the
/// `Is*` kind predicates) read it. Recorded at load for every type in each loaded assembly: the
/// names come from metadata, the kind bits are derived from the type's `flags` and base class.
#[derive(Clone, Default)]
pub struct ReflectType {
    /// The type's namespace (`""` for the global namespace; `Type.Namespace` renders that null).
    pub namespace: String,
    /// The type's full name (`namespace.name`, or the bare `name` in the global namespace).
    pub full_name: String,
    /// `Type.IsEnum`: the type extends `System.Enum`.
    pub is_enum: bool,
    /// `Type.IsValueType`: the type extends `System.ValueType` or `System.Enum`.
    pub is_value_type: bool,
    /// `Type.IsInterface`: the type is an interface.
    pub is_interface: bool,
    /// `Type.IsAbstract`: the type is abstract.
    pub is_abstract: bool,
    /// `Type.IsPublic`: the type has public visibility.
    pub is_public: bool,
    /// `Type.BaseType`: the asm-folded handle of the type's base class, or 0 for none (an interface,
    /// or `System.Object` itself).
    pub base_handle: u64,
    /// `Type.IsGenericTypeDefinition`: a type definition that owns a generic parameter row
    /// (ECMA-335 6th ed II.22.20), so `typeof(List<>)`, and a type nested in a generic one, which
    /// owns its enclosing type's parameters.
    pub generic_definition: bool,
    /// A type constructed from a generic type definition (II.23.2.12's GENERICINST): `typeof(List<int>)`.
    /// Generic and no definition, and closed, since every instantiation this interpreter builds is.
    pub constructed_generic: bool,
}

/// One field of a type, for `Type.GetFields` enumeration: the field's asm-folded handle plus the
/// `FieldAttributes` a member lookup and `FieldInfo` read (ECMA-335 6th ed II.23.1.5).
#[derive(Clone, Copy)]
pub struct ReflectField {
    /// The field's asm-folded `Field` token (the `FieldInfo` handle).
    pub handle: u64,
    /// Whether the field is static (`FieldAttributes.Static`).
    pub is_static: bool,
    /// Whether the field is public (`FieldAttributes` access == `Public`).
    pub is_public: bool,
    /// Whether the field is private (`FieldAttributes` access == `Private`), so that reflection on a
    /// derived type does not find it.
    pub is_private: bool,
    /// Whether the field is a constant (`FieldAttributes.Literal`).
    pub is_literal: bool,
}

impl ReflectField {
    /// The record's flags as a frozen module keeps them, beside the handle.
    fn flags(&self) -> u32 {
        u32::from(self.is_static)
            | (u32::from(self.is_public) << 1)
            | (u32::from(self.is_private) << 2)
            | (u32::from(self.is_literal) << 3)
    }

    /// The record [`Self::flags`] wrote for the field `handle`.
    fn from_flags(handle: u64, flags: u32) -> ReflectField {
        ReflectField {
            handle,
            is_static: flags & 1 != 0,
            is_public: flags & 2 != 0,
            is_private: flags & 4 != 0,
            is_literal: flags & 8 != 0,
        }
    }
}

/// One method of a type, for `Type.GetMethods` enumeration: the method's asm-folded handle plus the
/// visibility / static bits `BindingFlags` filters on. Constructors (`.ctor`/`.cctor`) are excluded
/// (they are `GetConstructors`), matching .NET.
#[derive(Clone, Copy)]
pub struct ReflectMethod {
    /// The method's asm-folded `MethodDef` token (the `MethodInfo` handle).
    pub handle: u64,
    /// Whether the method is static (`MethodAttributes.Static`).
    pub is_static: bool,
    /// Whether the method is public (`MethodAttributes` access == `Public`).
    pub is_public: bool,
}

/// One parameter of a method, for `System.Reflection.ParameterInfo` (a `MethodBase.GetParameters`
/// entry): the parameter's asm-folded type handle (its `ParameterType`) and its declared name.
#[derive(Clone, Debug)]
pub struct MethodParam {
    /// The parameter's type as an asm-folded type handle (the `Type` `ParameterType` returns).
    pub type_handle: u64,
    /// The parameter's declared name (empty if the metadata records none).
    pub name: String,
}

/// Where one type's instance fields sit, in bytes, as the loader recorded it
/// ([`Module::type_field_offsets`]), read in place so that a pointer walk over an object's fields
/// allocates nothing.
#[derive(Clone, Copy)]
pub struct FieldOffsets<'m> {
    words: OffsetWords<'m>,
}

/// A recorded offset run, `[end, alignment, offset of slot 0, ...]`: in a frozen module's arena,
/// or still in the builder map.
#[derive(Clone, Copy)]
enum OffsetWords<'m> {
    Arena {
        arena: &'m TableArena,
        offset: usize,
        len: usize,
    },
    Live(&'m [u32]),
}

impl FieldOffsets<'_> {
    fn word(&self, index: usize) -> Option<u32> {
        match self.words {
            OffsetWords::Arena { arena, offset, len } => {
                if index < len {
                    arena.read_u32(offset + index * 4)
                } else {
                    None
                }
            }
            OffsetWords::Live(run) => run.get(index).copied(),
        }
    }

    /// The offset just past the last field: a value type's size.
    #[must_use]
    pub fn end(&self) -> u32 {
        self.word(0).unwrap_or(0)
    }

    /// The type's alignment.
    #[must_use]
    pub fn alignment(&self) -> u32 {
        self.word(1).unwrap_or(1)
    }

    /// How many instance-field slots the record covers.
    #[must_use]
    pub fn slot_count(&self) -> usize {
        let len = match self.words {
            OffsetWords::Arena { len, .. } => len,
            OffsetWords::Live(run) => run.len(),
        };
        len.saturating_sub(2)
    }

    /// The byte offset of slot `slot`, and [`end`](Self::end) for `slot == slot_count()`.
    #[must_use]
    pub fn offset_of(&self, slot: usize) -> Option<u32> {
        match slot.cmp(&self.slot_count()) {
            core::cmp::Ordering::Less => self.word(slot + 2),
            core::cmp::Ordering::Equal => Some(self.end()),
            core::cmp::Ordering::Greater => None,
        }
    }

    /// The slot whose field starts at byte `offset`, and `slot_count()` for [`end`](Self::end).
    /// `None` where no field starts: inside a field, in padding, or outside the fields. Also `None`
    /// where two fields start at the same byte, which only an empty struct's field can cause, so
    /// the answer is never a guess between them.
    #[must_use]
    pub fn slot_at(&self, offset: u32) -> Option<usize> {
        let mut found = None;
        for slot in 0..self.slot_count() {
            if self.word(slot + 2) == Some(offset) {
                if found.is_some() {
                    return None;
                }
                found = Some(slot);
            }
        }
        found.or_else(|| (offset == self.end()).then_some(self.slot_count()))
    }
}

/// The declared storage of an instance field, independent of its evaluation-stack value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldStorage {
    /// A fixed-width primitive, including the signedness of narrow integers.
    Primitive(PrimKind),
    /// A native integer or unmanaged pointer, at the executing target's pointer width.
    Native,
    /// An inline value type whose own field layout describes its bytes.
    ValueType(TypeId),
    /// A managed reference, which cannot be stored in an untracked raw stack buffer.
    Reference,
}

impl FieldStorage {
    fn words(self) -> [u32; 2] {
        match self {
            Self::Primitive(kind) => [1, u32::from(kind.code())],
            Self::Native => [2, 0],
            Self::ValueType(id) => [3, id],
            Self::Reference => [4, 0],
        }
    }

    fn from_words(tag: u32, value: u32) -> Option<Self> {
        Some(match (tag, value) {
            (1, value) => Self::Primitive(PrimKind::from_code(u8::try_from(value).ok()?)?),
            (2, 0) => Self::Native,
            (3, id) => Self::ValueType(id),
            (4, 0) => Self::Reference,
            _ => return None,
        })
    }
}

/// The declared kind of one of a method's argument or local slots, from the method's signature
/// (ECMA-335 6th ed II.23.2.1) or its local variable signature (II.23.2.6): the value a frame zeroes
/// the slot to, the width a floating value stored in it takes, and the bytes an access through its
/// address may reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotKind {
    /// A fixed-width primitive, including the signedness of a narrow integer; an enum is its
    /// underlying integer type (ECMA-335 6th ed II.14.3).
    Primitive(PrimKind),
    /// A native int, a native unsigned int or an unmanaged pointer, as wide as the executing
    /// target's pointer (ECMA-335 6th ed I.12.1.1 and I.12.1.1.1).
    Native,
    /// An object reference.
    Reference,
    /// A managed pointer: a by-reference parameter or local (ECMA-335 6th ed II.23.2.1 and
    /// II.23.2.6), or the `this` of a value type's instance method (II.13.3).
    ByRef,
    /// A value type that is not a primitive or an enum. Where the loader names the type, the module
    /// records it beside the kind ([`Module::method_local_struct_type`]).
    Struct,
    /// A type the loader did not settle: a typed reference, or a generic parameter it had no
    /// argument for.
    Unknown,
}

impl SlotKind {
    /// The byte a method's kinds table holds for this kind: a primitive's [`PrimKind`] code (1 to 8),
    /// 16 to 19 for the others, 0 for [`SlotKind::Unknown`].
    #[must_use]
    pub fn code(self) -> u8 {
        match self {
            Self::Primitive(kind) => kind.code(),
            Self::Native => 16,
            Self::Reference => 17,
            Self::ByRef => 18,
            Self::Struct => 19,
            Self::Unknown => 0,
        }
    }

    /// The kind `code` names; a byte that names none is [`SlotKind::Unknown`].
    #[must_use]
    pub fn from_code(code: u8) -> Self {
        match code {
            16 => Self::Native,
            17 => Self::Reference,
            18 => Self::ByRef,
            19 => Self::Struct,
            other => PrimKind::from_code(other).map_or(Self::Unknown, Self::Primitive),
        }
    }
}

/// Each method's slot kinds as [`SlotKind::code`] bytes in one buffer: a method's run is its
/// argument count and its local count (2 little-endian bytes each), then one code per argument and
/// one per local. A method with no run (an intrinsic, or one whose kinds were not recorded) has none.
#[derive(Clone, Default)]
struct SlotKindTable {
    /// Where each method's run starts in `bytes`, indexed by [`MethodId`]; `u32::MAX` for none.
    starts: Vec<u32>,
    bytes: Vec<u8>,
    /// The value type of each [`SlotKind::Struct`] slot whose type the loader named: the position of
    /// the slot's code in `bytes`, in ascending order, and the type.
    struct_types: Vec<(u32, TypeId)>,
}

impl SlotKindTable {
    fn set(&mut self, method: MethodId, args: &[SlotKind], locals: &[SlotKind]) {
        let (Ok(arg_count), Ok(local_count), Ok(start), Ok(index)) = (
            u16::try_from(args.len()),
            u16::try_from(locals.len()),
            u32::try_from(self.bytes.len()),
            usize::try_from(method),
        ) else {
            return;
        };
        if self.starts.len() <= index {
            self.starts.resize(index + 1, u32::MAX);
        }
        self.starts[index] = start;
        self.bytes.extend_from_slice(&arg_count.to_le_bytes());
        self.bytes.extend_from_slice(&local_count.to_le_bytes());
        self.bytes.extend(args.iter().chain(locals).map(|kind| kind.code()));
    }

    /// Where `method`'s codes start in `bytes`, and its argument count and local count.
    fn run(&self, method: MethodId) -> Option<(usize, usize, usize)> {
        let start = *self.starts.get(usize::try_from(method).ok()?)?;
        let start = usize::try_from(start).ok().filter(|_| start != u32::MAX)?;
        let counts = self.bytes.get(start..start.checked_add(4)?)?;
        let args = usize::from(u16::from_le_bytes([counts[0], counts[1]]));
        let locals = usize::from(u16::from_le_bytes([counts[2], counts[3]]));
        Some((start + 4, args, locals))
    }

    /// `method`'s argument codes and local codes.
    fn get(&self, method: MethodId) -> Option<(&[u8], &[u8])> {
        let (codes, args, locals) = self.run(method)?;
        let codes = self.bytes.get(codes..codes + args + locals)?;
        Some(codes.split_at(args))
    }

    /// The position in `bytes` of the code of `method`'s argument `slot` (`argument`) or local `slot`.
    fn position(&self, method: MethodId, argument: bool, slot: usize) -> Option<u32> {
        let (codes, args, locals) = self.run(method)?;
        let index = if argument { (slot < args).then_some(slot)? } else { (slot < locals).then_some(args + slot)? };
        u32::try_from(codes + index).ok()
    }

    fn set_struct_type(&mut self, method: MethodId, argument: bool, slot: usize, type_id: TypeId) {
        let Some(position) = self.position(method, argument, slot) else {
            return;
        };
        if self.bytes.get(position as usize) != Some(&SlotKind::Struct.code()) {
            return;
        }
        match self.struct_types.binary_search_by_key(&position, |&(at, _)| at) {
            Ok(index) => self.struct_types[index].1 = type_id,
            Err(index) => self.struct_types.insert(index, (position, type_id)),
        }
    }

    fn struct_type(&self, method: MethodId, argument: bool, slot: usize) -> Option<TypeId> {
        let position = self.position(method, argument, slot)?;
        let index = self.struct_types.binary_search_by_key(&position, |&(at, _)| at).ok()?;
        Some(self.struct_types[index].1)
    }
}

/// A declared reference type's runtime shape: the zero value of each instance field
/// (one per declaration-order slot, copied when allocating an instance) and its
/// virtual method table.
#[derive(Clone)]
struct TypeInfo {
    field_defaults: Box<[Value]>,
    /// The virtual method table: slot -> the most-derived implementation for this
    /// type. Empty for a type with no virtual methods.
    vtable: Box<[MethodId]>,
    /// The base type, for subtype checks (`None` for an Object/external base).
    base: Option<TypeId>,
    /// The interfaces this type directly implements, as module [`TypeId`]s (an interface
    /// may be cross-assembly, e.g. a program class implementing `[corlib]System.IComparable`).
    /// `castclass` / `isinst` to an interface succeed when the runtime type -- or any type on
    /// its base chain -- lists the target here. Empty for a type implementing no resolvable
    /// interfaces.
    interfaces: Vec<TypeId>,
    /// This type's virtual / interface-implementing methods (including inherited)
    /// keyed by the interned signature id of "name + parameter types", for interface and
    /// abstract-method dispatch where the static target carries no vtable slot.
    sig_methods: BTreeMap<u32, MethodId>,
    /// The type's NON-virtual instance methods (own + inherited), keyed by the same interned id.
    /// Consulted only when a `callvirt`'s static target is absent because its declaring type is in
    /// no loaded assembly -- e.g. a corlib base type the NETMF-surface corlib omits (modern .NET
    /// declares `ManualResetEvent.Set` on `EventWaitHandle`) -- so the call binds to the runtime
    /// type's own method by signature.
    sig_methods_nonvirtual: BTreeMap<u32, MethodId>,
    /// Whether this type is a value type (a struct / primitive, extending `System.ValueType`
    /// or `System.Enum`). A `callvirt` (or `constrained. callvirt`) that dispatches to a value
    /// type's OWN instance method on a boxed receiver auto-unboxes `this` to a managed pointer
    /// into the box (III.4.2), so the body reads the value through `this` (`ldarg.0; ldind.*`).
    value_type: bool,
}

/// One method's callable form, by value -- identical for a live module (the `methods` Vec)
/// and a baked one (its 24-byte record decoded from the image, the intrinsic from the
/// boot-resolved column), so the interpreter's call sites need no representation knowledge.
#[derive(Clone, Copy)]
pub enum MethodKind {
    /// Managed CIL: push a frame and run it.
    Managed,
    /// A native intrinsic: invoke directly.
    Intrinsic(IntrinsicFn),
}

/// The baked views a booted module reads in place of the `methods` and `types` Vecs: every
/// record stays in the image; the only resident piece is the per-method registry-index column
/// (2 bytes each -- the fn pointers live in the static registry table).
#[cfg(feature = "code-in-place")]
#[derive(Clone)]
struct BakedMethods {
    /// Arena-relative offset of the 24-byte method records.
    table: usize,
    count: usize,
    /// The borrowed image's arena bytes -- the `'static` source the code slices come from.
    arena_static: &'static [u8],
    /// The boot-resolved REGISTRY INDEX per method (`u16::MAX` = managed) -- allocated ONLY
    /// when the image's registry fingerprint differs from this build's. On the fingerprinted
    /// (same-build) flow it stays empty: each intrinsic record's index HINT is read straight
    /// from flash.
    intrinsic_index: Box<[u16]>,
    /// Whether the in-record index hints are valid for this build (fingerprint matched).
    hints_valid: bool,
    /// Arena-relative offset of the per-method assembly-id byte column.
    method_asm: usize,
    /// Arena-relative offset of the 16-byte per-type records (base, flags, defaults ref).
    type_table: usize,
    type_count: usize,
    /// Arena-relative offset of the static-seed value trees, decoded at first static access.
    statics_offset: usize,
    static_count: usize,
}

/// A native (runtime-implemented) method: the intrinsic ABI.
///
/// This is the seam a BCL method crosses to reach Rust -- `System.Console.Write`
/// and friends are intrinsics of this shape. The function receives the runtime
/// context [`Vm`] (heap, console, ...) and the call arguments in declaration
/// order, and returns the method's result (`None` for `void`) or a [`Trap`]. This
/// is a stable, shared seam.
pub type IntrinsicFn = fn(&mut Vm, &Module, &[Value]) -> Result<Option<Value>, Trap>;

/// The raw-CIL input to the loader for one managed method. Owned (`Box<[u8]>`, a copy of the PE
/// bytes) by default; under `flash-image` (XIP) a `&'static [u8]` borrow of the flash-resident PE, so
/// the CIL is never copied into RAM. The lazy `on_use` body keeps it as-is for a first-use decode;
/// `code-preload` decodes it at load and keeps only the image.
#[cfg(not(feature = "flash-image"))]
pub type RawCil = Box<[u8]>;
/// The `flash-image` (XIP) form: WHERE the PE lives, decided PER LOAD rather than per build.
///
/// A deployed image is flash-resident, so its CIL is borrowed and costs no RAM -- the whole point of
/// XIP. A REPL delta, though, arrives over the wire INTO RAM, and a build-wide `&'static` obliged
/// every such load to LEAK its PE simply to manufacture that lifetime. Making residence a property
/// of the value lets both coexist: the flash arm still borrows, and the RAM arm owns its bytes, so
/// they are freed with the module that holds them.
#[cfg(feature = "flash-image")]
#[derive(Clone)]
pub enum RawCil {
    /// A borrow of the flash-resident PE (a deployed image): costs no RAM.
    Flash(&'static [u8]),
    /// A PE that arrived into RAM (a REPL delta): owned, and dropped with its module.
    Ram(Box<[u8]>),
}

#[cfg(feature = "flash-image")]
impl core::ops::Deref for RawCil {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            RawCil::Flash(bytes) => bytes,
            RawCil::Ram(bytes) => bytes,
        }
    }
}

#[cfg(feature = "flash-image")]
impl RawCil {
    /// The `offset .. offset + len` sub-range, KEEPING the value's residence. A flash borrow narrows
    /// to a smaller borrow and still costs no RAM. A RAM value COPIES the range out -- which is the
    /// point: once each method holds its own code bytes, the PE they were cut from (metadata and
    /// all) can be dropped, so a delta costs its code rather than its whole image.
    ///
    /// A range outside the bytes yields an empty borrow, matching how a malformed body degrades
    /// elsewhere -- the first fetch then traps rather than reading something else's code.
    fn sub_range(&self, offset: usize, len: usize) -> RawCil {
        let end = offset.checked_add(len);
        match self {
            RawCil::Flash(bytes) => {
                RawCil::Flash(end.and_then(|end| bytes.get(offset..end)).unwrap_or(&[]))
            }
            RawCil::Ram(bytes) => match end.and_then(|end| bytes.get(offset..end)) {
                Some(range) => RawCil::Ram(range.to_vec().into_boxed_slice()),
                None => RawCil::Flash(&[]),
            },
        }
    }
}

/// A managed method's body storage -- the one place the `code_loading` knob changes representation,
/// chosen at build time so the per-instruction fetch carries no runtime branch and every
/// `Method::Managed` match site stays uniform:
///
/// - default (`on_use`): the raw CIL plus a lazy decode cache -- an uncalled method never decodes,
///   at the cost of a per-call `OnceCell` check.
/// - `code-preload` feature (`preload`): the decoded body held resident -- [`ManagedBody::image`] is
///   a direct field read; all bodies decode once at load.
/// - `code-in-place` feature (`in_place`, XIP): NOTHING decoded is ever resident -- the body is a
///   `&'static` slice of the flash-resident code bytes plus its (byte-offset) exception clauses,
///   and the interpreter decodes one instruction per step straight from flash
///   ([`lamella_cil::decode_at`]), keeping its instruction pointer as a CIL byte offset.
#[derive(Clone)]
pub struct ManagedBody {
    /// The decoded body held resident (the `code-preload` opt-in): a direct per-instruction read.
    #[cfg(feature = "code-preload")]
    image: MethodBodyImage,
    /// The raw CIL, decoded into `decoded` on first use (the `on_use` default). Owned by default; a
    /// `&'static` borrow of the flash PE under `flash-image` (see [`RawCil`]).
    #[cfg(all(not(feature = "code-preload"), not(feature = "code-in-place")))]
    raw_il: RawCil,
    #[cfg(all(not(feature = "code-preload"), not(feature = "code-in-place")))]
    decoded: OnceCell<MethodBodyImage>,
    /// The method's instruction bytes (the `code-in-place` XIP form): header stripped, decoded one
    /// instruction per step. A flash-resident load BORROWS them, so nothing is resident; a RAM load
    /// (a REPL delta) owns a copy of just this method's code range, which is what lets the delta PE
    /// it came from -- metadata included -- be freed as soon as loading is done.
    #[cfg(feature = "code-in-place")]
    code: RawCil,
    /// The method's exception clauses with BYTE-OFFSET regions (the form the file encodes), the
    /// only resident remnant of the body -- empty for the typical unprotected method.
    #[cfg(feature = "code-in-place")]
    handlers: Box<[EhClause]>,
}

impl ManagedBody {
    /// Builds a body from raw CIL bytes (the loader's path): eager decodes now (and drops the raw
    /// bytes); lazy keeps the bytes to decode on first use; in-place keeps only the flash code
    /// slice and the byte-form exception clauses.
    fn from_raw(raw_il: RawCil) -> ManagedBody {
        #[cfg(feature = "code-preload")]
        {
            ManagedBody {
                image: read_method_body(&*raw_il).unwrap_or_else(|_| empty_body()),
            }
        }
        #[cfg(all(not(feature = "code-preload"), not(feature = "code-in-place")))]
        {
            ManagedBody {
                raw_il,
                decoded: OnceCell::new(),
            }
        }
        #[cfg(feature = "code-in-place")]
        {
            match read_body_layout(&raw_il) {
                Ok(layout) => ManagedBody {
                    code: raw_il.sub_range(layout.code_offset, layout.code_len),
                    handlers: layout.handlers.into_boxed_slice(),
                },
                Err(_) => ManagedBody {
                    code: RawCil::Flash(&[]),
                    handlers: Box::new([]),
                },
            }
        }
    }

    /// Builds a body from an already-decoded image (the test / builder path).
    fn from_image(image: MethodBodyImage) -> ManagedBody {
        #[cfg(feature = "code-preload")]
        {
            ManagedBody { image }
        }
        #[cfg(all(not(feature = "code-preload"), not(feature = "code-in-place")))]
        {
            let decoded = OnceCell::new();
            let _ = decoded.set(image);
            #[cfg(not(feature = "flash-image"))]
            let raw_il: RawCil = Vec::new().into_boxed_slice();
            #[cfg(feature = "flash-image")]
            let raw_il: RawCil = RawCil::Flash(&[]);
            ManagedBody { raw_il, decoded }
        }
        #[cfg(feature = "code-in-place")]
        {
            match write_method_body(&image) {
                Ok(bytes) => ManagedBody::from_raw(RawCil::Ram(bytes.into_boxed_slice())),
                Err(_) => ManagedBody {
                    code: RawCil::Flash(&[]),
                    handlers: Box::new([]),
                },
            }
        }
    }

    /// The decoded body. On the default `on_use` it lazily decodes on first call and caches; under
    /// `code-preload` it is a direct field read (no per-call check). Absent under `code-in-place`,
    /// which never materializes a decoded body.
    #[cfg(not(feature = "code-in-place"))]
    fn image(&self) -> &MethodBodyImage {
        #[cfg(feature = "code-preload")]
        {
            &self.image
        }
        #[cfg(not(feature = "code-preload"))]
        {
            self.decoded
                .get_or_init(|| read_method_body(&*self.raw_il).unwrap_or_else(|_| empty_body()))
        }
    }

    /// The instruction bytes the interpreter decodes per step (byte-offset ip). Tied to `&self`
    /// rather than `'static`: the interpreter re-derives this slice from the module on every step,
    /// so it never needed the longer lifetime, and requiring it is what forced a RAM-resident load
    /// to leak.
    #[cfg(feature = "code-in-place")]
    fn code(&self) -> &[u8] {
        &self.code
    }

    /// The instruction bytes when they live as long as the program -- a borrow of a flash-resident
    /// PE -- or `None` for a copy this body owns in RAM.
    #[cfg(feature = "code-in-place")]
    fn static_code(&self) -> Option<&'static [u8]> {
        match &self.code {
            RawCil::Flash(bytes) => Some(bytes),
            RawCil::Ram(_) => None,
        }
    }

    /// The exception clauses, regions in BYTE offsets -- directly comparable to the byte ip.
    #[cfg(feature = "code-in-place")]
    fn eh(&self) -> &[EhClause] {
        &self.handlers
    }

    /// Resident-RAM accounting for [`Module::heap_report`]: `(raw CIL bytes kept, decoded bytes
    /// resident)`. Eager keeps no raw copy and its body is always resident; lazy keeps the raw bytes
    /// and counts the decoded body only once it has decoded; in-place keeps neither -- its only
    /// resident remnant is the byte-form exception-clause table, reported in the first slot.
    fn footprint(&self) -> (usize, usize) {
        #[cfg(feature = "code-preload")]
        {
            (0, decoded_body_size(&self.image))
        }
        #[cfg(all(not(feature = "code-preload"), not(feature = "code-in-place")))]
        {
            #[cfg(not(feature = "flash-image"))]
            let raw_resident = self.raw_il.len();
            #[cfg(feature = "flash-image")]
            let raw_resident = 0;
            (raw_resident, self.decoded.get().map_or(0, decoded_body_size))
        }
        #[cfg(feature = "code-in-place")]
        {
            (self.handlers.len() * core::mem::size_of::<EhClause>(), 0)
        }
    }
}

/// The resident byte size of a decoded body -- its instruction and handler slices (approximate:
/// excludes the occasional `Operand::Switch` jump table).
#[cfg(not(feature = "code-in-place"))]
fn decoded_body_size(body: &MethodBodyImage) -> usize {
    core::mem::size_of_val(body.code.as_ref()) + core::mem::size_of_val(body.handlers.as_ref())
}

/// A callable method: either managed CIL the interpreter executes, or a native
/// intrinsic it invokes directly.
#[derive(Clone)]
pub enum Method {
    /// Managed CIL: the method's [`ManagedBody`] (its representation the `code_loading` level's --
    /// lazy-decoded, preloaded, or in-place from flash) and its argument count.
    Managed {
        /// The method's body storage; see [`ManagedBody`].
        body: ManagedBody,
        /// How many arguments the method takes (a resolved signature replaces this
        /// once `lamella-metadata` is wired in).
        arg_count: u16,
        /// Whether the first of them is `this` ([`Module::mark_takes_this`]).
        takes_this: bool,
        /// Whether a thread's turn goes on until the method has returned ([`Module::mark_uninterrupted`]).
        uninterrupted: bool,
        /// Whether the static constructor of its class ends before it begins ([`Module::mark_initializes_class`]).
        initializes_class: bool,
    },
    /// A native intrinsic implemented in Rust.
    Intrinsic {
        /// The Rust implementation.
        func: IntrinsicFn,
        /// The intrinsic's stable registry id (FNV-1a-32 of the fn's own name), stamped at bind time
        /// so the bake records it WITHOUT a fn-pointer comparison (unreliable on wasm32). See
        /// [`crate::intrinsic_registry::intrinsic_id`].
        id: u32,
        /// How many arguments it takes from the caller's stack.
        arg_count: u16,
        /// Whether the first of them is `this` ([`Module::mark_takes_this`]).
        takes_this: bool,
    },
}

impl Method {
    /// How many arguments this method takes from the caller's evaluation stack.
    #[must_use]
    pub fn arg_count(&self) -> u16 {
        match self {
            Method::Managed { arg_count, .. } | Method::Intrinsic { arg_count, .. } => *arg_count,
        }
    }

    /// Whether the first of this method's arguments is `this`.
    #[must_use]
    pub fn takes_this(&self) -> bool {
        match self {
            Method::Managed { takes_this, .. } | Method::Intrinsic { takes_this, .. } => *takes_this,
        }
    }

    /// Whether a thread's turn goes on until this method has returned. An intrinsic is one instruction, and needs no mark.
    #[must_use]
    pub fn uninterrupted(&self) -> bool {
        matches!(self, Method::Managed { uninterrupted: true, .. })
    }

    /// Whether the static constructor of this method's class ends before the method begins. An intrinsic uses no static
    /// field of its class, and needs no mark.
    #[must_use]
    pub fn initializes_class(&self) -> bool {
        matches!(self, Method::Managed { initializes_class: true, .. })
    }
}

/// An empty method body -- the lazy-decode fallback for the (in practice unreachable) case where a body
/// the loader already decoded once fails to re-decode. Running it traps at once (`FellThroughEnd`)
/// rather than producing wrong results.
#[cfg(not(feature = "code-in-place"))]
fn empty_body() -> MethodBodyImage {
    MethodBodyImage {
        max_stack: 0,
        init_locals: false,
        local_var_sig: None,
        code: Vec::new().into_boxed_slice(),
        handlers: Vec::new().into_boxed_slice(),
    }
}

/// The variable-argument info a vararg `call` site carries beyond the fixed parameters (II.23.2.1):
/// what the interpreter threads to the callee so `arglist` / `System.ArgIterator` can walk the extra
/// arguments. The fixed args are passed like any call; these describe the variadic tail.
#[derive(Clone, Debug)]
pub struct VarargSite {
    /// The total stack arguments the call passes (`this`? + fixed + variable) -- the count to take
    /// off the caller's evaluation stack (vs the callee's defined fixed-parameter count).
    pub total_args: u16,
    /// The callee-frame argument index at which the variable arguments begin (`this`? + fixed count).
    pub vararg_start: u16,
    /// The asm-folded type handle of each variable argument, in order -- so `arglist` builds a
    /// correctly-typed `TypedReference` for each, the same handle `ldtoken` / `refanytype` carry.
    pub var_types: Vec<u64>,
}

/// The marshaling kind of one P/Invoke parameter, derived from the managed signature at
/// load: a SCALAR passes its integer value through unchanged (every integer width and a
/// char/bool ride the one 64-bit argument slot of the host call ABI); an ANSI STRING
/// marshals the managed string to NUL-terminated bytes the callee reads by pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PInvokeParam {
    /// An integer/pointer-width value, passed through as its 64-bit slot.
    Scalar,
    /// A managed `string` marshaled to a NUL-terminated ANSI/UTF-8 byte buffer.
    AnsiString,
}

/// What a P/Invoke returns, mapped back onto the evaluation stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PInvokeReturn {
    /// `void`: nothing is pushed.
    Void,
    /// A 32-bit integer (the host call's 64-bit return truncated).
    Int32,
}

/// A `[DllImport]` target recorded at load from a bodyless PinvokeImpl method's `ImplMap`
/// row (II.22.22): the native library + entry names and the marshaling shape of the
/// signature. A `call` of such a method dispatches through the [`crate::Vm`]'s host seam
/// (a host runner installs one; a device build leaves it unset and the call traps).
#[derive(Clone, Debug)]
pub struct PInvokeTarget {
    /// The native library (`DllImport("kernel32.dll")`).
    pub module: String,
    /// The entry-point symbol within it.
    pub entry: String,
    /// Each parameter's marshaling kind, in order.
    pub params: Vec<PInvokeParam>,
    /// The return mapping.
    pub returns: PInvokeReturn,
}

/// The runtime primitive kind a boxed value must display as. The stack [`Value`](crate::Value)
/// collapses `bool` and `char` into [`Value::Int32`](crate::Value::Int32) (III.1.1.1), so a box
/// alone cannot tell `box bool` `1` (`"True"`) from `box int` `1` (`"1"`), nor `box char` `66`
/// (`"B"`) from the integer `66`. The loader records this from the `box` operand's metadata type
/// name (`System.Boolean` / `System.Char`) -- a name that resolves from the delta's own metadata
/// even when corlib is absent from the runtime, which matters because the incremental REPL never
/// loads corlib into the VM (so a display-time `TypeRef`-to-type resolution is unavailable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxedPrimitive {
    /// `System.Boolean`: displays `"True"` when the underlying value is non-zero, else `"False"`.
    Boolean,
    /// `System.Char`: displays the underlying UTF-16 code unit as its character.
    Char,
}

/// A `const` field's Constant-row value (II.22.9), decoded at load for
/// `FieldInfo.GetRawConstantValue`: the KIND is kept (a `bool` constant materializes as a
/// Boolean-boxed value, not a bare int) so the raw constant round-trips a cast exactly as
/// .NET's does. Lives in the module's LIVE reflection maps (like [`LoadedAttribute`]);
/// the baked tier trims reflection metadata by design, so it is not serialized.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldConstant {
    /// A `bool` constant.
    Bool(bool),
    /// A `char` constant (a UTF-16 code unit).
    Char(u16),
    /// An integer constant, sign-extended; `wide` marks a 64-bit source (`long`/`ulong`).
    Int {
        /// The value, sign-extended from its source width.
        value: i64,
        /// Whether the source type is 64-bit, so it materializes as `Int64`.
        wide: bool,
    },
    /// A `float` constant.
    #[cfg(feature = "float")]
    R4(f32),
    /// A `double` constant.
    #[cfg(feature = "float")]
    R8(f64),
    /// A `string` constant, as UTF-16 code units.
    Str(Box<[u16]>),
    /// A `null` constant (a reference-typed const).
    Null,
}

/// A collection of methods, the call tokens that name them, and the strings
/// `ldstr` loads.
#[derive(Clone, Default)]
pub struct Module {
    methods: Vec<Method>,
    /// Each managed method's argument and local slot kinds, where the loader recorded them.
    slot_kinds: SlotKindTable,
    /// Call-token bindings before [`Module::freeze`] drains them into the arena, and any bound
    /// AFTER the freeze (an incremental REPL delta) -- the loader's scratch and the small mutable
    /// overlay in one. Runtime lookups try the frozen tables first, then here.
    by_token: BTreeMap<u64, MethodId>,
    /// The frozen flat tables (little-endian, explicit widths) every profile reads at runtime --
    /// what the bake step later writes to flash. Grows table by table as the flatten lands.
    arena: TableArena,
    /// The frozen table views over `arena` -- one per flattened builder map.
    frozen: FrozenTables,
    /// The baked method table, when this module BOOTED from an image ([`Module::from_baked`]):
    /// method records read from flash, only the intrinsic column resident. `None` on a live
    /// (loader-built) module, which uses `methods`.
    #[cfg(feature = "code-in-place")]
    baked: Option<BakedMethods>,
    /// Whether a baked module carries the lazy initialization trigger for every type initializer
    /// it lists. Decided once by [`Module::from_baked`]: an image baked before the trigger tables
    /// existed has `.cctor`s and no trigger for them. See
    /// [`Module::initializes_types_on_first_access`].
    #[cfg(feature = "code-in-place")]
    baked_first_access_init: bool,
    /// The signature interner: every distinct "name + parameter types" dispatch key maps to one
    /// stable 1-based `u32` id (0 reserved), so dispatch compares integers and the tables store
    /// ids. `sig_pool` owns the text (indexed by `id - 1`) for the load-time consumers that still
    /// speak strings (cross-assembly vtable seeding); the runtime never reads the text.
    sig_lookup: BTreeMap<String, u32>,
    sig_pool: Vec<String>,
    /// `ldstr` strings as little-endian UTF-16 BYTES -- the same shape the frozen pool
    /// stores, so builder and arena share one representation.
    strings: BTreeMap<u64, Box<[u8]>>,
    /// Declared reference types, indexed by [`TypeId`].
    types: Vec<TypeInfo>,
    /// A method's declaring type (so `newobj` can find the type to instantiate).
    method_type: BTreeMap<MethodId, TypeId>,
    /// An `ldfld`/`stfld` field token mapped to its instance-field slot.
    field_slots: BTreeMap<u64, u32>,
    /// An instance-field token mapped to its declaring type, so a `stfld` through a
    /// managed pointer can size the value-type instance it materializes.
    field_types: BTreeMap<u64, TypeId>,
    /// A `newarr` element-type token mapped to its elements' zero value.
    array_defaults: BTreeMap<u64, Value>,
    /// A `newarr` element-type token mapped to the element type's primitive kind
    /// ([`PrimKind`]: byte width + read/write encoding). Only sized primitive element types
    /// appear; a reference / value-type element array is absent. `newarr` packs an array of a
    /// mapped kind ([`crate::object::ArrayStorage::Packed`]) -- element storage at the true
    /// byte width -- which is also what tells a `byte[]` from an `int[]` for `System.Buffer`.
    array_prim_kinds: BTreeMap<u64, PrimKind>,
    /// A cast-test token (`castclass` / `isinst` / `unbox.any` operand, `newarr` element)
    /// mapped to the [`CastElem`] shape it names -- decoded once at load (including an array
    /// `TypeSpec`'s signature blob), consumed by the `castclass`-on-array and `unbox.any`
    /// type checks. A token with no entry is matched leniently.
    cast_elems: BTreeMap<u64, CastElem>,
    /// The cast-test tokens that name a type every array is an instance of -- `System.Array`, or
    /// one of the interfaces it implements -- marked by name at load, so a cast of an array to a
    /// named type is decided with no corlib to ask. Frozen into each token's [`CastElem`] record as
    /// a leaf kind of its own.
    array_base_names: BTreeSet<u64>,
    /// A virtual method's vtable slot (only virtual methods appear).
    method_slots: BTreeMap<MethodId, u32>,
    /// A static field token mapped to its storage slot in the [`crate::interp::Vm`].
    static_fields: BTreeMap<u64, usize>,
    /// The zero value of each static field, indexed by storage slot.
    static_defaults: Vec<Value>,
    /// The declared storage of each static field the loader recorded, as [`FieldStorage`]'s two words,
    /// indexed by storage slot; a tag of 0 for a slot it did not record.
    static_storage: Vec<[u32; 2]>,
    /// The static constructors (`.cctor`), in declaration order. The bake-time trim keeps each one
    /// as a root, and an image baked before the trigger tables existed runs them in this order
    /// before its entry point.
    static_ctors: Vec<MethodId>,
    /// A type's `.cctor`, for the LAZY trigger (II.10.5.3): the interpreter runs it on the
    /// type's first static-field access / method entry, marking it run in the `Vm`. Frozen into
    /// a trailing table, so a baked image initializes on first access as a loaded module does.
    cctor_types: BTreeMap<TypeId, MethodId>,
    /// A bodyless PinvokeImpl method's `[DllImport]` target, keyed by the method token's
    /// asm-folded handle -- consulted where an unresolvable `call` would otherwise trap.
    /// Runtime-side only (a baked device image has no host FFI).
    pinvoke_targets: BTreeMap<u64, PInvokeTarget>,
    /// The [`TypeId`] owning each contiguous run of static storage slots
    /// (`start, end, type`), so a static-field access can find the type whose cctor it
    /// triggers. Loader-recorded, and frozen into a dense column indexed by slot.
    static_slot_types: Vec<(u32, u32, TypeId)>,
    /// Where each type's instance fields sit, in bytes, for pointer arithmetic on a field's
    /// address: the run `[end, alignment, offset of slot 0, offset of slot 1, ...]`, its slots in
    /// the order [`Module::type_field_defaults`] lists them. Loader-recorded for each type whose
    /// layout it can compute, and frozen into a trailing table. A type without one cannot have
    /// its fields walked by a pointer.
    field_offsets: BTreeMap<TypeId, Box<[u32]>>,
    /// Two storage-descriptor words per field slot, separate from the offset-run format.
    field_storage: BTreeMap<TypeId, Box<[u32]>>,
    /// A `TypeDef` token mapped to its [`TypeId`] (for `castclass` / `isinst`).
    type_tokens: BTreeMap<u64, TypeId>,
    /// The reverse of `type_tokens`: a [`TypeId`] mapped to its declaring type's asm-folded
    /// `TypeDef` token (its `Type` handle), so `Object.GetType()` on a reference instance can
    /// hand back the same handle `typeof` / `Type.Name` use.
    type_handles: BTreeMap<TypeId, u64>,
    /// For each `System.Nullable<T>` instantiation, the asm-folded handle of its UNDERLYING type
    /// `T`, keyed by the instantiation's own [`TypeId`]. Empty for every other type, and for a
    /// module whose program names no nullable at all.
    ///
    /// ECMA-335 4th ed special-cases `System.Nullable<T>` in the instruction set -- `box` (III.4.1)
    /// yields a NULL REFERENCE or a boxed **T** rather than a boxed `Nullable<T>`, `unbox` /
    /// `unbox.any` (III.4.32, III.4.33) recover one FROM a boxed T, and `castclass` / `isinst`
    /// (III.4.3, III.4.6) succeed when the operand is a boxed T. Every one of those arms needs the
    /// same two facts: is this type a nullable, and what is `T`. This answers both at once, and the
    /// `Some` is the "is a nullable" half.
    ///
    nullable_underlying: BTreeMap<TypeId, u64>,
    /// A `callvirt` token mapped to its target's `(signature key, arg count)`, for
    /// dispatching interface / abstract methods whose target has no vtable slot (and
    /// may have no resolvable body).
    call_targets: BTreeMap<u64, (u32, u16)>,
    /// A vararg `call` token mapped to its [`VarargSite`]: the variable-argument info the call
    /// passes beyond the fixed parameters, so the interpreter takes the full stack-argument count
    /// and threads the variable arguments to the callee for `arglist` / `ArgIterator`.
    vararg_sites: BTreeMap<u64, VarargSite>,
    /// Explicit interface implementations (II.22.27 `MethodImpl`): the implementing body
    /// for a `(declaring TypeId, overridden method handle)` pair. The handle is the
    /// asm-folded token of the interface/virtual method named at the `callvirt` site (the
    /// `MethodImpl.MethodDeclaration`). An explicit body (`int IA.Value()`) is private and
    /// named after the interface, so it is reachable only through this map -- a plain
    /// signature match never finds it and cannot tell `IA.Value` from `IB.Value`.
    explicit_overrides: BTreeMap<(TypeId, u64), MethodId>,
    /// Each constructed interface or delegate that stands for another one by variance, with that one (ECMA-335 6th ed II.9.5,
    /// Generics variance). The freeze writes them behind the interfaces of the first.
    variants: BTreeSet<(TypeId, TypeId)>,
    /// `newobj` tokens that construct a delegate (a delegate type's `.ctor`): instead
    /// of running a constructor, the (target, method) on the stack become a delegate.
    delegate_ctors: BTreeSet<u64>,
    /// The DECLARING type of each delegate constructor in `delegate_ctors`, so the delegate a
    /// `newobj` mints can record what it is and answer `GetType()`.
    ///
    delegate_ctor_types: BTreeMap<u64, TypeId>,
    /// A delegate type's `Invoke` token mapped to its parameter count, so `callvirt` on
    /// it calls the delegate's bound method with the bound target.
    delegate_invokes: BTreeMap<u64, u16>,
    /// A value/reference type's `Finalize` method (a destructor), if it declares one --
    /// the finalizer the collector runs when an instance becomes unreachable. Kept
    /// unconditionally (it is tiny); the finalization machinery that consumes it is
    /// behind the `finalizers` feature.
    finalizers: BTreeMap<TypeId, MethodId>,
    /// Each enum type's constants (keyed by its `TypeDef` token): the underlying integer value and the
    /// name, by the value. Several names can have one value, and stand in the order of their declaration.
    enum_constants: BTreeMap<u64, Vec<(i64, String)>>,
    /// Tokens of enum types whose underlying type is 64-bit (long / ulong), so `Enum.Parse`
    /// boxes their values as int64 to match the declared type.
    enum_wide: BTreeSet<u64>,
    /// Tokens of enum types carrying `[System.FlagsAttribute]`, so `Enum.ToString` / `Format`
    /// renders a value as the comma-joined member names it decomposes into (rather than a single
    /// member name or the bare number). Recorded by the loader from the type's custom attributes.
    enum_flags: BTreeSet<u64>,
    /// Each enum type's underlying byte width (`sbyte`/`byte` = 1, `short`/`ushort` = 2,
    /// `int`/`uint` = 4, `long`/`ulong` = 8), keyed by its `TypeDef` handle -- the field width
    /// `Enum.Format`'s "X" zero-pads to (`width * 2` hex digits). Absent for an enum whose width
    /// the loader could not determine; the formatter then defaults to 4 (the `int` default).
    enum_widths: BTreeMap<u64, u8>,
    /// Tokens of enum types whose underlying type is UNSIGNED (`byte`/`ushort`/`uint`/`ulong`),
    /// keyed like [`Self::enum_widths`]. `unbox.any` needs the sign: unboxing an `int`-backed
    /// enum's box as `uint` throws InvalidCastException even though the widths agree.
    enum_unsigned: BTreeSet<u64>,
    /// `newobj` tokens that construct a multi-dimensional array (an array TypeSpec's
    /// `.ctor`), mapped to the array's rank -- newobj allocates from that many lengths.
    md_array_ctors: BTreeMap<u64, u16>,
    /// Member tokens whose parent `TypeSpec` is a GENERIC INSTANTIATION rather than an array --
    /// recorded at load, reported by [`Module::validate_profile`], and never serialized.
    ///
    /// It is BAKE-TIME ONLY and deliberately absent from the frozen image: a baked module has been
    /// lowered by definition, so carrying this to the device would be carrying the question rather
    /// than the answer, and it would cost a column in a format about to freeze.
    ///
    /// It exists because the two things a `TypeSpec` parent can now mean are indistinguishable to
    /// everything downstream. The loader files a `.ctor` under such a parent as a multi-dimensional
    /// array constructor -- correct when the only `TypeSpec` members were array members, and wrong
    /// for `Box<int>::.ctor` -- and drops every other name silently. Recording it HERE, where the
    /// parent kind is actually known, is the only place the distinction still exists.
    unlowered_generics: BTreeSet<u64>,
    /// For a token still marked in `unlowered_generics` once lowering finished, what it names and
    /// why it was not lowered, as the loader worded it: the message of the `MissingMethodException`
    /// a call through it raises. Never serialized, for the reason `unlowered_generics` is not.
    unlowered_generic_names: BTreeMap<u64, Box<str>>,
    /// `newobj` tokens that construct a `System.Text.StringBuilder`, mapped to the
    /// constructor's parameter count -- newobj allocates a builder (seeded from a string arg).
    string_builder_ctors: BTreeMap<u64, u16>,
    /// `newobj` tokens that construct a `System.Collections.ArrayList`, mapped to the
    /// constructor's parameter count -- newobj allocates an empty array-backed list.
    list_ctors: BTreeMap<u64, u16>,
    /// Debug names keyed by method id: the qualified method name and the argument names
    /// in CIL slot order (`this` first for an instance method). Empty unless a loader
    /// records them; the debugger surfaces them on frames and in the arguments view.
    method_debug: BTreeMap<MethodId, MethodDebug>,
    /// Each method's owning assembly id, indexed by [`MethodId`] -- the assembly whose
    /// token space the method's CIL resolves against. Single-assembly loads are all 0.
    method_asm: Vec<u8>,
    /// The [`TypeId`] of `System.String`, if a loaded assembly defined it, as word 10 of a baked
    /// image's header holds it. The table below holds the same id, and [`Module::intrinsic_type_id`]
    /// answers from the table.
    string_type_id: Option<u32>,
    /// The recorded [`TypeId`] of each [`IntrinsicType`], keyed by [`IntrinsicType::key`] -- the
    /// one facility every structurally-represented object recovers its runtime type through.
    ///
    intrinsic_type_ids: BTreeMap<u64, TypeId>,
    /// The canonical (asm-folded) `TypeDef` token of each primitive value type a corlib
    /// defines (`System.Int32`, `System.Int64`, `System.Single`/`Double`, `System.IntPtr`),
    /// keyed by the evaluation-stack [`Value`] kind that represents it. `System.Array.GetValue`
    /// boxes a value-type element with the matching token so the box carries a real value-type
    /// identity (an `(IComparable)element` cast then resolves the value type's interfaces); a
    /// raw `box` opcode already stamps the operand token, so this is only the untyped
    /// element-accessor path. The widening of `bool`/`char`/`int16`/... onto `Value::Int32`
    /// means an `Int32`-kind element boxes as `System.Int32` regardless of the narrower CTS
    /// element type -- precise enough for the comparison/interface surface and matching the
    /// element type of the `int[]` the accessor is exercised on.
    primitive_int32_token: Option<u64>,
    primitive_int64_token: Option<u64>,
    primitive_native_int_token: Option<u64>,
    #[cfg(feature = "float")]
    primitive_float_token: Option<u64>,
    /// `newobj` tokens whose declaring type is a value type (a struct): such a `newobj`
    /// must construct a struct VALUE in place (passing `this` by managed pointer to the
    /// ctor) and leave that value -- not a heap instance -- on the stack.
    value_type_ctors: BTreeSet<u64>,
    /// The raw little-endian initializer bytes of a field with an RVA data blob, keyed by
    /// the field token, for `RuntimeHelpers.InitializeArray` (a `T[] a = {...}` of a
    /// constant primitive array). Sized to the declaring blob; the interpreter slices it
    /// per the array's element width.
    ///
    /// Three other facts stand in the same table, each under keys with a bit of its own: custom attributes
    /// ([`ATTRIBUTES_OF`]), what an attribute class says of its use ([`USAGE_OF`]), and the signatures of abstract
    /// methods ([`ABSTRACT_SIGNATURE_OF`]).
    field_rva_data: BTreeMap<u64, Box<[u8]>>,
    /// Type tokens (in `castclass` / `isinst` / `box` operands) classified by their external
    /// identity -- `System.Object` (a universal catch-all target) or `System.String` -- so a
    /// type test on a boxed value or a heap string is precise rather than unverified.
    object_type_tokens: BTreeSet<u64>,
    string_type_tokens: BTreeSet<u64>,
    /// The simple (unqualified) name of each `ldtoken`'d type, keyed by its asm-folded token,
    /// for `System.Type.get_Name` (a `typeof(T).Name`).
    type_names: BTreeMap<u64, String>,
    /// Each declared type's FULL name (`namespace.name`, or the bare `name` in the global
    /// namespace), keyed by [`TypeId`]. The simple `type_names` above is keyed by token and is
    /// enough for `Type.Name`; the exception TAG model needs the full name, because the tag is
    /// FNV-1a over `namespace.name` and a bare `Exception` must NOT collide with
    /// `System.Exception`. Populated by the loader alongside the type's other facts; used by
    /// [`Self::exception_tag_of`] / [`Self::exception_base_chain`] so the interpreter's tags equal
    /// the compiler's and AOT's for the same type.
    type_full_names: BTreeMap<TypeId, String>,
    /// Each type's vtable slots as `(signature key, implementation)` pairs, in slot order,
    /// keyed by [`TypeId`] -- the loader's view of the vtable it also flattened into the
    /// MethodId-only [`TypeInfo::vtable`]. A type whose base is reached by a cross-assembly
    /// `TypeRef` (e.g. a corlib's own type extends a previously loaded `[mscorlib]System.Object`)
    /// seeds its vtable from its base's slots here, so the base's layout (Object's Equals=0 /
    /// GetHashCode=1 / ToString=2) is inherited and the derived type's own newslot virtuals
    /// append AFTER it -- matching what same-assembly single inheritance already does. Populated
    /// only while loading; the interpreter dispatches through the flattened `vtable`.
    vtable_slot_keys: BTreeMap<TypeId, Vec<(u32, MethodId)>>,
    /// The byte size of a type named by a `sizeof` operand token (a value type's computed
    /// layout size, or a primitive's fixed width), keyed by its asm-folded token. The one
    /// fact `sizeof` (III.4.25) pushes; struct sizes come from the shared
    /// `lamella_metadata::value_type_layout`, so the interpreter, AOT, and GC agree.
    type_sizes: BTreeMap<u64, u32>,
    /// The exception TAG of each `catch` clause's declared type, keyed by the clause's
    /// asm-folded catch-type token. The loader computes it from the catch token's metadata
    /// name (`exception_tag_for_name`), so it is available even for a BCL exception type the
    /// program references but no loaded assembly defines (e.g. `System.DivideByZeroException`,
    /// absent from corlib) -- the handler search ([`crate::interp`]) tests this tag for
    /// membership in the thrown exception's base-chain vector, so a `catch` matches ONLY a
    /// subtype of its declared type. A C# `catch {}` names System.Object.
    catch_type_tags: BTreeMap<u64, u32>,
    /// The [`BoxedPrimitive`] display kind of a `box` operand type token, keyed by the operand's
    /// asm-folded token -- the same handle a resulting [`Object::Boxed`](crate::Object::Boxed)
    /// carries. The loader records it from the operand's metadata name for `System.Boolean` /
    /// `System.Char` only: the two primitives the stack `Value` cannot tell from a plain `Int32`,
    /// so a boxed one would otherwise display as its raw integer. Consulted by the boxed-value
    /// display path (`Object.ToString` / `WriteLine(object)`, [`crate::intrinsics`]) via the box's
    /// own token, so it needs no corlib loaded in the runtime (the incremental REPL loads none).
    box_primitives: BTreeMap<u64, BoxedPrimitive>,
    /// Per-field reflection flags, keyed by the field's asm-folded token: `(is_literal,
    /// is_static)` -- `FieldInfo.IsLiteral` / `IsStatic`. Live-tier only (see [`FieldConstant`]).
    field_meta: BTreeMap<u64, (bool, bool)>,
    /// A `literal` field's decoded Constant-row value, keyed by the field's asm-folded token --
    /// what `FieldInfo.GetRawConstantValue` materializes. Live-tier only.
    field_constants: BTreeMap<u64, FieldConstant>,
    /// A type's member by simple name, keyed by `(type handle, member name)` -> the member's
    /// asm-folded token (a `Field` / `MethodDef` / `Property` token). This is what
    /// `Type.GetField` / `GetMethod` / `GetProperty` resolve a name to: the handle of the
    /// `MemberInfo` whose `GetCustomAttributes` then reads `custom_attributes`. Three separate
    /// maps so a field, a method, and a property of the same name do not collide.
    type_fields_by_name: BTreeMap<(u64, String), u64>,
    /// Methods the RUNTIME itself calls on an EMBEDDER's behalf, keyed by a well-known id rather
    /// than by a metadata token -- the runtime knows which DOOR it wants and has no token to ask
    /// with. Four today: the wall clock's setter and source reader
    /// ([`RUNTIME_METHOD_WALL_CLOCK_SETTER`], [`RUNTIME_METHOD_WALL_CLOCK_SOURCE`]) and the
    /// pin-change dispatcher and overflow reporter ([`RUNTIME_METHOD_PIN_EVENT_DISPATCH`],
    /// [`RUNTIME_METHOD_PIN_EVENT_LOST`]). See [`Module::bind_wall_clock_setter`].
    runtime_methods: BTreeMap<u64, MethodId>,
    /// Instance-field slots the RUNTIME itself reads, keyed by a well-known id rather than by a
    /// metadata token -- the runtime knows which FACT it wants and has no token to ask with. One
    /// today: [`RUNTIME_SLOT_EXCEPTION_MESSAGE`]. See [`Module::bind_exception_message_slot`].
    runtime_field_slots: BTreeMap<u64, u32>,
    /// The board's bus table as a host set it ([`Module::set_board_buses`]), until a freeze moves
    /// it into the arena, where an image carries it. See [`Module::board_bus_length`].
    board_buses: Option<Box<[u32]>>,
    type_methods_by_name: BTreeMap<(u64, String), u64>,
    type_properties_by_name: BTreeMap<(u64, String), u64>,
    type_events_by_name: BTreeMap<(u64, String), u64>,
    /// Reflection introspection metadata per type (the `System.Type` `Namespace`/`FullName`/`Is*`
    /// surface), keyed by the type's asm-folded handle. Empty on a Kernel-only build (the loader
    /// records it only under the `NETMFv4_4` reflection tier).
    reflect_types: BTreeMap<u64, ReflectType>,
    /// Each type's fields in declaration order (the `Type.GetFields` enumeration), keyed by the
    /// type's asm-folded handle. Recorded only under the `NETMFv4_4` reflection tier.
    type_fields: BTreeMap<u64, Vec<ReflectField>>,
    /// Each type's PUBLIC parameterless instance `.ctor` (what `Activator.CreateInstance(Type)`
    /// runs), keyed by the type's asm-folded handle. Recorded only under the `NETMFv4_4` reflection
    /// tier.
    type_ctors: BTreeMap<u64, MethodId>,
    /// Each type's instance constructors as `(ctor handle, parameter count)`, keyed by the type's
    /// asm-folded handle -- `Type.GetConstructor(Type[])` matches by arity. NETMFv4_4 tier only.
    type_ctors_list: BTreeMap<u64, Vec<(u64, usize)>>,
    /// Each type's methods in declaration order (the `Type.GetMethods` enumeration, constructors
    /// excluded), keyed by the type's asm-folded handle. The `NETMFv4_4` reflection tier only.
    type_methods: BTreeMap<u64, Vec<ReflectMethod>>,
    /// Each method's parameters (`MethodBase.GetParameters` -> `ParameterInfo[]`), keyed by the
    /// method's asm-folded handle. The `NETMFv4_4` reflection tier only.
    method_params: BTreeMap<u64, Vec<MethodParam>>,
    /// Each loaded assembly's display name (`Assembly.FullName`), keyed by its assembly id. The
    /// `NETMFv4_4` reflection tier only.
    assembly_names: BTreeMap<u8, String>,
    /// The assembly that carried the entry point (`AppDomain.FriendlyName`).
    ///
    /// Deliberately NOT a frozen table and NOT a baked-image word: an image already records the
    /// entry method and every method's assembly, so [`Module::from_baked`] recovers this from what
    /// it has read rather than from a new field. Adding a word would have moved a positional image
    /// format for a fact the image already contains.
    entry_assembly: Option<u8>,
    /// The entry point method itself (`Assembly.EntryPoint`), recorded beside
    /// [`entry_assembly`](Self::entry_assembly), by the same rule and from the same facts.
    entry_method: Option<MethodId>,
    /// Each loaded assembly's declared type handles (`Assembly.GetTypes`, `<Module>` excluded), keyed
    /// by its assembly id. The `NETMFv4_4` reflection tier only.
    assembly_types: BTreeMap<u8, Vec<u64>>,
    /// A member's type (a field's `FieldType` or a method's `ReturnType`) as the type's asm-folded
    /// handle, keyed by the member's asm-folded handle. The `NETMFv4_4` reflection tier only.
    member_type_handle: BTreeMap<u64, u64>,
    /// Full type name (`namespace.name`) -> the type's asm-folded handle, for every
    /// reflection-recorded type. Resolves a member's `FieldType` / `ReturnType` (e.g. a primitive
    /// field's `System.Int32`) from its signature. The `NETMFv4_4` reflection tier only.
    name_to_handle: BTreeMap<String, u64>,
    /// A method's `MethodAttributes` flags, keyed by the method's asm-folded handle, for the
    /// `MethodBase.Is*` predicates. The `NETMFv4_4` reflection tier only.
    method_attrs: BTreeMap<u64, u32>,
    /// The fields and methods whose signatures name a constructed type that did not exist yet when they were
    /// recorded ([`Module::note_unresolved_member_type`]); empty once the loader has made those types.
    unresolved_member_types: Vec<u64>,
    /// The type tokens that a `typeof` names, and whether one that names it can ask the type for its members
    /// ([`Module::note_typeof`]). Read by the trim and by nothing else.
    #[cfg(feature = "code-in-place")]
    typeofs: BTreeMap<u64, bool>,
}

/// Folds the assembly id into a token key: the assembly in the HIGH 32 bits, the metadata token
/// in the low 32. A `u64` key keeps every assembly's token space disjoint without overlapping the
/// token's own table tag (the high byte of the 32-bit token), so up to 256 assemblies (a `u8` asm
/// id) can be resolved simultaneously -- the incremental REPL needs three at once (corlib + the
/// persistent `__Repl` + a running delta). The earlier single-bit `token | (asm << 31)` scheme
/// capped this at two assemblies and would have collided a third's tokens with the first's.
#[must_use]
pub fn asm_key(asm: u8, token: u32) -> u64 {
    ((asm as u64) << 32) | (token as u64)
}

/// The bit that marks the token of a member of a constructed type (`List<int>`), set in its table number.
///
/// Such a member has no metadata row: the row of its generic definition's member stands for that member of
/// every type made from the definition. So the loader gives it a token of its own, whose table is the one
/// the definition's member is in -- MethodDef, Field, Property or Event (ECMA-335 6th ed II.22.26, II.22.15,
/// II.22.34, II.22.13) -- with this bit set, which makes a number that no metadata table has.
pub const CONSTRUCTED_MEMBER: u8 = 0x40;

/// A private table for types named by custom attributes without a TypeSpec row.
#[cfg(feature = "reflection")]
pub const ATTRIBUTE_TYPE: u8 = 0x7a;

// The type name table stores a definition's parameter list under the same handle
// with this bit set. Assembly and token keys occupy only the low forty bits.
#[cfg(feature = "reflection")]
const TYPE_PARAMETERS: u64 = 1 << 63;

// A signature can name a type for which the loader has no handle. The name
// belongs to the member, with the parameter sequence above the assembly id.
#[cfg(any(feature = "reflection", feature = "code-in-place"))]
const SIGNATURE_TYPE: u64 = 1 << 62;

#[cfg(feature = "reflection")]
fn signature_type_key(member: u64, sequence: u16) -> u64 {
    member | SIGNATURE_TYPE | (u64::from(sequence) << 40)
}

/// The metadata table that says what kind of member `token` is: the token's own, or for a member of a
/// constructed type ([`CONSTRUCTED_MEMBER`]) the one its generic definition's member is in.
#[must_use]
pub fn member_table(token: Token) -> u8 {
    match token.table() {
        table @ (0x44 | 0x46 | 0x54 | 0x57) => table & !CONSTRUCTED_MEMBER,
        table => table,
    }
}

/// The synthetic attribute-store key for one of a method's `Param` rows (II.22.33): the
/// method's own asm-folded handle tagged in bits `asm_key` never sets -- bit 63 marks
/// "parameter attributes", bits 40..56 carry the row's 1-based sequence (0 = the return
/// value's row). Custom attributes on a `Param` row are recorded under this key at load,
/// so `ParameterInfo.GetCustomAttributes` reads the same store as every other target.
#[must_use]
pub fn param_attr_key(method_handle: u64, sequence: u16) -> u64 {
    method_handle | (1 << 63) | ((sequence as u64) << 40)
}

/// The frozen, flat form of the module's binding tables: one growable little-endian byte arena
/// the table views index into. Every record uses explicitly-sized fields (`u32`/`u64`, never a
/// pointer or `usize`) at fixed offsets, so the SAME bytes mean the same tables on any target --
/// owned in RAM on a host today, and byte-for-byte what the bake step later writes to flash for
/// a device to borrow.
#[derive(Clone, Default)]
struct TableArena {
    /// Owned while the loader builds and freezes; borrowed (`'static`, the baked image in flash)
    /// once a module boots [`Module::from_baked`] -- the tables then cost no RAM at all.
    bytes: alloc::borrow::Cow<'static, [u8]>,
}

impl TableArena {
    /// The resident (owned) byte count -- 0 once the arena borrows a baked image.
    fn resident_len(&self) -> usize {
        match &self.bytes {
            alloc::borrow::Cow::Owned(bytes) => bytes.len(),
            alloc::borrow::Cow::Borrowed(_) => 0,
        }
    }

    fn read_u32(&self, at: usize) -> Option<u32> {
        self.bytes
            .get(at..at.checked_add(4)?)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
    }

    fn read_u64(&self, at: usize) -> Option<u64> {
        self.bytes
            .get(at..at.checked_add(8)?)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_le_bytes)
    }

    fn push_u32(&mut self, value: u32) {
        self.bytes.to_mut().extend_from_slice(&value.to_le_bytes());
    }

    fn push_u64(&mut self, value: u64) {
        self.bytes.to_mut().extend_from_slice(&value.to_le_bytes());
    }

    fn write_u32(&mut self, at: usize, value: u32) {
        if let Some(slot) = at
            .checked_add(4)
            .and_then(|end| self.bytes.to_mut().get_mut(at..end))
        {
            slot.copy_from_slice(&value.to_le_bytes());
        }
    }
}

/// One assembly's dense token-row column in the arena for one metadata table kind (`MethodDef`
/// call bindings, `MemberRef` cross-assembly bindings, ...): entry `row - 1` holds the bound
/// value plus one, with `0` meaning the row is unbound in the frozen image. Rows are contiguous
/// from 1, so a token lookup is a direct index -- no search.
#[derive(Clone, Copy, Default)]
struct DenseTokenColumn {
    asm: u8,
    table: u32,
    rows: u32,
    offset: usize,
}

/// A dense `u32` column in the arena indexed by a contiguous id (a [`MethodId`] or [`TypeId`]):
/// entry `id` holds the bound value plus one, `0` meaning unbound. Lookup is a bounds check and
/// one 4-byte read; an id past `entries` (added after the freeze) falls back to the mutable map.
#[derive(Clone, Copy, Default)]
struct DenseIdColumn {
    offset: usize,
    entries: usize,
}

impl DenseIdColumn {
    fn get(&self, arena: &TableArena, id: u32) -> Option<u32> {
        if (id as usize) < self.entries {
            let bound = arena.read_u32(self.offset + id as usize * 4).unwrap_or(0);
            if bound != 0 {
                return Some(bound - 1);
            }
        }
        None
    }
}

/// A run of `entries` little-endian `u32` words at `offset` in the arena, kept as the host wrote
/// them -- the frozen home of the board's bus table.
#[derive(Clone, Copy, Default)]
struct WordRun {
    offset: usize,
    entries: usize,
}

impl WordRun {
    /// Word `index` of the run, `None` past its end.
    fn word(&self, arena: &TableArena, index: usize) -> Option<u32> {
        if index < self.entries {
            arena.read_u32(self.offset.checked_add(index.checked_mul(4)?)?)
        } else {
            None
        }
    }

    /// Whether the whole run lies inside an arena of `arena_len` bytes.
    #[cfg(feature = "board-buses")]
    fn fits(&self, arena_len: usize) -> bool {
        self.entries
            .checked_mul(4)
            .and_then(|bytes| self.offset.checked_add(bytes))
            .is_some_and(|end| end <= arena_len)
    }
}

/// A sorted `(u64 key -> u32 value)` table in the arena: 12-byte records binary-searched by
/// key. The frozen home of sparse token bindings (`MemberRef` call sites and any key outside a
/// dense column's rows).
#[derive(Clone, Copy, Default)]
struct SortedTokenTable {
    offset: usize,
    entries: usize,
}

impl SortedTokenTable {
    const RECORD: usize = 12;

    fn get(&self, arena: &TableArena, key: u64) -> Option<u32> {
        let (mut low, mut high) = (0usize, self.entries);
        while low < high {
            let middle = low + (high - low) / 2;
            let at = self.offset + middle * SortedTokenTable::RECORD;
            let probe = arena.read_u64(at)?;
            match probe.cmp(&key) {
                core::cmp::Ordering::Less => low = middle + 1,
                core::cmp::Ordering::Greater => high = middle,
                core::cmp::Ordering::Equal => return arena.read_u32(at + 8),
            }
        }
        None
    }

    /// The table's records read back out (a re-freeze carries them into the rebuilt table).
    fn entries_of(&self, arena: &TableArena) -> Vec<(u64, u32)> {
        (0..self.entries)
            .filter_map(|entry| {
                let at = self.offset + entry * SortedTokenTable::RECORD;
                Some((arena.read_u64(at)?, arena.read_u32(at + 8)?))
            })
            .collect()
    }

    /// Sorts `entries` by key and writes them as a fresh table at the arena's end.
    fn write(arena: &mut TableArena, mut entries: Vec<(u64, u32)>) -> SortedTokenTable {
        entries.sort_unstable_by_key(|(key, _)| *key);
        let offset = arena.bytes.len();
        for (key, value) in &entries {
            arena.push_u64(*key);
            arena.push_u32(*value);
        }
        SortedTokenTable {
            offset,
            entries: entries.len(),
        }
    }
}

/// A sorted `u64` presence set in the arena: 8-byte records binary-searched by key -- the frozen
/// form of a `BTreeSet<u64>` (token classifications such as "is a delegate ctor").
#[derive(Clone, Copy, Default)]
struct SortedTokenSet {
    offset: usize,
    entries: usize,
}

impl SortedTokenSet {
    fn contains(&self, arena: &TableArena, key: u64) -> bool {
        let (mut low, mut high) = (0usize, self.entries);
        while low < high {
            let middle = low + (high - low) / 2;
            let Some(probe) = arena.read_u64(self.offset + middle * 8) else {
                return false;
            };
            match probe.cmp(&key) {
                core::cmp::Ordering::Less => low = middle + 1,
                core::cmp::Ordering::Greater => high = middle,
                core::cmp::Ordering::Equal => return true,
            }
        }
        false
    }

    fn entries_of(&self, arena: &TableArena) -> Vec<u64> {
        (0..self.entries)
            .filter_map(|entry| arena.read_u64(self.offset + entry * 8))
            .collect()
    }

    fn write(arena: &mut TableArena, mut keys: Vec<u64>) -> SortedTokenSet {
        keys.sort_unstable();
        let offset = arena.bytes.len();
        for key in &keys {
            arena.push_u64(*key);
        }
        SortedTokenSet {
            offset,
            entries: keys.len(),
        }
    }
}

/// A sorted `(u64 key -> byte blob)` table: 16-byte records (`key`, payload offset, payload
/// length) binary-searched by key, the payload bytes living elsewhere in the arena -- the frozen
/// form of the RVA-initializer map (`RuntimeHelpers.InitializeArray` blobs).
#[derive(Clone, Copy, Default)]
struct SortedBlobTable {
    offset: usize,
    entries: usize,
}

impl SortedBlobTable {
    const RECORD: usize = 16;

    fn get<'m>(&self, arena: &'m TableArena, key: u64) -> Option<&'m [u8]> {
        let (mut low, mut high) = (0usize, self.entries);
        while low < high {
            let middle = low + (high - low) / 2;
            let at = self.offset + middle * SortedBlobTable::RECORD;
            let probe = arena.read_u64(at)?;
            match probe.cmp(&key) {
                core::cmp::Ordering::Less => low = middle + 1,
                core::cmp::Ordering::Greater => high = middle,
                core::cmp::Ordering::Equal => {
                    let payload = arena.read_u32(at + 8)? as usize;
                    let length = arena.read_u32(at + 12)? as usize;
                    return arena.bytes.get(payload..payload.checked_add(length)?);
                }
            }
        }
        None
    }

    /// The records read back (payload offsets stay valid -- the arena only ever appends).
    fn entries_of(&self, arena: &TableArena) -> Vec<(u64, u32, u32)> {
        (0..self.entries)
            .filter_map(|entry| {
                let at = self.offset + entry * SortedBlobTable::RECORD;
                Some((
                    arena.read_u64(at)?,
                    arena.read_u32(at + 8)?,
                    arena.read_u32(at + 12)?,
                ))
            })
            .collect()
    }

    fn write(arena: &mut TableArena, mut records: Vec<(u64, u32, u32)>) -> SortedBlobTable {
        records.sort_unstable_by_key(|(key, _, _)| *key);
        let offset = arena.bytes.len();
        for (key, payload, length) in &records {
            arena.push_u64(*key);
            arena.push_u32(*payload);
            arena.push_u32(*length);
        }
        SortedBlobTable {
            offset,
            entries: records.len(),
        }
    }
}

/// A dense `u64` column indexed by a contiguous id: entry `id` holds the value, `0` meaning
/// absent (an asm-folded token is never 0). The frozen form of `type_handles` (`TypeId` -> its
/// `Type` handle).
#[derive(Clone, Copy, Default)]
struct DenseU64Column {
    offset: usize,
    entries: usize,
}

impl DenseU64Column {
    fn get(&self, arena: &TableArena, id: u32) -> Option<u64> {
        if (id as usize) < self.entries {
            let value = arena.read_u64(self.offset + id as usize * 8).unwrap_or(0);
            if value != 0 {
                return Some(value);
            }
        }
        None
    }
}

/// One assembly's dense token-row column of `u64` entries for one metadata table kind (the
/// `call_targets` shape: `(SigId << 16) | arg count`, 0 = unbound).
#[derive(Clone, Copy, Default)]
struct DenseWideColumn {
    asm: u8,
    table: u32,
    rows: u32,
    offset: usize,
}

/// Packs an explicit-override key (`(TypeId, overridden method handle)`) into one orderable
/// `u64` table key: the handle occupies its full 40 bits (`asm << 32 | token`), the type id the
/// 24 bits above. `None` for an id too large to pack (it then stays in the mutable map).
fn packed_override_key(type_id: TypeId, handle: u64) -> Option<u64> {
    if type_id < (1 << 24) && handle < (1 << 40) {
        Some(((type_id as u64) << 40) | handle)
    } else {
        None
    }
}

/// The frozen views over [`Module`]'s arena, one per flattened table -- together with the arena
/// bytes they index, the exact content the bake step writes to flash.
#[derive(Clone, Default)]
struct FrozenTables {
    /// Per-assembly dense `MethodDef` columns of the frozen `by_token` (direct index by row).
    token_columns: Vec<DenseTokenColumn>,
    /// The sparse remainder of the frozen `by_token` (`MemberRef` bindings), binary-searched.
    token_spill: SortedTokenTable,
    /// The frozen `method_type` (declaring type per method), a dense [`MethodId`] column.
    method_type: DenseIdColumn,
    /// The frozen `method_slots` (vtable slot per virtual method), a dense [`MethodId`] column.
    method_slot: DenseIdColumn,
    /// The frozen `type_tokens` (`TypeDef` token -> [`TypeId`], for `castclass` / `isinst`).
    type_tokens: SortedTokenTable,
    /// The frozen `type_handles` (a [`TypeId`]'s `Type` handle), a dense column.
    type_handles: DenseU64Column,
    /// The frozen `field_slots` (field token -> instance slot; the `ldfld`/`stfld` path).
    field_slots: SortedTokenTable,
    /// The frozen `field_types` (field token -> declaring [`TypeId`]).
    field_types: SortedTokenTable,
    /// The frozen `static_fields` (static field token -> [`crate::interp::Vm`] storage slot).
    static_fields: SortedTokenTable,
    /// The frozen `array_prim_kinds` (`newarr` element token -> [`PrimKind`] code).
    array_prim_kinds: SortedTokenTable,
    /// The frozen `enum_widths` (enum handle -> underlying byte width).
    enum_widths: SortedTokenTable,
    /// The frozen `delegate_invokes` (delegate `Invoke` token -> parameter count).
    delegate_invokes: SortedTokenTable,
    /// The frozen `md_array_ctors` (multi-dimensional array ctor token -> rank).
    md_array_ctors: SortedTokenTable,
    /// The frozen `string_builder_ctors` (`StringBuilder` ctor token -> parameter count).
    string_builder_ctors: SortedTokenTable,
    /// The frozen `list_ctors` (`ArrayList` ctor token -> parameter count).
    list_ctors: SortedTokenTable,
    /// The frozen `finalizers` ([`TypeId`] -> its `Finalize` method).
    finalizers: SortedTokenTable,
    /// The frozen `type_sizes` (value-type token -> byte size, the `sizeof` path).
    type_sizes: SortedTokenTable,
    /// The frozen `catch_type_tags` (catch-clause type token -> exception tag).
    catch_type_tags: SortedTokenTable,
    /// The frozen `explicit_overrides`, keyed by [`packed_override_key`].
    explicit_overrides: SortedTokenTable,
    /// The frozen `delegate_ctors` (`newobj` tokens constructing a delegate).
    delegate_ctors: SortedTokenSet,
    /// The frozen `delegate_ctor_types` (delegate ctor token -> declaring [`TypeId`]).
    delegate_ctor_types: SortedTokenTable,
    /// The frozen `intrinsic_type_ids` ([`IntrinsicType::key`] -> [`TypeId`]).
    intrinsic_type_ids: SortedTokenTable,
    /// The frozen `runtime_field_slots` (well-known id -> instance slot).
    runtime_field_slots: SortedTokenTable,
    /// The frozen `runtime_methods` (well-known id -> [`MethodId`]).
    runtime_methods: SortedTokenTable,
    /// The frozen `enum_unsigned` (enum handles whose underlying type is unsigned).
    enum_unsigned: SortedTokenSet,
    /// The frozen `cast_elems` (cast-test token -> its [`CastElem::write_frozen_record`]).
    cast_elems: SortedWideTable,
    /// The frozen `cctor_types` ([`TypeId`] -> its `.cctor`), the lazy initialization trigger.
    cctor_types: SortedTokenTable,
    /// The frozen `static_slot_types`: the [`TypeId`] owning each static storage slot, a dense
    /// column indexed by slot, so a static access on a baked image finds the type whose `.cctor`
    /// it triggers.
    static_slot_types: DenseIdColumn,
    /// The frozen `field_offsets`: per [`TypeId`] that has one, the arena offset and word count of
    /// its offset run. Sparse, because only a type with a computed layout has an entry.
    field_offset_runs: SortedWideTable,
    /// The frozen `board_buses`: the words of the board's bus table, as the host wrote them. Empty
    /// in an image baked with no board named, where every bus reads as absent.
    board_buses: WordRun,
    /// The frozen `enum_wide` (enum handles with a 64-bit underlying type).
    enum_wide: SortedTokenSet,
    /// The frozen `enum_flags` (enum handles carrying `[Flags]`).
    enum_flags: SortedTokenSet,
    /// The frozen `object_type_tokens` (type-test tokens naming `System.Object`).
    object_type_tokens: SortedTokenSet,
    /// The frozen `string_type_tokens` (type-test tokens naming `System.String`).
    string_type_tokens: SortedTokenSet,
    /// The frozen `value_type_ctors` (`newobj` tokens whose declaring type is a struct).
    value_type_ctors: SortedTokenSet,
    /// The frozen `field_rva_data` (field token -> RVA initializer blob).
    field_rva_data: SortedBlobTable,
    /// The frozen `ldstr` pool (token -> little-endian UTF-16 bytes).
    strings: SortedBlobTable,
    /// The frozen reflection NAME POOL: every distinct member/type name once, UTF-8, sorted --
    /// a name's id IS its sorted rank, so a runtime string finds its id by binary search over
    /// pool slices, and every name table stores ids. Rebuilt whole on a (rare) re-freeze.
    name_pool: NamePool,
    /// The frozen `type_names` (asm-folded token -> name id).
    type_names: SortedTokenTable,
    /// The frozen `type_full_names` ([`TypeId`] -> full-name id), a dense column.
    type_full_names: DenseIdColumn,
    /// The frozen `Type.GetField` index: `(handle << 24 | name id)` -> field handle (split u32s).
    fields_by_name: SortedWideTable,
    /// The frozen `Type.GetMethod` index, same key shape.
    methods_by_name: SortedWideTable,
    /// The frozen `Type.GetProperty` index, same key shape.
    properties_by_name: SortedWideTable,
    /// The frozen `Event` index, keyed like the property index but in a separate table.
    events_by_name: SortedWideTable,
    /// Per-type runs of field storage descriptors, in instance-slot order.
    field_storage_runs: SortedWideTable,
    /// The frozen slot kinds: per [`MethodId`], the arena offset of the method's run plus one, `0`
    /// for a method with none. A run is laid out as [`SlotKindTable`] records it: the argument count
    /// and the local count (2 little-endian bytes each), then one [`SlotKind::code`] per argument and
    /// one per local.
    slot_kind_runs: DenseIdColumn,
    /// The frozen value types of [`SlotKind::Struct`] slots, keyed `(method << 32) | the slot's index
    /// in its run` (its arguments first, then its locals).
    slot_struct_types: SortedTokenTable,
    /// The frozen `static_storage`: per static storage slot, `(tag << 32) | value` of its
    /// [`FieldStorage::words`], `0` for a slot the loader recorded nothing for (every tag is nonzero).
    static_storage: DenseU64Column,
    /// The frozen `name_to_handle` (full-name id -> type handle, split u32s).
    name_to_handle: SortedWideTable,
    /// The frozen `type_ctors` (type handle -> public parameterless ctor).
    type_ctors: SortedTokenTable,
    /// The frozen `method_attrs` (method handle -> flags).
    method_attrs: SortedTokenTable,
    /// The frozen `member_type_handle` (member handle -> its type's handle, split u32s).
    member_type_handle: SortedWideTable,
    /// The frozen `nullable_underlying` (a `Nullable<T>` instantiation's [`TypeId`], widened to a
    /// `u64` key -> `T`'s asm-folded handle, split u32s).
    nullable_underlying: SortedWideTable,
    /// The frozen `reflect_types` (type handle -> namespace/full-name ids, `Is*` flag bits,
    /// base handle), 28-byte records.
    reflect_types: SortedReflectTable,
    /// The frozen `type_fields`: handle -> (record offset, count) into 16-byte field records.
    type_fields: SortedWideTable,
    /// The frozen `type_methods`, same shape as `type_fields`.
    type_methods: SortedWideTable,
    /// The frozen `method_params`: handle -> (offset, count) into 16-byte param records
    /// (type handle split, name id).
    method_params: SortedWideTable,
    /// The frozen `type_ctors_list`: handle -> (offset, count) into 16-byte ctor records.
    type_ctors_list: SortedWideTable,
    /// The frozen `box_primitives` (value-type token -> display kind).
    box_primitives: SortedTokenTable,
    /// The frozen `assembly_names` (assembly id -> name id).
    assembly_names: SortedTokenTable,
    /// The frozen `assembly_types`: assembly id -> (offset, count) into u64 handle records.
    assembly_types: SortedWideTable,
    /// The frozen `enum_constants`: enum handle -> (offset, count) into 16-byte records
    /// (underlying value as u64 bits, name-pool id) ordered ascending by value.
    enum_constants: SortedWideTable,
    /// The frozen virtual/interface signature dispatch: per [`TypeId`], a packed run of
    /// `(SigId, method)` records scanned linearly -- the frozen shape of the old per-type map,
    /// keeping dispatch's locality (a handful of contiguous records per type).
    sig_virtual_runs: DenseU64Column,
    /// The frozen non-virtual signature dispatch (the absent-static-target fallback), same shape.
    sig_nonvirtual_runs: DenseU64Column,
    /// Dense per-`(assembly, table)` columns of the frozen `call_targets`: entry `row - 1` packs
    /// `(SigId << 16) | arg count` (a `SigId` is nonzero, so 0 means unbound). `callvirt` tokens
    /// are `MemberRef`/`MethodDef` rows -- contiguous -- so the hot lookup is a direct index.
    call_target_columns: Vec<DenseWideColumn>,
    /// The sparse remainder of the frozen `call_targets`.
    call_targets: SortedWideTable,
    /// The frozen `vtable_slot_keys`: per [`TypeId`], a packed `(run offset + 1) << 32 | count`
    /// into slot-run records (interned sig id, method) laid down in slot order.
    vtable_slot_runs: DenseU64Column,
    /// The frozen vtables: per [`TypeId`], a packed run of [`MethodId`]s in slot order --
    /// `vtable_entry` is a direct index into the run.
    vtable_runs: DenseU64Column,
    /// The frozen direct-interface lists: per [`TypeId`], a packed run of interface [`TypeId`]s.
    interface_runs: DenseU64Column,
    /// The frozen `array_defaults` (`newarr` element token -> its elements' scalar zero value).
    array_defaults: SortedValueTable,
}

/// A sorted `(u64 key -> scalar Value)` table: 24-byte records (`key`, payload bits, tag + pad)
/// binary-searched by key -- the frozen form of the `newarr` element-default map. Only scalar
/// values encode ([`encode_scalar_value`]); anything else stays in the builder map.
#[derive(Clone, Copy, Default)]
struct SortedValueTable {
    offset: usize,
    entries: usize,
}

impl SortedValueTable {
    const RECORD: usize = 24;

    fn get(&self, arena: &TableArena, key: u64) -> Option<Value> {
        let (mut low, mut high) = (0usize, self.entries);
        while low < high {
            let middle = low + (high - low) / 2;
            let at = self.offset + middle * SortedValueTable::RECORD;
            let probe = arena.read_u64(at)?;
            match probe.cmp(&key) {
                core::cmp::Ordering::Less => low = middle + 1,
                core::cmp::Ordering::Greater => high = middle,
                core::cmp::Ordering::Equal => {
                    return decode_scalar_value(arena.read_u32(at + 16)?, arena.read_u64(at + 8)?);
                }
            }
        }
        None
    }

    fn entries_of(&self, arena: &TableArena) -> Vec<(u64, u64, u32)> {
        (0..self.entries)
            .filter_map(|entry| {
                let at = self.offset + entry * SortedValueTable::RECORD;
                Some((
                    arena.read_u64(at)?,
                    arena.read_u64(at + 8)?,
                    arena.read_u32(at + 16)?,
                ))
            })
            .collect()
    }

    fn write(arena: &mut TableArena, mut records: Vec<(u64, u64, u32)>) -> SortedValueTable {
        records.sort_unstable_by_key(|(key, _, _)| *key);
        let offset = arena.bytes.len();
        for (key, bits, tag) in &records {
            arena.push_u64(*key);
            arena.push_u64(*bits);
            arena.push_u32(*tag);
            arena.push_u32(0);
        }
        SortedValueTable {
            offset,
            entries: records.len(),
        }
    }
}

/// The frozen name pool: `entries` `(offset, length)` records ordered by the names' byte order
/// (UTF-8 `str` ordering IS byte ordering), so a name's id is its rank and a runtime string
/// resolves to an id by binary-searching the pool slices.
#[derive(Clone, Copy, Default)]
struct NamePool {
    offsets: usize,
    entries: usize,
}

impl NamePool {
    fn str_at<'m>(&self, arena: &'m TableArena, id: u32) -> Option<&'m str> {
        if id as usize >= self.entries {
            return None;
        }
        let at = self.offsets + id as usize * 8;
        let offset = arena.read_u32(at)? as usize;
        let length = arena.read_u32(at + 4)? as usize;
        core::str::from_utf8(arena.bytes.get(offset..offset.checked_add(length)?)?).ok()
    }

    fn id_of(&self, arena: &TableArena, name: &str) -> Option<u32> {
        let (mut low, mut high) = (0usize, self.entries);
        while low < high {
            let middle = low + (high - low) / 2;
            let probe = self.str_at(arena, middle as u32)?;
            match probe.cmp(name) {
                core::cmp::Ordering::Less => low = middle + 1,
                core::cmp::Ordering::Greater => high = middle,
                core::cmp::Ordering::Equal => return Some(middle as u32),
            }
        }
        None
    }

    /// Writes `names` (pre-sorted, deduplicated) as the pool: the UTF-8 bytes, then the rank-
    /// ordered offset records.
    fn write(arena: &mut TableArena, names: &[String]) -> NamePool {
        let mut records: Vec<(u32, u32)> = Vec::with_capacity(names.len());
        for name in names {
            records.push((arena.bytes.len() as u32, name.len() as u32));
            arena.bytes.to_mut().extend_from_slice(name.as_bytes());
        }
        let offsets = arena.bytes.len();
        for (offset, length) in &records {
            arena.push_u32(*offset);
            arena.push_u32(*length);
        }
        NamePool {
            offsets,
            entries: names.len(),
        }
    }
}

/// A sorted `(u64 key -> ReflectType record)` table: 28-byte records (`key`, namespace id,
/// full-name id, `Is*` flag bits, base handle split) binary-searched by key.
#[derive(Clone, Copy, Default)]
struct SortedReflectTable {
    offset: usize,
    entries: usize,
}

impl SortedReflectTable {
    const RECORD: usize = 28;

    fn get(&self, arena: &TableArena, key: u64) -> Option<(u32, u32, u32, u64)> {
        let (mut low, mut high) = (0usize, self.entries);
        while low < high {
            let middle = low + (high - low) / 2;
            let at = self.offset + middle * SortedReflectTable::RECORD;
            let probe = arena.read_u64(at)?;
            match probe.cmp(&key) {
                core::cmp::Ordering::Less => low = middle + 1,
                core::cmp::Ordering::Greater => high = middle,
                core::cmp::Ordering::Equal => {
                    let base = (u64::from(arena.read_u32(at + 20)?) << 32)
                        | u64::from(arena.read_u32(at + 24)?);
                    return Some((
                        arena.read_u32(at + 8)?,
                        arena.read_u32(at + 12)?,
                        arena.read_u32(at + 16)?,
                        base,
                    ));
                }
            }
        }
        None
    }

    fn entries_of(&self, arena: &TableArena) -> Vec<(u64, u32, u32, u32, u64)> {
        (0..self.entries)
            .filter_map(|entry| {
                let at = self.offset + entry * SortedReflectTable::RECORD;
                let base = (u64::from(arena.read_u32(at + 20)?) << 32)
                    | u64::from(arena.read_u32(at + 24)?);
                Some((
                    arena.read_u64(at)?,
                    arena.read_u32(at + 8)?,
                    arena.read_u32(at + 12)?,
                    arena.read_u32(at + 16)?,
                    base,
                ))
            })
            .collect()
    }

    fn write(arena: &mut TableArena, mut records: Vec<(u64, u32, u32, u32, u64)>) -> SortedReflectTable {
        records.sort_unstable_by_key(|(key, ..)| *key);
        let offset = arena.bytes.len();
        for (key, namespace, full, flags, base) in &records {
            arena.push_u64(*key);
            arena.push_u32(*namespace);
            arena.push_u32(*full);
            arena.push_u32(*flags);
            arena.push_u32((*base >> 32) as u32);
            arena.push_u32(*base as u32);
        }
        SortedReflectTable {
            offset,
            entries: records.len(),
        }
    }
}

/// The `Is*` bits of a frozen [`ReflectType`] record.
const REFLECT_ENUM: u32 = 1;
const REFLECT_VALUE_TYPE: u32 = 2;
const REFLECT_INTERFACE: u32 = 4;
const REFLECT_ABSTRACT: u32 = 8;
const REFLECT_PUBLIC: u32 = 16;
const REFLECT_GENERIC_DEFINITION: u32 = 32;
const REFLECT_CONSTRUCTED_GENERIC: u32 = 64;

/// One way a program exceeds the baking build's capability profile -- found at BAKE time by
/// [`Module::validate_profile`], so a deployment fails on the workstation with a nameable
/// method instead of trapping on the device.
#[cfg(feature = "code-in-place")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileViolation {
    /// The method uses an opcode this build's feature set traps on (a float constant on the
    /// no-float tier, a throw on the no-exceptions tier, ...).
    UnsupportedOpcode {
        /// The offending method.
        method: MethodId,
        /// Its recorded display name, when the build carries debug names.
        name: Option<String>,
        /// The opcode's mnemonic.
        opcode: &'static str,
    },
    /// A call site in reachable code resolves to nothing under this profile -- typically a BCL
    /// method whose intrinsic the feature set compiles out.
    UnresolvedCall {
        /// The calling method.
        method: MethodId,
        /// Its recorded display name, when the build carries debug names.
        name: Option<String>,
        /// The unresolved token.
        token: u32,
    },
    /// A body reaches a member through a GENERIC INSTANTIATION that bake-time lowering never
    /// replaced, so the image would carry a call to a type that does not exist in it.
    ///
    /// # Why this is its own violation rather than an [`UnresolvedCall`](Self::UnresolvedCall)
    ///
    /// It is not detected by asking a resolver, and it cannot be: before generics, a `MemberRef`
    /// whose parent is a `TypeSpec` could only be an ARRAY member, so the loader files a `.ctor`
    /// there as a multi-dimensional array constructor and drops every other name. A generic
    /// instantiation is now also a `TypeSpec` parent, so `Box<int>::.ctor` was recorded as a rank-1
    /// md-array ctor and `Box<int>::Tag()` was dropped without a word. **Both silences have one
    /// root**: one parent kind now means two different things.
    ///
    /// The consequence is the failure this whole check exists to prevent -- measured, not supposed:
    /// a generic program baked clean, and on the device the `newobj` constructed something as an
    /// array and the next call trapped with "resolved to no method". Asking `call_target` cannot
    /// separate this from ordinary interface dispatch, because an interface method legitimately has
    /// a recorded target and no resolvable body. **The metadata separates them and a resolver
    /// cannot**, which is why this is recorded where the `TypeSpec` is classified.
    UnloweredGeneric {
        /// The method whose body names it.
        method: MethodId,
        /// Its recorded display name, when the build carries debug names.
        name: Option<String>,
        /// The `MemberRef` token reaching through the instantiation.
        token: u32,
    },
}

#[cfg(feature = "code-in-place")]
impl core::fmt::Display for ProfileViolation {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let describe = |f: &mut core::fmt::Formatter<'_>, method: &MethodId, name: &Option<String>| {
            match name {
                Some(name) => write!(f, "method {method} ({name})"),
                None => write!(f, "method {method}"),
            }
        };
        match self {
            ProfileViolation::UnsupportedOpcode {
                method,
                name,
                opcode,
            } => {
                describe(f, method, name)?;
                write!(f, " uses `{opcode}`, which this profile does not support")
            }
            ProfileViolation::UnresolvedCall {
                method,
                name,
                token,
            } => {
                describe(f, method, name)?;
                write!(
                    f,
                    " calls token 0x{token:08X}, which resolves to nothing under this profile"
                )
            }
            ProfileViolation::UnloweredGeneric {
                method,
                name,
                token,
            } => {
                describe(f, method, name)?;
                write!(
                    f,
                    " reaches token 0x{token:08X} through a generic instantiation that bake-time \
                     lowering did not replace, so the deployed image would call a type or method it \
                     does not contain"
                )
            }
        }
    }
}

/// Why a module could not bake to (or boot from) an image.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BakeError {
    /// A bound intrinsic has no registry id -- add it to `intrinsic_registry`.
    UnregisteredIntrinsic(MethodId),
    /// The image bytes are not a Lamella image: no magic, truncated, or a directory that is not the
    /// format's own.
    NotAnImage,
    /// The image's format is not the one this build boots ([`BAKED_IMAGE_FORMAT`]); the number is the
    /// image's own format word.
    WrongVersion(u32),
    /// The image records an intrinsic id this build's registry lacks (a profile mismatch).
    MissingIntrinsic(u32),
    /// The image's recorded content checksum does not match its bytes (corruption / truncation /
    /// a partially-written flash image).
    ChecksumMismatch {
        /// The checksum recorded in the image's header.
        stored: u64,
        /// The checksum recomputed from the image's directory + arena as read.
        computed: u64,
    },
    /// The board's bus table is one this runtime cannot serve, whether a host set it with
    /// [`Module::set_board_buses`] or an image booted with it.
    ///
    /// Refused rather than served, because the words of a table read wrongly would reach a
    /// driver as its peripheral's addresses and pins.
    BusTable(lamella_board_buses::Fault),
}

impl core::fmt::Display for BakeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BakeError::UnregisteredIntrinsic(id) => {
                write!(f, "method {id} is bound to an unregistered intrinsic")
            }
            BakeError::NotAnImage => f.write_str("not a Lamella baked image"),
            BakeError::WrongVersion(_) => f.write_str(lamella_wire::image_format::REDEPLOY_PROGRAM),
            BakeError::MissingIntrinsic(id) => {
                write!(f, "image needs intrinsic 0x{id:08X}, absent from this build")
            }
            BakeError::ChecksumMismatch { stored, computed } => {
                write!(f, "baked image checksum mismatch: header {stored:#018x}, computed {computed:#018x}")
            }
            BakeError::BusTable(fault) => write!(f, "the board's bus table is refused: {fault}"),
        }
    }
}


/// Appends one image-directory word.
#[cfg(feature = "code-in-place")]
fn image_push(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Reads the `index`th image-directory word.
fn image_word(bytes: &[u8], index: usize) -> Option<u64> {
    let at = index * 8;
    bytes
        .get(at..at + 8)
        .and_then(|word| word.try_into().ok())
        .map(u64::from_le_bytes)
}

/// In the argument word of a baked method record: the method's first argument is `this` ([`Module::mark_takes_this`]).
#[cfg(feature = "code-in-place")]
const RECORD_TAKES_THIS: u32 = 1 << 31;

/// In the argument word of a baked method record: a thread's turn does not end in the method
/// ([`Module::mark_uninterrupted`]).
#[cfg(feature = "code-in-place")]
const RECORD_UNINTERRUPTED: u32 = 1 << 30;

/// In the argument word of a baked method record: the static constructor of its class ends before it begins
/// ([`Module::mark_initializes_class`]).
#[cfg(feature = "code-in-place")]
const RECORD_INITIALIZES_CLASS: u32 = 1 << 29;

/// The argument word of `method`'s baked record.
#[cfg(feature = "code-in-place")]
fn record_arguments(method: &Method) -> u32 {
    u32::from(method.arg_count())
        | if method.takes_this() { RECORD_TAKES_THIS } else { 0 }
        | if method.uninterrupted() { RECORD_UNINTERRUPTED } else { 0 }
        | if method.initializes_class() { RECORD_INITIALIZES_CLASS } else { 0 }
}

/// Word `index` (0 to 5) of a baked method record, little-endian. The record is a fixed-size array,
/// so a constant index needs no bounds check and only the words a caller names are read.
#[cfg(feature = "code-in-place")]
#[inline]
fn record_word(record: &[u8; 24], index: usize) -> u32 {
    let at = index * 4;
    u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]])
}

/// CRC-64/ECMA-182 (poly 0x42F0E1EBA9EA3693, init 0, no reflection) over a byte run, updating `crc`.
/// A baked image's content checksum uses this: strong error detection for flash integrity, and a
/// 64-bit content id for deploy-skip -- a false collision would skip a NEEDED redeploy, so the 32-bit
/// wire CRC is too few bits here.
fn crc64_update(mut crc: u64, bytes: &[u8]) -> u64 {
    const POLY: u64 = 0x42F0_E1EB_A9EA_3693;
    for &byte in bytes {
        crc ^= u64::from(byte) << 56;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000_0000_0000 != 0 { (crc << 1) ^ POLY } else { crc << 1 };
        }
    }
    crc
}

/// A baked image's content checksum: CRC-64 over the directory then the arena (the actual baked
/// data). `write_baked` records it in the header; `from_baked` recomputes + compares at boot.
fn image_checksum(directory: &[u8], arena: &[u8]) -> u64 {
    crc64_update(crc64_update(0, directory), arena)
}

/// `image` without its directory's last `pairs` tables: the same bytes without those pairs, and the
/// header's directory length and checksum recomputed to match. An image missing tables its format
/// defines.
#[cfg(all(test, feature = "code-in-place"))]
pub(crate) fn image_without_trailing_tables(image: &[u8], pairs: usize) -> Vec<u8> {
    let words = &image[8..];
    let directory_start = DIRECTORY_START;
    let directory_len = image_word(words, HEADER_DIRECTORY_LEN_INDEX).expect("a directory length");
    let arena_start = directory_start + directory_len as usize;
    let shorter = directory_len as usize - pairs * 16;
    let directory = &image[directory_start..directory_start + shorter];
    let arena = &image[arena_start..];
    let mut older = image[..directory_start].to_vec();
    for (index, value) in [
        (HEADER_DIRECTORY_LEN_INDEX, shorter as u64),
        (HEADER_CHECKSUM_INDEX, image_checksum(directory, arena)),
    ] {
        let at = 8 + index * 8;
        older[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    older.extend_from_slice(directory);
    older.extend_from_slice(arena);
    older
}

/// `image` with `words` appended to its directory, the header's directory length and checksum
/// recomputed to match: an image whose directory holds more than its format defines.
#[cfg(all(test, feature = "code-in-place"))]
pub(crate) fn image_with_extra_directory_words(image: &[u8], words: &[u64]) -> Vec<u8> {
    let header = &image[8..];
    let directory_start = DIRECTORY_START;
    let directory_len = image_word(header, HEADER_DIRECTORY_LEN_INDEX).expect("a directory length") as usize;
    let arena_start = directory_start + directory_len;
    let mut directory = image[directory_start..arena_start].to_vec();
    for word in words {
        image_push(&mut directory, *word);
    }
    let arena = &image[arena_start..];
    let mut longer = image[..directory_start].to_vec();
    for (index, value) in [
        (HEADER_DIRECTORY_LEN_INDEX, directory.len() as u64),
        (HEADER_CHECKSUM_INDEX, image_checksum(&directory, arena)),
    ] {
        let at = 8 + index * 8;
        longer[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    longer.extend_from_slice(&directory);
    longer.extend_from_slice(arena);
    longer
}

/// The format word of a baked image, the word after its magic, whatever format the image is; `None`
/// when the bytes do not begin with a baked image's magic. A host compares it with
/// [`BAKED_IMAGE_FORMAT`] before it sends an image file to a board.
#[must_use]
pub fn baked_image_format(image: &[u8]) -> Option<u32> {
    if image.get(..4) != Some(&BAKED_IMAGE_MAGIC[..]) {
        return None;
    }
    Some(u32::from_le_bytes(image.get(4..8)?.try_into().ok()?))
}

/// Whether `image` holds a program a board boots: an image its boot takes ([`baked_image_refusal`]
/// answers `None`) that records an entry point, which a board runs; an image without one leaves it
/// nothing to run. A host asks it before it takes a board back from the program it runs, so an image
/// the board would not boot, which sending would leave it with nothing to run, is not sent. `false`
/// for bytes that are not such an image; one takes more than [`BAKED_IMAGE_MIN_LEN`] bytes.
#[must_use]
pub fn baked_image_holds_a_program(image: &[u8]) -> bool {
    checked_image(image).is_ok_and(|(words, ..)| words[HEADER_ENTRY_INDEX] != 0)
}

/// Why a board's boot ([`Module::from_baked`]) refuses `image`, by every check it makes of an image's
/// bytes but the one only a board can make, that its intrinsic registry holds each intrinsic the image
/// names; `None` for an image that passes them. A host asks it before it sends an image
/// ([`baked_image_holds_a_program`]) and a board before it names the image it holds
/// ([`verified_image_checksum`]), so the host, the board's deploy status and its boot answer as one.
#[must_use]
pub fn baked_image_refusal(image: &[u8]) -> Option<BakeError> {
    checked_image(image).err()
}

/// The header's payload words, the arena and the tables the directory records of `image`, each read
/// and checked as a board's boot reads and checks them before it boots one: the magic and this build's
/// format ([`BAKED_IMAGE_FORMAT`]); the fixed header whole; a directory and an arena, at the lengths
/// the header records, that end within the bytes, the sums checked; the content checksum the header
/// records, over the two; a directory read to its exact length; an entry point, where one is recorded,
/// that names one of the image's methods and has a body of at least one byte inside the arena; a method
/// table, a method-to-assembly column and a static constructor list that lie within the arena, each
/// listed constructor's id below the count of methods (whether that method is a static constructor, and
/// its record and its body, are not checked); and, in a build that serves the board's bus table, a table
/// it reads. Nothing else is checked: not the type table, the statics, the header's other words or any
/// method's record but the entry's. Not gated on `code-in-place`: a host that never boots an image asks
/// it.
fn checked_image(image: &[u8]) -> Result<([u64; HEADER_PAYLOAD_WORDS], &[u8], FrozenTables), BakeError> {
    if image.get(..4) != Some(&BAKED_IMAGE_MAGIC[..]) {
        return Err(BakeError::NotAnImage);
    }
    let version = image
        .get(4..8)
        .and_then(|word| word.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or(BakeError::NotAnImage)?;
    if version != u32::from(BAKED_IMAGE_FORMAT) {
        return Err(BakeError::WrongVersion(version));
    }
    let mut words = [0u64; HEADER_PAYLOAD_WORDS];
    for (index, word) in words.iter_mut().enumerate() {
        *word = image_word(&image[8..], index).ok_or(BakeError::NotAnImage)?;
    }
    let length = |index: usize| usize::try_from(words[index]).map_err(|_| BakeError::NotAnImage);
    let arena_start = DIRECTORY_START.checked_add(length(HEADER_DIRECTORY_LEN_INDEX)?).ok_or(BakeError::NotAnImage)?;
    let arena_end = arena_start.checked_add(length(HEADER_ARENA_LEN_INDEX)?).ok_or(BakeError::NotAnImage)?;
    let directory = image.get(DIRECTORY_START..arena_start).ok_or(BakeError::NotAnImage)?;
    let arena = image.get(arena_start..arena_end).ok_or(BakeError::NotAnImage)?;
    let stored = words[HEADER_CHECKSUM_INDEX];
    let computed = image_checksum(directory, arena);
    if computed != stored {
        return Err(BakeError::ChecksumMismatch { stored, computed });
    }
    let (frozen, words_read) = FrozenTables::read_directory(directory).ok_or(BakeError::NotAnImage)?;
    if words_read.checked_mul(8) != Some(directory.len()) {
        return Err(BakeError::NotAnImage);
    }
    if words[HEADER_ENTRY_INDEX].checked_sub(1).is_some_and(|entry| entry >= words[HEADER_METHOD_COUNT_INDEX]) {
        return Err(BakeError::NotAnImage);
    }
    let within_arena = |count: usize, record: usize, offset: usize| {
        count.checked_mul(record).and_then(|bytes| offset.checked_add(bytes)).is_some_and(|end| end <= arena.len())
    };
    if !within_arena(length(HEADER_METHOD_COUNT_INDEX)?, 24, length(HEADER_METHOD_TABLE_INDEX)?)
        || !within_arena(length(HEADER_STATIC_CTOR_COUNT_INDEX)?, 4, length(HEADER_STATIC_CTORS_INDEX)?)
        || !within_arena(length(HEADER_METHOD_COUNT_INDEX)?, 1, length(HEADER_METHOD_ASM_INDEX)?)
    {
        return Err(BakeError::NotAnImage);
    }
    let arena_u32 = |at: usize| Some(u32::from_le_bytes(arena.get(at..at.checked_add(4)?)?.try_into().ok()?));
    if let Some(entry) = words[HEADER_ENTRY_INDEX].checked_sub(1) {
        let record = usize::try_from(entry).ok().and_then(|entry| length(HEADER_METHOD_TABLE_INDEX).ok()?.checked_add(entry * 24));
        let word = |index: usize| arena_u32(record? + index * 4);
        let body = (word(0), word(2), word(3));
        let runs = matches!(body, (Some(0), Some(offset), Some(len))
            if len >= 1 && (offset as usize).checked_add(len as usize).is_some_and(|end| end <= arena.len()));
        if !runs {
            return Err(BakeError::NotAnImage);
        }
    }
    let ctors = length(HEADER_STATIC_CTORS_INDEX)?;
    for index in 0..length(HEADER_STATIC_CTOR_COUNT_INDEX)? {
        if !arena_u32(ctors + index * 4).is_some_and(|id| u64::from(id) < words[HEADER_METHOD_COUNT_INDEX]) {
            return Err(BakeError::NotAnImage);
        }
    }
    #[cfg(feature = "board-buses")]
    {
        let buses = frozen.board_buses;
        if buses.entries != 0 {
            if !buses.fits(arena.len()) {
                return Err(BakeError::NotAnImage);
            }
            let word = |index: usize| {
                let at = buses.offset.checked_add(index.checked_mul(4)?)?;
                Some(u32::from_le_bytes(arena.get(at..at.checked_add(4)?)?.try_into().ok()?))
            };
            lamella_board_buses::check_words(buses.entries, word).map_err(BakeError::BusTable)?;
        }
    }
    Ok((words, arena, frozen))
}

/// The fewest bytes a baked image of this build's format takes: its fixed header and the shortest
/// directory the format writes, with an empty arena.
pub const BAKED_IMAGE_MIN_LEN: usize = DIRECTORY_START + DIRECTORY_MIN_LEN;

/// The content checksum recorded in a baked image's header (payload word 18), or `None` if the bytes
/// are not a Lamella image of this build's format ([`BAKED_IMAGE_FORMAT`]). Reads ONLY the fixed header -- for a deploy-skip check (does a
/// device already hold this exact image?) without parsing or hashing the whole image. Not gated on
/// `code-in-place`: a deploy HOST that never boots an image still needs it to content-address one.
pub fn baked_image_checksum(image: &[u8]) -> Option<u64> {
    if baked_image_format(image)? != u32::from(BAKED_IMAGE_FORMAT) {
        return None;
    }
    let at = 8 + HEADER_CHECKSUM_INDEX * 8;
    Some(u64::from_le_bytes(image.get(at..at + 8)?.try_into().ok()?))
}

/// The content checksum of a baked image, VERIFIED against the bytes rather than taken on trust
/// from the header: `None` unless the image parses AND hashes to what its header records.
///
/// [`baked_image_checksum`] answers from the header alone, which is right for a HOST checksumming a
/// file it holds -- that file is intact by construction, and hashing it would only cost time. A
/// DEVICE answering "do I already hold this image?" is reading FLASH, where a surviving header can
/// describe content that a partial write, an interrupted deploy or an overrunning firmware erase has
/// since changed. Answering from the header there makes a CONTENT-addressed skip trust the one thing
/// it exists to check: the host skips a deploy the board needs, and the next attach reports a corrupt
/// image with nothing connecting it to the deploy that never happened.
///
/// These are the checks [`Module::from_baked`] makes of an image's bytes before booting it
/// ([`baked_image_refusal`]), without building the module -- so a board answers the deploy-status query
/// with an image whose bytes its boot takes, rather than with one that merely claims to be there. Its
/// boot's one other check, that its intrinsic registry holds each intrinsic the image names, is not made
/// here.
#[cfg(feature = "code-in-place")]
pub fn verified_image_checksum(image: &[u8]) -> Option<u64> {
    checked_image(image).ok().map(|(words, ..)| words[HEADER_CHECKSUM_INDEX])
}

/// The baked-image format this build writes and boots, the one tag an image carries: the word after
/// the magic, the [`lamella_wire::image_format::PRE_RELEASE`] flag and a count. An image of any other
/// format is refused ([`BakeError::WrongVersion`]), and a change to what an image holds takes the
/// next number.
pub const BAKED_IMAGE_FORMAT: u16 = lamella_wire::image_format::PRE_RELEASE | 1;

/// The image magic, the same for every format.
const BAKED_IMAGE_MAGIC: &[u8; 4] = b"LML1";



/// How many payload words the header holds, after the magic and the format word (entry ..
/// checksum).
const HEADER_PAYLOAD_WORDS: usize = 19;

/// Payload word 0: the entry point's method id plus one, or 0 where the image records none.
const HEADER_ENTRY_INDEX: usize = 0;
/// Payload word 1: how many method records the image holds.
const HEADER_METHOD_COUNT_INDEX: usize = 1;
/// Payload word 2: the arena offset of the method records.
const HEADER_METHOD_TABLE_INDEX: usize = 2;
/// Payload word 3: the arena offset of the method-to-assembly column, a byte a method.
const HEADER_METHOD_ASM_INDEX: usize = 3;
/// Payload word 8: how many static constructors the image lists.
const HEADER_STATIC_CTOR_COUNT_INDEX: usize = 8;
/// Payload word 9: the arena offset of the static constructor list.
const HEADER_STATIC_CTORS_INDEX: usize = 9;

/// Payload word 16: the directory length in bytes.
const HEADER_DIRECTORY_LEN_INDEX: usize = 16;
/// Payload word 17: the arena length in bytes.
const HEADER_ARENA_LEN_INDEX: usize = 17;
/// Payload word 18: the CRC-64 over directory + arena.
const HEADER_CHECKSUM_INDEX: usize = 18;

/// The byte offset of the directory: the magic and the format word, then the payload words.
const DIRECTORY_START: usize = 8 + HEADER_PAYLOAD_WORDS * 8;

/// The tables a directory records by their offset and entry count, after its two column counts.
const DIRECTORY_TABLES: usize = 68;

/// The bytes of the shortest directory this format writes: its two column counts with no column after
/// either, and each table's offset and entry count.
const DIRECTORY_MIN_LEN: usize = (2 + 2 * DIRECTORY_TABLES) * 8;

/// The well-known id of `System.Exception`'s message field in [`Module::runtime_field_slots`].
///
/// Ids are assigned here and never reused: a baked image records the id alongside the slot, so
/// changing what an id means would make an older image's slot read as a newer fact.
///
const RUNTIME_SLOT_EXCEPTION_MESSAGE: u64 = 1;

/// The well-known id of `System.Threading.Thread`'s id field -- the scheduler's id for a started
/// thread -- in [`Module::runtime_field_slots`]. Never reused, as [`RUNTIME_SLOT_EXCEPTION_MESSAGE`].
const RUNTIME_SLOT_THREAD_ID: u64 = 2;

/// The well-known id of `System.Threading.Thread`'s name field (`Thread.Name`) in
/// [`Module::runtime_field_slots`]. Never reused, as [`RUNTIME_SLOT_EXCEPTION_MESSAGE`].
const RUNTIME_SLOT_THREAD_NAME: u64 = 3;

/// The well-known id of `System.Threading.Thread`'s field for `Thread.IsBackground` in
/// [`Module::runtime_field_slots`]. Never reused, as [`RUNTIME_SLOT_EXCEPTION_MESSAGE`].
const RUNTIME_SLOT_THREAD_BACKGROUND: u64 = 4;

/// `Lamella.Runtime.Clock::SetTicks(long)` in [`Module::runtime_methods`] -- and the first of the
/// four well-known ids of the methods the RUNTIME calls, whose shared reasoning is here.
///
/// A SEPARATE id space from [`RUNTIME_SLOT_EXCEPTION_MESSAGE`]'s, because it is a separate table:
/// an id identifies a row within one table and nothing wider, so both start at 1. Ids are assigned
/// here and never reused, for the reason the slot table gives -- a baked image records the id
/// beside the method, so changing what an id means would make an older image's door read as a
/// newer one.
///
/// # Why these are a TABLE and not four fields on the module
///
/// A plain Rust field on [`Module`] is set at load, travels the eager and the lazy tiers, and is
/// GONE the moment the image is baked and read back -- `from_baked` rebuilds the module from the
/// image and simply answers `None`. For a door that is the worst possible shape of failure: an
/// `Option` that is `None` is indistinguishable from a program that installed no handler, so a
/// baked board's pin events go quiet with no error, no missing symbol and no size signature.
///
///
const RUNTIME_METHOD_WALL_CLOCK_SETTER: u64 = 1;
/// `Lamella.Runtime.Clock::SourceCode()`. See [`RUNTIME_METHOD_WALL_CLOCK_SETTER`].
const RUNTIME_METHOD_WALL_CLOCK_SOURCE: u64 = 2;
/// `Lamella.Hardware.PinEvents::Dispatch(int, bool)`. See [`RUNTIME_METHOD_WALL_CLOCK_SETTER`].
const RUNTIME_METHOD_PIN_EVENT_DISPATCH: u64 = 3;
/// `Lamella.Hardware.PinEvents::ReportLost()`. See [`RUNTIME_METHOD_WALL_CLOCK_SETTER`].
const RUNTIME_METHOD_PIN_EVENT_LOST: u64 = 4;
/// The class library restores a finalizer's Thread before the next callback.
const RUNTIME_METHOD_FINALIZER_RESET: u64 = 5;
/// System.Threading.Tasks.Task.Dispatch(Task, int), while reachable.
const RUNTIME_METHOD_TASK_DISPATCH: u64 = 6;
/// `System.Threading.Tasks.Task.Invoke`, whose first argument is the list of callbacks that a thread has still to run.
const RUNTIME_METHOD_TASK_INVOKE: u64 = 7;
/// `System.Threading.Tasks.Task.RunPutOff`, which a thread calls before it waits for a task.
const RUNTIME_METHOD_TASK_RUN_PUT_OFF: u64 = 8;
/// `System.Threading.Tasks.Task.TakenOver`, which asks whether another thread runs the callbacks of a task behind its first.
const RUNTIME_METHOD_TASK_TAKEN_OVER: u64 = 9;

/// The program entry point under the second or fourth edition of ECMA-334.
/// Keeping it with the other method bindings preserves the choice in a baked image.
#[cfg(feature = "csharp-1-and-2-rules")]
const RUNTIME_METHOD_CSHARP1_ENTRY: u64 = 10;
#[cfg(feature = "csharp-1-and-2-rules")]
const RUNTIME_METHOD_CSHARP2_ENTRY: u64 = 11;

/// A field of a struct whose static constructor must run before the access.
/// An assembly and a token use the low 40 bits of a field key (see [`asm_key`]).
#[cfg(feature = "csharp-1-and-2-rules")]
pub(crate) const INITIALIZING_FIELD: u64 = 1 << 63;

/// Packs a by-name index key: the member/type handle in the high 40 bits, the name id in the low
/// 24. `None` if either exceeds its field (the entry then stays in the builder map).
fn packed_name_key(handle: u64, name_id: u32) -> Option<u64> {
    if handle < (1 << 40) && name_id < (1 << 24) {
        Some((handle << 24) | u64::from(name_id))
    } else {
        None
    }
}

/// Encodes a scalar [`Value`] as a `(tag, bits)` record for the arena, `None` for a value shape
/// (struct, object) that has no flat scalar form -- it then stays in its builder map.
fn encode_scalar_value(value: &Value) -> Option<(u32, u64)> {
    match value {
        Value::Null => Some((0, 0)),
        Value::Int32(bits) => Some((1, *bits as u64)),
        Value::Int64(bits) => Some((2, *bits as u64)),
        Value::NativeInt(bits) => Some((3, *bits as u64)),
        #[cfg(feature = "float")]
        Value::Float(bits) => Some((4, bits.to_bits())),
        #[cfg(feature = "float")]
        Value::Single(bits) => Some((5, u64::from(bits.to_bits()))),
        _ => None,
    }
}

/// Appends `value` as a 12-byte tag+bits record stream (pre-order for a struct: a tag-6 node
/// carries its field count, the fields follow). The zero-value shapes the loader builds
/// (field/static defaults) are exactly scalars + nested struct shapes.
#[cfg(feature = "code-in-place")]
fn encode_value_tree(out: &mut TableArena, value: &Value) -> bool {
    if let Some((tag, bits)) = encode_scalar_value(value) {
        out.push_u32(tag);
        out.push_u64(bits);
        return true;
    }
    if let Value::Struct(fields) = value {
        out.push_u32(6);
        out.push_u64(fields.len() as u64);
        return fields.iter().all(|field| encode_value_tree(out, field));
    }
    false
}

/// Reads one [`encode_value_tree`] node at `at`, returning the value and the next offset.
/// Depth-guarded (a malformed image cannot recurse unboundedly).
#[cfg(feature = "code-in-place")]
fn decode_value_tree(arena: &TableArena, at: usize, depth: u32) -> Option<(Value, usize)> {
    if depth > 16 {
        return None;
    }
    let tag = arena.read_u32(at)?;
    let bits = arena.read_u64(at + 4)?;
    let mut next = at + 12;
    if tag == 6 {
        let mut fields = Vec::with_capacity(bits as usize);
        for _ in 0..bits {
            let (field, after) = decode_value_tree(arena, next, depth + 1)?;
            fields.push(field);
            next = after;
        }
        return Some((Value::Struct(fields.into_boxed_slice()), next));
    }
    Some((decode_scalar_value(tag, bits)?, next))
}

/// [`decode_value_tree`] with the storage of a struct's fields allocated fallibly: `Err(Refused)` when
/// that memory cannot be had, and `Ok(None)` for a record that does not decode.
#[cfg(feature = "code-in-place")]
fn try_decode_value_tree(arena: &TableArena, at: usize, depth: u32) -> Result<Option<(Value, usize)>, Refused> {
    if depth > 16 {
        return Ok(None);
    }
    let (Some(tag), Some(bits)) = (arena.read_u32(at), arena.read_u64(at + 4)) else {
        return Ok(None);
    };
    let mut next = at + 12;
    if tag == 6 {
        let Ok(count) = usize::try_from(bits) else {
            return Ok(None);
        };
        let mut fields = Vec::new();
        fields.try_reserve_exact(count).map_err(|_| Refused)?;
        for _ in 0..count {
            let Some((field, after)) = try_decode_value_tree(arena, next, depth + 1)? else {
                return Ok(None);
            };
            fields.push(field);
            next = after;
        }
        return Ok(Some((Value::Struct(fields.into_boxed_slice()), next)));
    }
    Ok(decode_scalar_value(tag, bits).map(|value| (value, next)))
}

/// Decodes an [`encode_scalar_value`] record. An unknown tag (a float value in a no-float
/// build's image) is `None`.
fn decode_scalar_value(tag: u32, bits: u64) -> Option<Value> {
    match tag {
        0 => Some(Value::Null),
        1 => Some(Value::Int32(bits as i32)),
        2 => Some(Value::Int64(bits as i64)),
        3 => Some(Value::NativeInt(bits as i64)),
        #[cfg(feature = "float")]
        4 => Some(Value::Float(f64::from_bits(bits))),
        #[cfg(feature = "float")]
        5 => Some(Value::Single(f32::from_bits(bits as u32))),
        _ => None,
    }
}

impl FrozenTables {
    /// Serializes every view (offset, count) -- the image directory -- as fixed-order words.
    #[cfg(feature = "code-in-place")]
    fn write_directory(&self, out: &mut Vec<u8>) {
        let pair = |out: &mut Vec<u8>, offset: usize, entries: usize| {
            image_push(out, offset as u64);
            image_push(out, entries as u64);
        };
        image_push(out, self.token_columns.len() as u64);
        for column in &self.token_columns {
            image_push(out, u64::from(column.asm));
            image_push(out, u64::from(column.table));
            image_push(out, u64::from(column.rows));
            image_push(out, column.offset as u64);
        }
        image_push(out, self.call_target_columns.len() as u64);
        for column in &self.call_target_columns {
            image_push(out, u64::from(column.asm));
            image_push(out, u64::from(column.table));
            image_push(out, u64::from(column.rows));
            image_push(out, column.offset as u64);
        }
        pair(out, self.token_spill.offset, self.token_spill.entries);
        pair(out, self.method_type.offset, self.method_type.entries);
        pair(out, self.method_slot.offset, self.method_slot.entries);
        pair(out, self.type_tokens.offset, self.type_tokens.entries);
        pair(out, self.type_handles.offset, self.type_handles.entries);
        pair(out, self.field_slots.offset, self.field_slots.entries);
        pair(out, self.field_types.offset, self.field_types.entries);
        pair(out, self.static_fields.offset, self.static_fields.entries);
        pair(out, self.array_prim_kinds.offset, self.array_prim_kinds.entries);
        pair(out, self.enum_widths.offset, self.enum_widths.entries);
        pair(out, self.delegate_invokes.offset, self.delegate_invokes.entries);
        pair(out, self.md_array_ctors.offset, self.md_array_ctors.entries);
        pair(out, self.string_builder_ctors.offset, self.string_builder_ctors.entries);
        pair(out, self.list_ctors.offset, self.list_ctors.entries);
        pair(out, self.finalizers.offset, self.finalizers.entries);
        pair(out, self.type_sizes.offset, self.type_sizes.entries);
        pair(out, self.catch_type_tags.offset, self.catch_type_tags.entries);
        pair(out, self.explicit_overrides.offset, self.explicit_overrides.entries);
        pair(out, self.delegate_ctors.offset, self.delegate_ctors.entries);
        pair(out, self.enum_wide.offset, self.enum_wide.entries);
        pair(out, self.enum_flags.offset, self.enum_flags.entries);
        pair(out, self.object_type_tokens.offset, self.object_type_tokens.entries);
        pair(out, self.string_type_tokens.offset, self.string_type_tokens.entries);
        pair(out, self.value_type_ctors.offset, self.value_type_ctors.entries);
        pair(out, self.field_rva_data.offset, self.field_rva_data.entries);
        pair(out, self.sig_virtual_runs.offset, self.sig_virtual_runs.entries);
        pair(out, self.sig_nonvirtual_runs.offset, self.sig_nonvirtual_runs.entries);
        pair(out, self.call_targets.offset, self.call_targets.entries);
        pair(out, self.vtable_slot_runs.offset, self.vtable_slot_runs.entries);
        pair(out, self.vtable_runs.offset, self.vtable_runs.entries);
        pair(out, self.interface_runs.offset, self.interface_runs.entries);
        pair(out, self.array_defaults.offset, self.array_defaults.entries);
        pair(out, self.strings.offset, self.strings.entries);
        pair(out, self.name_pool.offsets, self.name_pool.entries);
        pair(out, self.type_names.offset, self.type_names.entries);
        pair(out, self.type_full_names.offset, self.type_full_names.entries);
        pair(out, self.fields_by_name.offset, self.fields_by_name.entries);
        pair(out, self.methods_by_name.offset, self.methods_by_name.entries);
        pair(out, self.properties_by_name.offset, self.properties_by_name.entries);
        pair(out, self.name_to_handle.offset, self.name_to_handle.entries);
        pair(out, self.type_ctors.offset, self.type_ctors.entries);
        pair(out, self.method_attrs.offset, self.method_attrs.entries);
        pair(out, self.member_type_handle.offset, self.member_type_handle.entries);
        pair(out, self.reflect_types.offset, self.reflect_types.entries);
        pair(out, self.type_fields.offset, self.type_fields.entries);
        pair(out, self.type_methods.offset, self.type_methods.entries);
        pair(out, self.method_params.offset, self.method_params.entries);
        pair(out, self.type_ctors_list.offset, self.type_ctors_list.entries);
        pair(out, self.box_primitives.offset, self.box_primitives.entries);
        pair(out, self.assembly_names.offset, self.assembly_names.entries);
        pair(out, self.assembly_types.offset, self.assembly_types.entries);
        pair(out, self.enum_constants.offset, self.enum_constants.entries);
        pair(out, self.nullable_underlying.offset, self.nullable_underlying.entries);
        pair(out, self.delegate_ctor_types.offset, self.delegate_ctor_types.entries);
        pair(out, self.intrinsic_type_ids.offset, self.intrinsic_type_ids.entries);
        pair(out, self.runtime_field_slots.offset, self.runtime_field_slots.entries);
        pair(out, self.runtime_methods.offset, self.runtime_methods.entries);
        pair(out, self.enum_unsigned.offset, self.enum_unsigned.entries);
        pair(out, self.cast_elems.offset, self.cast_elems.entries);
        pair(out, self.cctor_types.offset, self.cctor_types.entries);
        pair(out, self.static_slot_types.offset, self.static_slot_types.entries);
        pair(out, self.field_offset_runs.offset, self.field_offset_runs.entries);
        pair(out, self.board_buses.offset, self.board_buses.entries);
        pair(out, self.events_by_name.offset, self.events_by_name.entries);
        pair(out, self.field_storage_runs.offset, self.field_storage_runs.entries);
        pair(out, self.slot_kind_runs.offset, self.slot_kind_runs.entries);
        pair(out, self.slot_struct_types.offset, self.slot_struct_types.entries);
        pair(out, self.static_storage.offset, self.static_storage.entries);
    }

    /// Reads a [`FrozenTables::write_directory`] image back; returns the views and the word
    /// count consumed.
    fn read_directory(bytes: &[u8]) -> Option<(FrozenTables, usize)> {
        let mut frozen = FrozenTables::default();
        let mut cursor = 0usize;
        let mut take = |bytes: &[u8]| -> Option<u64> {
            let value = image_word(bytes, cursor)?;
            cursor += 1;
            Some(value)
        };
        let columns = take(bytes)? as usize;
        for _ in 0..columns {
            frozen.token_columns.push(DenseTokenColumn {
                asm: take(bytes)? as u8,
                table: take(bytes)? as u32,
                rows: take(bytes)? as u32,
                offset: take(bytes)? as usize,
            });
        }
        let wide_columns = take(bytes)? as usize;
        for _ in 0..wide_columns {
            frozen.call_target_columns.push(DenseWideColumn {
                asm: take(bytes)? as u8,
                table: take(bytes)? as u32,
                rows: take(bytes)? as u32,
                offset: take(bytes)? as usize,
            });
        }
        let mut pair = |bytes: &[u8]| -> Option<(usize, usize)> {
            Some((take(bytes)? as usize, take(bytes)? as usize))
        };
        macro_rules! sorted {
            ($field:ident, $kind:ident) => {
                let (offset, entries) = pair(bytes)?;
                frozen.$field = $kind { offset, entries };
            };
        }
        sorted!(token_spill, SortedTokenTable);
        sorted!(method_type, DenseIdColumn);
        sorted!(method_slot, DenseIdColumn);
        sorted!(type_tokens, SortedTokenTable);
        sorted!(type_handles, DenseU64Column);
        sorted!(field_slots, SortedTokenTable);
        sorted!(field_types, SortedTokenTable);
        sorted!(static_fields, SortedTokenTable);
        sorted!(array_prim_kinds, SortedTokenTable);
        sorted!(enum_widths, SortedTokenTable);
        sorted!(delegate_invokes, SortedTokenTable);
        sorted!(md_array_ctors, SortedTokenTable);
        sorted!(string_builder_ctors, SortedTokenTable);
        sorted!(list_ctors, SortedTokenTable);
        sorted!(finalizers, SortedTokenTable);
        sorted!(type_sizes, SortedTokenTable);
        sorted!(catch_type_tags, SortedTokenTable);
        sorted!(explicit_overrides, SortedTokenTable);
        sorted!(delegate_ctors, SortedTokenSet);
        sorted!(enum_wide, SortedTokenSet);
        sorted!(enum_flags, SortedTokenSet);
        sorted!(object_type_tokens, SortedTokenSet);
        sorted!(string_type_tokens, SortedTokenSet);
        sorted!(value_type_ctors, SortedTokenSet);
        sorted!(field_rva_data, SortedBlobTable);
        sorted!(sig_virtual_runs, DenseU64Column);
        sorted!(sig_nonvirtual_runs, DenseU64Column);
        sorted!(call_targets, SortedWideTable);
        sorted!(vtable_slot_runs, DenseU64Column);
        sorted!(vtable_runs, DenseU64Column);
        sorted!(interface_runs, DenseU64Column);
        sorted!(array_defaults, SortedValueTable);
        sorted!(strings, SortedBlobTable);
        {
            let (offsets, entries) = pair(bytes)?;
            frozen.name_pool = NamePool { offsets, entries };
        }
        sorted!(type_names, SortedTokenTable);
        sorted!(type_full_names, DenseIdColumn);
        sorted!(fields_by_name, SortedWideTable);
        sorted!(methods_by_name, SortedWideTable);
        sorted!(properties_by_name, SortedWideTable);
        sorted!(name_to_handle, SortedWideTable);
        sorted!(type_ctors, SortedTokenTable);
        sorted!(method_attrs, SortedTokenTable);
        sorted!(member_type_handle, SortedWideTable);
        sorted!(reflect_types, SortedReflectTable);
        sorted!(type_fields, SortedWideTable);
        sorted!(type_methods, SortedWideTable);
        sorted!(method_params, SortedWideTable);
        sorted!(type_ctors_list, SortedWideTable);
        sorted!(box_primitives, SortedTokenTable);
        sorted!(assembly_names, SortedTokenTable);
        sorted!(assembly_types, SortedWideTable);
        sorted!(enum_constants, SortedWideTable);

        sorted!(nullable_underlying, SortedWideTable);
        sorted!(delegate_ctor_types, SortedTokenTable);
        sorted!(intrinsic_type_ids, SortedTokenTable);
        sorted!(runtime_field_slots, SortedTokenTable);
        sorted!(runtime_methods, SortedTokenTable);
        sorted!(enum_unsigned, SortedTokenSet);
        sorted!(cast_elems, SortedWideTable);
        sorted!(cctor_types, SortedTokenTable);
        sorted!(static_slot_types, DenseIdColumn);
        sorted!(field_offset_runs, SortedWideTable);
        sorted!(board_buses, WordRun);
        sorted!(events_by_name, SortedWideTable);
        sorted!(field_storage_runs, SortedWideTable);
        sorted!(slot_kind_runs, DenseIdColumn);
        sorted!(slot_struct_types, SortedTokenTable);
        sorted!(static_storage, DenseU64Column);
        Some((frozen, cursor))
    }
}

/// A sorted `(u64 key -> (u32, u32))` table in the arena: 16-byte records binary-searched by
/// key -- the frozen form of a map with a two-part value (`call_targets`' sig id + arg count).
#[derive(Clone, Copy, Default)]
struct SortedWideTable {
    offset: usize,
    entries: usize,
}

impl SortedWideTable {
    const RECORD: usize = 16;

    fn get(&self, arena: &TableArena, key: u64) -> Option<(u32, u32)> {
        let (mut low, mut high) = (0usize, self.entries);
        while low < high {
            let middle = low + (high - low) / 2;
            let at = self.offset + middle * SortedWideTable::RECORD;
            let probe = arena.read_u64(at)?;
            match probe.cmp(&key) {
                core::cmp::Ordering::Less => low = middle + 1,
                core::cmp::Ordering::Greater => high = middle,
                core::cmp::Ordering::Equal => {
                    return Some((arena.read_u32(at + 8)?, arena.read_u32(at + 12)?));
                }
            }
        }
        None
    }

    fn entries_of(&self, arena: &TableArena) -> Vec<(u64, u32, u32)> {
        self.records(arena).collect()
    }

    /// The records in key order, read from the arena one at a time.
    fn records<'a>(&self, arena: &'a TableArena) -> impl Iterator<Item = (u64, u32, u32)> + 'a {
        let (offset, entries) = (self.offset, self.entries);
        (0..entries).filter_map(move |entry| {
            let at = offset + entry * SortedWideTable::RECORD;
            Some((arena.read_u64(at)?, arena.read_u32(at + 8)?, arena.read_u32(at + 12)?))
        })
    }

    fn write(arena: &mut TableArena, mut records: Vec<(u64, u32, u32)>) -> SortedWideTable {
        records.sort_unstable_by_key(|(key, _, _)| *key);
        let offset = arena.bytes.len();
        for (key, first, second) in &records {
            arena.push_u64(*key);
            arena.push_u32(*first);
            arena.push_u32(*second);
        }
        SortedWideTable {
            offset,
            entries: records.len(),
        }
    }
}


/// Decomposes `value` into the comma-joined member names of a `[Flags]` enum, exactly as
/// .NET's `Enum.FormatFlags` does:
///
/// - `value == 0` renders the member named for 0 if one exists, else `"0"`.
/// - Otherwise the members are walked from HIGHEST value to lowest; a member whose bits are all
///   still set in the remaining value is consumed (its bits cleared) and its name recorded. Walking
///   high-first makes a composite member (e.g. `RW = Read | Write`) win over its parts, and recording
///   front-to-back yields the names in INCREASING value order (`RW, Exec`).
/// - A member of value 0 is never used as a flag part (only as the zero name above).
/// - If any bit is left over with no covering member -- or no member matched at all -- the whole
///   value renders as its underlying DECIMAL number, matching .NET: unsigned when `unsigned_wide`,
///   for a `ulong` enum, whose values above `long.MaxValue` are held by their bit pattern.
///
/// `constants` is the enum's members in .NET's order, by each binary value read as unsigned, so the
/// walk from the end starts at the largest unsigned member.
fn format_flag_names(constants: &[(i64, String)], value: i64, unsigned_wide: bool) -> String {
    if value == 0 {
        return match constants
            .iter()
            .find(|(member, _)| *member == 0)
            .map(|(_, name)| name)
        {
            Some(name) => name.clone(),
            None => String::from("0"),
        };
    }
    let mut remaining = value;
    let mut names: Vec<&str> = Vec::new();
    for (member_value, name) in constants.iter().rev() {
        let bits = *member_value;
        if bits != 0 && (remaining & bits) == bits {
            names.push(name.as_str());
            remaining &= !bits;
            if remaining == 0 {
                break;
            }
        }
    }
    if remaining != 0 || names.is_empty() {
        return if unsigned_wide { (value as u64).to_string() } else { value.to_string() };
    }
    names.reverse();
    names.join(", ")
}

/// Debug display names for one method: its qualified name and its argument names in CIL
/// slot order (`this` first for an instance method), recorded by a loader for the debugger.
#[derive(Clone)]
struct MethodDebug {
    name: String,
    args: Vec<String>,
}

impl Module {
    /// Creates an empty module.
    #[must_use]
    pub fn new() -> Module {
        Module::default()
    }

    /// Adds a managed method belonging to assembly `asm` (storing its RAW CIL bytes for lazy decoding)
    /// and returns its [`MethodId`]. The bytes are owned ([`RawCil`] = `Box<[u8]>`) by default, or a
    /// `&'static` borrow of the flash PE under `flash-image`.
    pub fn add_method(&mut self, asm: u8, raw_il: RawCil, arg_count: u16) -> MethodId {
        self.push(
            asm,
            Method::Managed {
                body: ManagedBody::from_raw(raw_il),
                arg_count,
                takes_this: false,
                uninterrupted: false,
                initializes_class: false,
            },
        )
    }

    /// Replaces the body of an already-added managed method, keeping its [`MethodId`].
    ///
    /// It exists for one caller and one reason: bake-time monomorphization emits a body whose
    /// tokens are rewritten to name OTHER instantiations' members, so a body cannot be built until
    /// the members it names have ids -- while those members are themselves instantiation bodies.
    /// The identity and the content have to be separable, exactly as [`add_type`](Self::add_type)
    /// already separates them one level up, or the pass can only lower a set that happens to be
    /// orderable. Every id is claimed first, then every body is written.
    ///
    /// A method id that names no method, or names one that is not managed, is left alone: the
    /// caller has nothing to fix up in that case and a silent insert would invent a method.
    pub fn set_managed_body(&mut self, id: MethodId, raw_il: RawCil, arg_count: u16) {
        if let Some(slot @ Method::Managed { .. }) = self.methods.get_mut(id as usize) {
            *slot = Method::Managed {
                body: ManagedBody::from_raw(raw_il),
                arg_count,
                takes_this: slot.takes_this(),
                uninterrupted: slot.uninterrupted(),
                initializes_class: slot.initializes_class(),
            };
        }
    }

    /// Records that the method `id` takes `this` as its first argument. A delegate over such a method is made with the
    /// object on which the method is to be called (ECMA-335 6th ed II.14.6, Delegates), so the interpreter refuses to
    /// make one over a null reference. A method that nobody marks passes for a static one, which may be given null.
    pub fn mark_takes_this(&mut self, id: MethodId) {
        match self.methods.get_mut(id as usize) {
            Some(Method::Managed { takes_this, .. } | Method::Intrinsic { takes_this, .. }) => *takes_this = true,
            None => {}
        }
    }

    /// Whether the method `id` takes `this` ([`Module::mark_takes_this`]). An image that was baked before the loader
    /// recorded it says of no method that it does.
    #[must_use]
    pub fn method_takes_this(&self, id: MethodId) -> bool {
        #[cfg(feature = "code-in-place")]
        if self.baked.is_some() {
            return self.baked_method_record(id).is_some_and(|record| record_word(record, 1) & RECORD_TAKES_THIS != 0);
        }
        self.methods.get(id as usize).is_some_and(Method::takes_this)
    }

    /// Records that a thread's turn goes on until the managed method `id` has returned, so that no other thread runs
    /// in the middle of it: a member of `System.Threading.Interlocked`, which reads a location and then writes it.
    pub fn mark_uninterrupted(&mut self, id: MethodId) {
        if let Some(Method::Managed { uninterrupted, .. }) = self.methods.get_mut(id as usize) {
            *uninterrupted = true;
        }
    }

    /// Whether a thread's turn goes on until the method `id` has returned ([`Module::mark_uninterrupted`]). An image
    /// that was baked before the loader recorded it says so of no method.
    #[must_use]
    pub fn is_uninterrupted(&self, id: MethodId) -> bool {
        #[cfg(feature = "code-in-place")]
        if self.baked.is_some() {
            return self.baked_method_record(id).is_some_and(|record| record_word(record, 1) & RECORD_UNINTERRUPTED != 0);
        }
        self.methods.get(id as usize).is_some_and(Method::uninterrupted)
    }

    /// Records that the static constructor of its class ends before the managed method `id` begins, also where another
    /// thread runs it. That holds in a class that is not marked `beforefieldinit`, for its static methods, its constructors
    /// and, in a structure, its instance methods (ECMA-335 6th ed II.10.5.3.1). In a class that is marked, the first use of
    /// a static field runs the constructor, or waits for it.
    pub fn mark_initializes_class(&mut self, id: MethodId) {
        if let Some(Method::Managed { initializes_class, .. }) = self.methods.get_mut(id as usize) {
            *initializes_class = true;
        }
    }

    /// Whether the static constructor of its class ends before the method `id` begins
    /// ([`Module::mark_initializes_class`]). An image that was baked before the loader recorded it says so of no method,
    /// or of the entry method alone.
    #[must_use]
    pub fn initializes_class(&self, id: MethodId) -> bool {
        #[cfg(feature = "code-in-place")]
        if self.baked.is_some() {
            return self.baked_method_record(id).is_some_and(|record| record_word(record, 1) & RECORD_INITIALIZES_CLASS != 0);
        }
        self.methods.get(id as usize).is_some_and(Method::initializes_class)
    }

    /// Adds a managed method from an already-DECODED body, pre-populating the lazy cache -- a
    /// convenience for callers (and tests) that build a [`MethodBodyImage`] directly rather than
    /// holding the method's raw bytes. The body runs as-is, with no encode/decode round-trip.
    pub fn add_method_image(&mut self, asm: u8, body: MethodBodyImage, arg_count: u16) -> MethodId {
        self.push(
            asm,
            Method::Managed {
                body: ManagedBody::from_image(body),
                arg_count,
                takes_this: false,
                uninterrupted: false,
                initializes_class: false,
            },
        )
    }

    /// Records `method`'s slot kinds: one per argument (`this` first for an instance method), then
    /// one per local, each in slot order.
    pub fn set_method_slot_kinds(&mut self, method: MethodId, args: &[SlotKind], locals: &[SlotKind]) {
        self.slot_kinds.set(method, args, locals);
    }

    /// `method`'s argument kinds and local kinds as [`SlotKind::code`] bytes, in slot order; `None`
    /// where the loader recorded no kinds for the method.
    #[must_use]
    pub fn method_slot_kinds(&self, method: MethodId) -> Option<(&[u8], &[u8])> {
        self.slot_kinds.get(method).or_else(|| {
            let (codes, args, locals) = self.frozen_slot_kind_run(method)?;
            Some(self.arena.bytes.get(codes..codes.checked_add(args + locals)?)?.split_at(args))
        })
    }

    /// Where `method`'s frozen slot codes start in the arena, and its argument count and local count.
    fn frozen_slot_kind_run(&self, method: MethodId) -> Option<(usize, usize, usize)> {
        let offset = usize::try_from(self.frozen.slot_kind_runs.get(&self.arena, method)?).ok()?;
        let counts = self.arena.bytes.get(offset..offset.checked_add(4)?)?;
        let args = usize::from(u16::from_le_bytes([counts[0], counts[1]]));
        let locals = usize::from(u16::from_le_bytes([counts[2], counts[3]]));
        Some((offset + 4, args, locals))
    }

    /// The value type recorded for `method`'s argument `slot` (`argument`) or local `slot`, from the
    /// live table while the method's run is there, and from the frozen one once a freeze drained it.
    fn slot_struct_type(&self, method: MethodId, argument: bool, slot: usize) -> Option<TypeId> {
        if self.slot_kinds.run(method).is_some() {
            return self.slot_kinds.struct_type(method, argument, slot);
        }
        let (_, args, locals) = self.frozen_slot_kind_run(method)?;
        let index = if argument { (slot < args).then_some(slot)? } else { (slot < locals).then_some(args + slot)? };
        self.frozen.slot_struct_types.get(&self.arena, (u64::from(method) << 32) | index as u64)
    }

    /// The declared kind of `method`'s argument `slot`; `None` where the loader recorded no kinds for
    /// the method or it has no such argument.
    #[must_use]
    pub fn method_arg_kind(&self, method: MethodId, slot: usize) -> Option<SlotKind> {
        let (args, _) = self.method_slot_kinds(method)?;
        args.get(slot).copied().map(SlotKind::from_code)
    }

    /// The declared kind of `method`'s local `slot`; `None` where the loader recorded no kinds for the
    /// method or it has no such local.
    #[must_use]
    pub fn method_local_kind(&self, method: MethodId, slot: usize) -> Option<SlotKind> {
        let (_, locals) = self.method_slot_kinds(method)?;
        locals.get(slot).copied().map(SlotKind::from_code)
    }

    /// Records that `method`'s argument `slot` (`argument`) or local `slot`, recorded as a
    /// [`SlotKind::Struct`] by [`Module::set_method_slot_kinds`], holds a value of the value type
    /// `type_id`, whose field layout places the bytes a pointer into the variable reaches (ECMA-335 6th
    /// ed II.10.1.2). A slot recorded as another kind takes no type.
    pub fn set_method_slot_struct_type(&mut self, method: MethodId, argument: bool, slot: usize, type_id: TypeId) {
        self.slot_kinds.set_struct_type(method, argument, slot, type_id);
    }

    /// The value type of `method`'s argument `slot`, where it is a struct whose type the loader
    /// recorded ([`Module::set_method_slot_struct_type`]).
    #[must_use]
    pub fn method_arg_struct_type(&self, method: MethodId, slot: usize) -> Option<TypeId> {
        self.slot_struct_type(method, true, slot)
    }

    /// The value type of `method`'s local `slot`, where it is a struct whose type the loader recorded
    /// ([`Module::set_method_slot_struct_type`]).
    #[must_use]
    pub fn method_local_struct_type(&self, method: MethodId, slot: usize) -> Option<TypeId> {
        self.slot_struct_type(method, false, slot)
    }

    /// Adds a native intrinsic belonging to assembly `asm` and returns its [`MethodId`]. `id` is the
    /// intrinsic's stable registry id (`intrinsic_registry::intrinsic_id(fn_name)`), stamped by the
    /// binder so the bake never compares fn pointers.
    pub fn add_intrinsic(&mut self, asm: u8, func: IntrinsicFn, id: u32, arg_count: u16) -> MethodId {
        self.push(asm, Method::Intrinsic { func, id, arg_count, takes_this: false })
    }

    fn push(&mut self, asm: u8, method: Method) -> MethodId {
        let id = self.methods.len() as MethodId;
        self.methods.push(method);
        self.method_asm.push(asm);
        id
    }

    /// The assembly id that owns `method` (the token space its CIL resolves against);
    /// 0 for any method not explicitly recorded.
    #[must_use]
    pub fn method_asm(&self, id: MethodId) -> u8 {
        #[cfg(feature = "code-in-place")]
        if let Some(baked) = &self.baked {
            return baked
                .arena_static
                .get(baked.method_asm + id as usize)
                .copied()
                .unwrap_or(0);
        }
        self.method_asm.get(id as usize).copied().unwrap_or(0)
    }

    /// Binds a `call` token in assembly `asm` to the method it resolves to (standing in
    /// for metadata's `MethodDef`/`MemberRef` resolution).
    pub fn bind_token(&mut self, asm: u8, token: Token, method: MethodId) {
        self.by_token.insert(asm_key(asm, token.0), method);
    }

    /// Binds an `ldstr` token in assembly `asm` to the UTF-16 string it loads (standing
    /// in for the `#US` user-string heap).
    pub fn bind_string(&mut self, asm: u8, token: Token, chars: &[u16]) {
        let mut bytes = Vec::with_capacity(chars.len() * 2);
        for unit in chars {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        self.strings.insert(asm_key(asm, token.0), bytes.into_boxed_slice());
    }

    /// The method a `call` token in assembly `asm` resolves to, if any.
    #[must_use]
    pub fn resolve(&self, asm: u8, token: Token) -> Option<MethodId> {
        self.resolve_by_handle(asm_key(asm, token.0))
    }

    /// The method whose asm-folded handle is `handle` (the `MethodInfo` handle reflection carries
    /// -- a `MethodDef` token folded with its assembly), if bound.
    #[must_use]
    pub fn resolve_by_handle(&self, handle: u64) -> Option<MethodId> {
        self.frozen_token(handle)
            .or_else(|| self.by_token.get(&handle).copied())
    }

    /// Looks `handle` up in the frozen token tables: the dense per-assembly `MethodDef` column
    /// when the token kind and row fit one (a direct index), else the sorted spill. `None` falls
    /// back to the mutable map (pre-freeze loads and post-freeze REPL deltas).
    fn frozen_token(&self, handle: u64) -> Option<MethodId> {
        let token = handle as u32;
        let table = token >> 24;
        let asm = (handle >> 32) as u8;
        let row = token & Token::MAX_ROW;
        if row != 0 {
            for column in &self.frozen.token_columns {
                if column.asm == asm && column.table == table && row <= column.rows {
                    let bound = self
                        .arena
                        .read_u32(column.offset + (row as usize - 1) * 4)
                        .unwrap_or(0);
                    if bound != 0 {
                        return Some(bound - 1);
                    }
                    break;
                }
            }
        }
        self.frozen.token_spill.get(&self.arena, handle)
    }

    /// Freezes the binding tables built so far into the flat arena (the runtime read form and,
    /// under the bake, the flash image), draining the mutable builders. Each load entry point
    /// calls this once after its assemblies are bound; a later incremental delta binds into the
    /// (now empty) builders, which lookups consult after the frozen tables.
    pub fn freeze(&mut self) {
        self.freeze_by_token();
        let entries = self.methods.len();
        self.frozen.method_type = Module::freeze_dense_id_column(
            &mut self.arena,
            self.frozen.method_type,
            &mut self.method_type,
            entries,
        );
        self.frozen.method_slot = Module::freeze_dense_id_column(
            &mut self.arena,
            self.frozen.method_slot,
            &mut self.method_slots,
            entries,
        );
        self.freeze_token_tables();
        self.freeze_static_slot_types();
        self.freeze_token_sets();
        self.freeze_type_handles();
        self.freeze_rva_blobs();
        self.freeze_sig_tables();
        self.freeze_type_shape();
        self.freeze_field_offsets();
        self.freeze_field_storage();
        self.freeze_slot_kinds();
        self.freeze_static_storage();
        self.freeze_strings();
        self.freeze_names();
        self.freeze_reflect_records();
        self.freeze_board_buses();
    }

    /// Moves the bus table a host set into the arena, where a baked image carries it.
    fn freeze_board_buses(&mut self) {
        if let Some(table) = self.board_buses.take() {
            let offset = self.arena.bytes.len();
            for &word in table.iter() {
                self.arena.push_u32(word);
            }
            self.frozen.board_buses = WordRun { offset, entries: table.len() };
        }
    }

    /// Drains every name-keyed reflection builder through one sorted UTF-8 pool. Name ids are
    /// pool ranks, so the pool and its name tables rebuild together whenever any builder has
    /// new entries (old frozen entries thaw back to strings through the old pool first).
    fn freeze_names(&mut self) {
        if self.type_names.is_empty()
            && self.type_full_names.is_empty()
            && self.type_fields_by_name.is_empty()
            && self.type_methods_by_name.is_empty()
            && self.type_properties_by_name.is_empty()
            && self.type_events_by_name.is_empty()
            && self.name_to_handle.is_empty()
            && self.reflect_types.is_empty()
            && self.method_params.is_empty()
            && self.assembly_names.is_empty()
            && self.enum_constants.is_empty()
        {
            return;
        }
        let old_pool = self.frozen.name_pool;
        let thaw = |arena: &TableArena, id: u32| -> String {
            old_pool
                .str_at(arena, id)
                .map(String::from)
                .unwrap_or_default()
        };

        let mut type_names: Vec<(u64, String)> = self
            .frozen
            .type_names
            .entries_of(&self.arena)
            .into_iter()
            .map(|(handle, id)| (handle, thaw(&self.arena, id)))
            .collect();
        type_names.extend(core::mem::take(&mut self.type_names));

        let mut full_names: Vec<(TypeId, String)> = (0..self.frozen.type_full_names.entries)
            .filter_map(|index| {
                let id = self.frozen.type_full_names.get(&self.arena, index as u32)?;
                Some((index as TypeId, thaw(&self.arena, id)))
            })
            .collect();
        full_names.extend(core::mem::take(&mut self.type_full_names));

        let thaw_by_name = |arena: &TableArena, table: SortedWideTable| -> Vec<((u64, String), u64)> {
            table
                .entries_of(arena)
                .into_iter()
                .map(|(key, high, low)| {
                    let handle = key >> 24;
                    let name = thaw(arena, (key & 0x00FF_FFFF) as u32);
                    ((handle, name), (u64::from(high) << 32) | u64::from(low))
                })
                .collect()
        };
        let mut fields = thaw_by_name(&self.arena, self.frozen.fields_by_name);
        fields.extend(core::mem::take(&mut self.type_fields_by_name));
        let mut methods = thaw_by_name(&self.arena, self.frozen.methods_by_name);
        methods.extend(core::mem::take(&mut self.type_methods_by_name));
        let mut properties = thaw_by_name(&self.arena, self.frozen.properties_by_name);
        properties.extend(core::mem::take(&mut self.type_properties_by_name));
        let mut events = thaw_by_name(&self.arena, self.frozen.events_by_name);
        events.extend(core::mem::take(&mut self.type_events_by_name));

        let mut reflect_rows: Vec<(u64, ReflectType)> = self
            .frozen
            .reflect_types
            .entries_of(&self.arena)
            .into_iter()
            .map(|(key, namespace, full, flags, base)| {
                (
                    key,
                    ReflectType {
                        namespace: thaw(&self.arena, namespace),
                        full_name: thaw(&self.arena, full),
                        is_enum: flags & REFLECT_ENUM != 0,
                        is_value_type: flags & REFLECT_VALUE_TYPE != 0,
                        is_interface: flags & REFLECT_INTERFACE != 0,
                        is_abstract: flags & REFLECT_ABSTRACT != 0,
                        is_public: flags & REFLECT_PUBLIC != 0,
                        base_handle: base,
                        generic_definition: flags & REFLECT_GENERIC_DEFINITION != 0,
                        constructed_generic: flags & REFLECT_CONSTRUCTED_GENERIC != 0,
                    },
                )
            })
            .collect();
        reflect_rows.extend(core::mem::take(&mut self.reflect_types));

        let thaw_params = |arena: &TableArena, pool: NamePool, table: SortedWideTable| {
            table
                .entries_of(arena)
                .into_iter()
                .map(|(key, offset, count)| {
                    let params: Vec<MethodParam> = (0..count as usize)
                        .filter_map(|index| {
                            let at = offset as usize + index * 16;
                            let type_handle = (u64::from(arena.read_u32(at)?) << 32)
                                | u64::from(arena.read_u32(at + 4)?);
                            let name = pool
                                .str_at(arena, arena.read_u32(at + 8)?)
                                .map(String::from)
                                .unwrap_or_default();
                            Some(MethodParam { type_handle, name })
                        })
                        .collect();
                    (key, params)
                })
                .collect::<Vec<_>>()
        };
        let mut param_rows = thaw_params(&self.arena, old_pool, self.frozen.method_params);
        param_rows.extend(core::mem::take(&mut self.method_params));

        let mut enum_rows: Vec<(u64, Vec<(i64, String)>)> = self
            .frozen
            .enum_constants
            .entries_of(&self.arena)
            .into_iter()
            .map(|(key, offset, count)| {
                let members: Vec<(i64, String)> = (0..count as usize)
                    .filter_map(|index| {
                        let at = offset as usize + index * 16;
                        Some((
                            self.arena.read_u64(at)? as i64,
                            thaw(&self.arena, self.arena.read_u32(at + 8)?),
                        ))
                    })
                    .collect();
                (key, members)
            })
            .collect();
        enum_rows.extend(core::mem::take(&mut self.enum_constants));

        let mut assembly_name_rows: Vec<(u8, String)> = self
            .frozen
            .assembly_names
            .entries_of(&self.arena)
            .into_iter()
            .map(|(asm, id)| (asm as u8, thaw(&self.arena, id)))
            .collect();
        assembly_name_rows.extend(core::mem::take(&mut self.assembly_names));

        let mut handles_by_name: Vec<(String, u64)> = self
            .frozen
            .name_to_handle
            .entries_of(&self.arena)
            .into_iter()
            .map(|(id, high, low)| {
                (thaw(&self.arena, id as u32), (u64::from(high) << 32) | u64::from(low))
            })
            .collect();
        handles_by_name.extend(core::mem::take(&mut self.name_to_handle));

        let mut names: Vec<&String> = type_names
            .iter()
            .map(|(_, name)| name)
            .chain(full_names.iter().map(|(_, name)| name))
            .chain(fields.iter().map(|((_, name), _)| name))
            .chain(methods.iter().map(|((_, name), _)| name))
            .chain(properties.iter().map(|((_, name), _)| name))
            .chain(events.iter().map(|((_, name), _)| name))
            .chain(handles_by_name.iter().map(|(name, _)| name))
            .chain(
                reflect_rows
                    .iter()
                    .flat_map(|(_, info)| [&info.namespace, &info.full_name]),
            )
            .chain(
                param_rows
                    .iter()
                    .flat_map(|(_, params)| params.iter().map(|param| &param.name)),
            )
            .chain(assembly_name_rows.iter().map(|(_, name)| name))
            .chain(
                enum_rows
                    .iter()
                    .flat_map(|(_, members)| members.iter().map(|(_, name)| name)),
            )
            .collect();
        names.sort_unstable();
        names.dedup();
        let pool_names: Vec<String> = names.into_iter().cloned().collect();
        let pool = NamePool::write(&mut self.arena, &pool_names);
        let id_of = |name: &str| -> u32 {
            pool_names
                .binary_search_by(|probe| probe.as_str().cmp(name))
                .map(|rank| rank as u32)
                .unwrap_or(u32::MAX)
        };

        self.frozen.type_names = SortedTokenTable::write(
            &mut self.arena,
            type_names
                .into_iter()
                .map(|(handle, name)| (handle, id_of(&name)))
                .collect(),
        );
        let full_name_ids: Vec<(u32, u32)> =
            full_names.into_iter().map(|(id, name)| (id, id_of(&name))).collect();
        let entries = self.types.len();
        {
            let mut values = alloc::vec![0u32; entries];
            for (type_id, name_id) in &full_name_ids {
                if let Some(slot) = values.get_mut(*type_id as usize) {
                    *slot = name_id + 1;
                }
            }
            let offset = self.arena.bytes.len();
            for value in &values {
                self.arena.push_u32(*value);
            }
            self.frozen.type_full_names = DenseIdColumn { offset, entries };
        }
        let mut write_by_name = |rows: Vec<((u64, String), u64)>| -> (SortedWideTable, Vec<((u64, String), u64)>) {
            let mut records = Vec::with_capacity(rows.len());
            let mut kept = Vec::new();
            for ((handle, name), value) in rows {
                match packed_name_key(handle, id_of(&name)) {
                    Some(key) => records.push((key, (value >> 32) as u32, value as u32)),
                    None => kept.push(((handle, name), value)),
                }
            }
            (SortedWideTable::write(&mut self.arena, records), kept)
        };
        let (table, kept) = write_by_name(fields);
        self.frozen.fields_by_name = table;
        self.type_fields_by_name.extend(kept);
        let (table, kept) = write_by_name(methods);
        self.frozen.methods_by_name = table;
        self.type_methods_by_name.extend(kept);
        let (table, kept) = write_by_name(properties);
        self.frozen.properties_by_name = table;
        self.type_properties_by_name.extend(kept);
        let (table, kept) = write_by_name(events);
        self.frozen.events_by_name = table;
        self.type_events_by_name.extend(kept);
        self.frozen.name_to_handle = SortedWideTable::write(
            &mut self.arena,
            handles_by_name
                .into_iter()
                .map(|(name, handle)| {
                    (u64::from(id_of(&name)), (handle >> 32) as u32, handle as u32)
                })
                .collect(),
        );
        self.frozen.reflect_types = SortedReflectTable::write(
            &mut self.arena,
            reflect_rows
                .into_iter()
                .map(|(key, info)| {
                    let mut flags = 0;
                    if info.is_enum {
                        flags |= REFLECT_ENUM;
                    }
                    if info.is_value_type {
                        flags |= REFLECT_VALUE_TYPE;
                    }
                    if info.is_interface {
                        flags |= REFLECT_INTERFACE;
                    }
                    if info.is_abstract {
                        flags |= REFLECT_ABSTRACT;
                    }
                    if info.is_public {
                        flags |= REFLECT_PUBLIC;
                    }
                    if info.generic_definition {
                        flags |= REFLECT_GENERIC_DEFINITION;
                    }
                    if info.constructed_generic {
                        flags |= REFLECT_CONSTRUCTED_GENERIC;
                    }
                    (
                        key,
                        id_of(&info.namespace),
                        id_of(&info.full_name),
                        flags,
                        info.base_handle,
                    )
                })
                .collect(),
        );

        let mut param_refs: Vec<(u64, u32, u32)> = Vec::with_capacity(param_rows.len());
        for (key, params) in param_rows {
            let offset = self.arena.bytes.len() as u32;
            for param in &params {
                self.arena.push_u32((param.type_handle >> 32) as u32);
                self.arena.push_u32(param.type_handle as u32);
                self.arena.push_u32(id_of(&param.name));
                self.arena.push_u32(0);
            }
            param_refs.push((key, offset, params.len() as u32));
        }
        self.frozen.method_params = SortedWideTable::write(&mut self.arena, param_refs);

        let mut enum_refs: Vec<(u64, u32, u32)> = Vec::with_capacity(enum_rows.len());
        for (key, members) in enum_rows {
            let offset = self.arena.bytes.len() as u32;
            for (value, name) in &members {
                self.arena.push_u64(*value as u64);
                self.arena.push_u32(id_of(name));
                self.arena.push_u32(0);
            }
            enum_refs.push((key, offset, members.len() as u32));
        }
        self.frozen.enum_constants = SortedWideTable::write(&mut self.arena, enum_refs);

        self.frozen.assembly_names = SortedTokenTable::write(
            &mut self.arena,
            assembly_name_rows
                .into_iter()
                .map(|(asm, name)| (u64::from(asm), id_of(&name)))
                .collect(),
        );

        self.frozen.name_pool = pool;
    }

    /// Drains the string-free reflection record builders: the field/method lists, the ctor
    /// overload lists, the assembly type lists, and the boxed-primitive display kinds.
    fn freeze_reflect_records(&mut self) {
        fn freeze_flagged(
            arena: &mut TableArena,
            table: SortedWideTable,
            rows: Vec<(u64, Vec<(u64, u32)>)>,
        ) -> SortedWideTable {
            if rows.is_empty() {
                return table;
            }
            let mut refs = table.entries_of(arena);
            for (key, records) in rows {
                let offset = arena.bytes.len() as u32;
                let count = records.len() as u32;
                for (handle, flags) in records {
                    arena.push_u64(handle);
                    arena.push_u32(flags);
                    arena.push_u32(0);
                }
                refs.push((key, offset, count));
            }
            SortedWideTable::write(arena, refs)
        }
        let field_rows: Vec<(u64, Vec<(u64, u32)>)> = core::mem::take(&mut self.type_fields)
            .into_iter()
            .map(|(key, fields)| {
                (
                    key,
                    fields.into_iter().map(|field| (field.handle, field.flags())).collect(),
                )
            })
            .collect();
        self.frozen.type_fields = freeze_flagged(&mut self.arena, self.frozen.type_fields, field_rows);
        let method_rows: Vec<(u64, Vec<(u64, u32)>)> = core::mem::take(&mut self.type_methods)
            .into_iter()
            .map(|(key, methods)| {
                (
                    key,
                    methods
                        .into_iter()
                        .map(|method| {
                            (
                                method.handle,
                                u32::from(method.is_static) | (u32::from(method.is_public) << 1),
                            )
                        })
                        .collect(),
                )
            })
            .collect();
        self.frozen.type_methods =
            freeze_flagged(&mut self.arena, self.frozen.type_methods, method_rows);
        let ctor_rows: Vec<(u64, Vec<(u64, u32)>)> = core::mem::take(&mut self.type_ctors_list)
            .into_iter()
            .map(|(key, ctors)| {
                (
                    key,
                    ctors
                        .into_iter()
                        .map(|(handle, argc)| (handle, argc as u32))
                        .collect(),
                )
            })
            .collect();
        self.frozen.type_ctors_list =
            freeze_flagged(&mut self.arena, self.frozen.type_ctors_list, ctor_rows);

        if !self.box_primitives.is_empty() {
            let mut entries = self.frozen.box_primitives.entries_of(&self.arena);
            entries.extend(core::mem::take(&mut self.box_primitives).into_iter().map(
                |(key, kind)| {
                    (
                        key,
                        match kind {
                            BoxedPrimitive::Boolean => 0,
                            BoxedPrimitive::Char => 1,
                        },
                    )
                },
            ));
            self.frozen.box_primitives = SortedTokenTable::write(&mut self.arena, entries);
        }
        if !self.assembly_types.is_empty() {
            let mut refs = self.frozen.assembly_types.entries_of(&self.arena);
            for (asm, handles) in core::mem::take(&mut self.assembly_types) {
                let offset = self.arena.bytes.len() as u32;
                for handle in &handles {
                    self.arena.push_u64(*handle);
                }
                refs.push((u64::from(asm), offset, handles.len() as u32));
            }
            self.frozen.assembly_types = SortedWideTable::write(&mut self.arena, refs);
        }
    }

    /// Drains the `ldstr` strings into the arena pool (payload bytes, then blob records).
    fn freeze_strings(&mut self) {
        if self.strings.is_empty() {
            return;
        }
        let mut records = self.frozen.strings.entries_of(&self.arena);
        for (key, text) in core::mem::take(&mut self.strings) {
            let payload = self.arena.bytes.len() as u32;
            self.arena.bytes.to_mut().extend_from_slice(&text);
            records.push((key, payload, text.len() as u32));
        }
        self.frozen.strings = SortedBlobTable::write(&mut self.arena, records);
    }

    /// Drains each type's vtable and interface list into packed `u32` runs, and the scalar
    /// `newarr` defaults into their value table. `field_defaults` stays a resident builder: an
    /// incremental REPL delta GROWS it (`add_type_field`), so it is mutable by design and tiny.
    fn freeze_type_shape(&mut self) {
        let mut listed: (Option<TypeId>, Vec<TypeId>) = (None, Vec::new());
        for (type_id, other) in core::mem::take(&mut self.variants) {
            if listed.0 != Some(type_id) {
                listed = (Some(type_id), (0..).map_while(|index| self.type_interface_at(type_id, index)).collect());
            }
            listed.1.push(other);
            self.set_type_interfaces(type_id, listed.1.clone());
        }
        let entries = self.types.len();
        let mut vtables: Vec<(TypeId, Vec<u32>)> = Vec::new();
        let mut interfaces: Vec<(TypeId, Vec<u32>)> = Vec::new();
        for (type_id, info) in self.types.iter_mut().enumerate() {
            if !info.vtable.is_empty() {
                vtables.push((type_id as TypeId, core::mem::take(&mut info.vtable).into_vec()));
            }
            if !info.interfaces.is_empty() {
                interfaces.push((type_id as TypeId, core::mem::take(&mut info.interfaces)));
            }
        }
        self.frozen.vtable_runs =
            Module::freeze_u32_runs(&mut self.arena, self.frozen.vtable_runs, vtables, entries);
        self.frozen.interface_runs = Module::freeze_u32_runs(
            &mut self.arena,
            self.frozen.interface_runs,
            interfaces,
            entries,
        );
        if !self.array_defaults.is_empty() {
            let mut records = self.frozen.array_defaults.entries_of(&self.arena);
            let drained = core::mem::take(&mut self.array_defaults);
            for (key, value) in drained {
                match encode_scalar_value(&value) {
                    Some((tag, bits)) => records.push((key, bits, tag)),
                    None => {
                        self.array_defaults.insert(key, value);
                    }
                }
            }
            self.frozen.array_defaults = SortedValueTable::write(&mut self.arena, records);
        }
    }

    /// Writes per-type `u32` record runs (vtable slots, interface lists) into the arena and
    /// returns the dense run column, carrying an earlier column's runs forward.
    fn freeze_u32_runs(
        arena: &mut TableArena,
        old: DenseU64Column,
        runs: Vec<(TypeId, Vec<u32>)>,
        entries: usize,
    ) -> DenseU64Column {
        if runs.is_empty() && old.entries >= entries {
            return old;
        }
        let mut packed = alloc::vec![0u64; entries];
        for index in 0..old.entries.min(entries) {
            packed[index] = arena.read_u64(old.offset + index * 8).unwrap_or(0);
        }
        for (type_id, records) in runs {
            let run_offset = arena.bytes.len() as u64;
            for record in &records {
                arena.push_u32(*record);
            }
            if let Some(slot) = packed.get_mut(type_id as usize) {
                *slot = ((run_offset + 1) << 32) | records.len() as u64;
            }
        }
        let offset = arena.bytes.len();
        for value in &packed {
            arena.push_u64(*value);
        }
        DenseU64Column { offset, entries }
    }

    /// Drains the signature-dispatch builders: each type's id-keyed sig maps into the two global
    /// `(TypeId, SigId) -> method` tables, `call_targets` into its wide table, and the vtable
    /// slot-key vectors into slot-run records addressed by a dense per-type column.
    fn freeze_sig_tables(&mut self) {
        let entries = self.types.len();
        let mut virtual_runs: Vec<(TypeId, Vec<(u32, u32)>)> = Vec::new();
        let mut nonvirtual_runs: Vec<(TypeId, Vec<(u32, u32)>)> = Vec::new();
        for (type_id, info) in self.types.iter_mut().enumerate() {
            if !info.sig_methods.is_empty() {
                virtual_runs.push((
                    type_id as TypeId,
                    core::mem::take(&mut info.sig_methods).into_iter().collect(),
                ));
            }
            if !info.sig_methods_nonvirtual.is_empty() {
                nonvirtual_runs.push((
                    type_id as TypeId,
                    core::mem::take(&mut info.sig_methods_nonvirtual).into_iter().collect(),
                ));
            }
        }
        self.frozen.sig_virtual_runs =
            Module::freeze_runs(&mut self.arena, self.frozen.sig_virtual_runs, virtual_runs, entries);
        self.frozen.sig_nonvirtual_runs = Module::freeze_runs(
            &mut self.arena,
            self.frozen.sig_nonvirtual_runs,
            nonvirtual_runs,
            entries,
        );
        if !self.call_targets.is_empty() {
            let map = core::mem::take(&mut self.call_targets);
            let mut row_extent: BTreeMap<(u8, u32), (u32, u32)> = BTreeMap::new();
            for handle in map.keys() {
                let token = *handle as u32;
                let row = token & Token::MAX_ROW;
                if row != 0 {
                    let group = ((*handle >> 32) as u8, token >> 24);
                    let (max_row, bound_count) = row_extent.entry(group).or_insert((0, 0));
                    *max_row = (*max_row).max(row);
                    *bound_count += 1;
                }
            }
            for ((asm, table), (max_row, bound_count)) in &row_extent {
                if *max_row as usize <= (*bound_count as usize) * 4 + 64
                    && !self
                        .frozen
                        .call_target_columns
                        .iter()
                        .any(|column| column.asm == *asm && column.table == *table)
                {
                    let offset = self.arena.bytes.len();
                    self.arena.bytes.to_mut().resize(offset + *max_row as usize * 8, 0);
                    self.frozen.call_target_columns.push(DenseWideColumn {
                        asm: *asm,
                        table: *table,
                        rows: *max_row,
                        offset,
                    });
                }
            }
            let mut spill = self.frozen.call_targets.entries_of(&self.arena);
            for (handle, (sig, count)) in map {
                let token = handle as u32;
                let asm = (handle >> 32) as u8;
                let table = token >> 24;
                let row = token & Token::MAX_ROW;
                if let Some(column) = self.frozen.call_target_columns.iter().find(|column| {
                    column.asm == asm && column.table == table && row >= 1 && row <= column.rows
                }) {
                    let at = column.offset + (row as usize - 1) * 8;
                    if let Some(slot) = at
                        .checked_add(8)
                        .and_then(|end| self.arena.bytes.to_mut().get_mut(at..end))
                    {
                        slot.copy_from_slice(&(((sig as u64) << 16) | count as u64).to_le_bytes());
                        continue;
                    }
                }
                spill.push((handle, sig, count as u32));
            }
            self.frozen.call_targets = SortedWideTable::write(&mut self.arena, spill);
        }
        let entries = self.types.len();
        if !(self.vtable_slot_keys.is_empty() && self.frozen.vtable_slot_runs.entries >= entries) {
            let mut packed = alloc::vec![0u64; entries];
            for index in 0..self.frozen.vtable_slot_runs.entries.min(entries) {
                packed[index] = self
                    .arena
                    .read_u64(self.frozen.vtable_slot_runs.offset + index * 8)
                    .unwrap_or(0);
            }
            for (type_id, slots) in core::mem::take(&mut self.vtable_slot_keys) {
                if type_id as usize >= entries {
                    self.vtable_slot_keys.insert(type_id, slots);
                    continue;
                }
                let run_offset = self.arena.bytes.len() as u64;
                for (sig, method) in &slots {
                    self.arena.push_u32(*sig);
                    self.arena.push_u32(*method);
                }
                if let Some(slot) = packed.get_mut(type_id as usize) {
                    *slot = ((run_offset + 1) << 32) | slots.len() as u64;
                }
            }
            let offset = self.arena.bytes.len();
            for value in &packed {
                self.arena.push_u64(*value);
            }
            self.frozen.vtable_slot_runs = DenseU64Column { offset, entries };
        }
    }

    /// Drains every integer-valued token map into its sorted arena table (narrow values widen to
    /// the record's `u32`; the accessors narrow them back).
    fn freeze_token_tables(&mut self) {
        fn drain<V: Copy>(
            arena: &mut TableArena,
            table: SortedTokenTable,
            map: &mut BTreeMap<u64, V>,
            widen: fn(V) -> u32,
        ) -> SortedTokenTable {
            if map.is_empty() {
                return table;
            }
            let mut entries = table.entries_of(arena);
            entries.extend(core::mem::take(map).into_iter().map(|(key, value)| (key, widen(value))));
            SortedTokenTable::write(arena, entries)
        }
        let arena = &mut self.arena;
        let frozen = &mut self.frozen;
        frozen.type_tokens = drain(arena, frozen.type_tokens, &mut self.type_tokens, |id| id);
        frozen.field_slots = drain(arena, frozen.field_slots, &mut self.field_slots, |slot| slot);
        frozen.field_types = drain(arena, frozen.field_types, &mut self.field_types, |id| id);
        frozen.static_fields = drain(arena, frozen.static_fields, &mut self.static_fields, |slot| {
            slot as u32
        });
        frozen.array_prim_kinds = drain(
            arena,
            frozen.array_prim_kinds,
            &mut self.array_prim_kinds,
            |kind| u32::from(kind.code()),
        );
        frozen.enum_widths = drain(arena, frozen.enum_widths, &mut self.enum_widths, u32::from);
        frozen.delegate_invokes = drain(
            arena,
            frozen.delegate_invokes,
            &mut self.delegate_invokes,
            u32::from,
        );
        frozen.md_array_ctors = drain(arena, frozen.md_array_ctors, &mut self.md_array_ctors, u32::from);
        frozen.delegate_ctor_types = drain(
            arena,
            frozen.delegate_ctor_types,
            &mut self.delegate_ctor_types,
            |id| id,
        );
        frozen.intrinsic_type_ids = drain(
            arena,
            frozen.intrinsic_type_ids,
            &mut self.intrinsic_type_ids,
            |id| id,
        );
        frozen.runtime_field_slots = drain(
            arena,
            frozen.runtime_field_slots,
            &mut self.runtime_field_slots,
            |slot| slot,
        );
        frozen.runtime_methods = drain(
            arena,
            frozen.runtime_methods,
            &mut self.runtime_methods,
            |method| method,
        );
        frozen.string_builder_ctors = drain(
            arena,
            frozen.string_builder_ctors,
            &mut self.string_builder_ctors,
            u32::from,
        );
        frozen.list_ctors = drain(arena, frozen.list_ctors, &mut self.list_ctors, u32::from);
        frozen.type_sizes = drain(arena, frozen.type_sizes, &mut self.type_sizes, |size| size);
        frozen.type_ctors = drain(arena, frozen.type_ctors, &mut self.type_ctors, |ctor| ctor);
        frozen.method_attrs = drain(arena, frozen.method_attrs, &mut self.method_attrs, |attrs| {
            attrs
        });
        if !self.member_type_handle.is_empty() {
            let mut records = frozen.member_type_handle.entries_of(arena);
            records.extend(
                core::mem::take(&mut self.member_type_handle)
                    .into_iter()
                    .map(|(key, handle)| (key, (handle >> 32) as u32, handle as u32)),
            );
            frozen.member_type_handle = SortedWideTable::write(arena, records);
        }
        if !self.nullable_underlying.is_empty() {
            let mut records = frozen.nullable_underlying.entries_of(arena);
            records.extend(
                core::mem::take(&mut self.nullable_underlying)
                    .into_iter()
                    .map(|(type_id, handle)| {
                        (u64::from(type_id), (handle >> 32) as u32, handle as u32)
                    }),
            );
            frozen.nullable_underlying = SortedWideTable::write(arena, records);
        }
        if !self.cast_elems.is_empty() {
            let mut records = frozen.cast_elems.entries_of(arena);
            for (handle, elem) in core::mem::take(&mut self.cast_elems) {
                match elem.write_frozen_record(arena) {
                    Some((shape, token)) => {
                        let shape = if matches!(elem, CastElem::Named(_))
                            && self.array_base_names.remove(&handle)
                        {
                            (shape & !0xFF00) | (CAST_LEAF_NAMED_ARRAY_BASE << 8)
                        } else {
                            shape
                        };
                        records.push((handle, shape, token));
                    }
                    None => {
                        self.cast_elems.insert(handle, elem);
                    }
                }
            }
            frozen.cast_elems = SortedWideTable::write(arena, records);
        }
        frozen.catch_type_tags = drain(arena, frozen.catch_type_tags, &mut self.catch_type_tags, |tag| {
            tag
        });
        if !self.finalizers.is_empty() {
            let mut entries = frozen.finalizers.entries_of(arena);
            entries.extend(
                core::mem::take(&mut self.finalizers)
                    .into_iter()
                    .map(|(type_id, method)| (type_id as u64, method)),
            );
            frozen.finalizers = SortedTokenTable::write(arena, entries);
        }
        if !self.cctor_types.is_empty() {
            let mut entries = frozen.cctor_types.entries_of(arena);
            entries.extend(
                core::mem::take(&mut self.cctor_types)
                    .into_iter()
                    .map(|(type_id, cctor)| (u64::from(type_id), cctor)),
            );
            frozen.cctor_types = SortedTokenTable::write(arena, entries);
        }
        if !self.explicit_overrides.is_empty() {
            let mut entries = frozen.explicit_overrides.entries_of(arena);
            let unpacked = core::mem::take(&mut self.explicit_overrides);
            for ((type_id, handle), method) in unpacked {
                match packed_override_key(type_id, handle) {
                    Some(key) => entries.push((key, method)),
                    None => {
                        self.explicit_overrides.insert((type_id, handle), method);
                    }
                }
            }
            frozen.explicit_overrides = SortedTokenTable::write(arena, entries);
        }
    }

    /// Drains every token classification set into its sorted arena presence table.
    fn freeze_token_sets(&mut self) {
        fn drain(
            arena: &mut TableArena,
            set: SortedTokenSet,
            builder: &mut BTreeSet<u64>,
        ) -> SortedTokenSet {
            if builder.is_empty() {
                return set;
            }
            let mut keys = set.entries_of(arena);
            keys.extend(core::mem::take(builder));
            SortedTokenSet::write(arena, keys)
        }
        let arena = &mut self.arena;
        let frozen = &mut self.frozen;
        frozen.delegate_ctors = drain(arena, frozen.delegate_ctors, &mut self.delegate_ctors);
        frozen.enum_wide = drain(arena, frozen.enum_wide, &mut self.enum_wide);
        frozen.enum_flags = drain(arena, frozen.enum_flags, &mut self.enum_flags);
        frozen.object_type_tokens = drain(arena, frozen.object_type_tokens, &mut self.object_type_tokens);
        frozen.string_type_tokens = drain(arena, frozen.string_type_tokens, &mut self.string_type_tokens);
        frozen.value_type_ctors = drain(arena, frozen.value_type_ctors, &mut self.value_type_ctors);
        frozen.enum_unsigned = drain(arena, frozen.enum_unsigned, &mut self.enum_unsigned);
    }

    /// Drains `type_handles` into its dense-by-[`TypeId`] `u64` column.
    fn freeze_type_handles(&mut self) {
        let entries = self.types.len();
        if self.type_handles.is_empty() && self.frozen.type_handles.entries >= entries {
            return;
        }
        let mut values = alloc::vec![0u64; entries];
        for index in 0..self.frozen.type_handles.entries.min(entries) {
            values[index] = self
                .arena
                .read_u64(self.frozen.type_handles.offset + index * 8)
                .unwrap_or(0);
        }
        for (type_id, handle) in core::mem::take(&mut self.type_handles) {
            match values.get_mut(type_id as usize) {
                Some(slot) => *slot = handle,
                None => {
                    self.type_handles.insert(type_id, handle);
                }
            }
        }
        let offset = self.arena.bytes.len();
        for value in &values {
            self.arena.push_u64(*value);
        }
        self.frozen.type_handles = DenseU64Column { offset, entries };
    }

    /// Drains `field_rva_data` into the blob table (payload bytes first, then the records).
    fn freeze_rva_blobs(&mut self) {
        if self.field_rva_data.is_empty() {
            return;
        }
        let mut records = self.frozen.field_rva_data.entries_of(&self.arena);
        records.retain(|(key, ..)| !self.field_rva_data.contains_key(key));
        for (key, blob) in core::mem::take(&mut self.field_rva_data) {
            let payload = self.arena.bytes.len() as u32;
            self.arena.bytes.to_mut().extend_from_slice(&blob);
            records.push((key, payload, blob.len() as u32));
        }
        self.frozen.field_rva_data = SortedBlobTable::write(&mut self.arena, records);
    }

    /// Writes per-type `(u32, u32)` record runs into the arena and returns the dense run column
    /// (packed `(offset + 1) << 32 | count` per type), carrying an earlier column's runs forward.
    fn freeze_runs(
        arena: &mut TableArena,
        old: DenseU64Column,
        runs: Vec<(TypeId, Vec<(u32, u32)>)>,
        entries: usize,
    ) -> DenseU64Column {
        if runs.is_empty() && old.entries >= entries {
            return old;
        }
        let mut packed = alloc::vec![0u64; entries];
        for index in 0..old.entries.min(entries) {
            packed[index] = arena.read_u64(old.offset + index * 8).unwrap_or(0);
        }
        for (type_id, records) in runs {
            let run_offset = arena.bytes.len() as u64;
            for (first, second) in &records {
                arena.push_u32(*first);
                arena.push_u32(*second);
            }
            if let Some(slot) = packed.get_mut(type_id as usize) {
                *slot = ((run_offset + 1) << 32) | records.len() as u64;
            }
        }
        let offset = arena.bytes.len();
        for value in &packed {
            arena.push_u64(*value);
        }
        DenseU64Column { offset, entries }
    }

    /// Drops, before a bake, the byte layout of every class whose fields no pointer can reach.
    ///
    /// A pointer reaches a class's fields only from the address of one of them (`ldflda`, ECMA-335
    /// 6th ed III.4.10), so a class keeps its layout where a body in the image takes the address of
    /// one of its fields or of a field it inherits. A value type keeps its layout, as does a type a
    /// field, a static or a variable is recorded as holding as a struct, and every type keeps its
    /// fields' storage: the interpreter reads a struct through its bytes wherever a pointer reaches
    /// one (the address of a struct variable, of a static, of a boxed value, or the bytes of another
    /// variable read or written as the struct with `ldobj` or `stobj`, III.4.13 and III.4.29), and
    /// `stfld` holds a value at its field's declared storage (III.4.28), with no field's address
    /// taken. A trimmed image's dropped bodies are empty.
    #[cfg(feature = "code-in-place")]
    fn drop_unaddressed_field_offsets(&mut self) {
        if self.field_offsets.is_empty() {
            return;
        }
        let mut addressed: BTreeSet<TypeId> = BTreeSet::new();
        for (id, method) in self.methods.iter().enumerate() {
            let Method::Managed { body, .. } = method else {
                continue;
            };
            let Ok(code) = lamella_cil::decode(body.code()) else {
                continue;
            };
            let asm = self.method_asm(id as MethodId);
            for instruction in &code {
                if let (lamella_cil::Opcode::Ldflda, lamella_cil::Operand::Token(token)) =
                    (instruction.opcode, &instruction.operand)
                {
                    if let Some(owner) = self.field_type(asm, *token) {
                        addressed.insert(owner);
                    }
                }
            }
        }
        let walkable = |type_id: TypeId| {
            let mut current = Some(type_id);
            for _ in 0..=self.types.len() {
                match current {
                    Some(id) if addressed.contains(&id) => return true,
                    Some(id) => current = self.type_base(id),
                    None => return false,
                }
            }
            false
        };
        let mut kept: BTreeSet<TypeId> = self
            .field_offsets
            .keys()
            .copied()
            .filter(|&type_id| self.type_is_value_type(type_id) || walkable(type_id))
            .collect();
        for slot in 0..self.static_field_count() {
            if let Some(FieldStorage::ValueType(held)) = self.static_storage(slot) {
                kept.insert(held);
            }
        }
        for method in 0..self.methods.len() as MethodId {
            let Some((args, locals)) = self.method_slot_kinds(method).map(|(args, locals)| (args.len(), locals.len())) else {
                continue;
            };
            kept.extend((0..args).filter_map(|slot| self.method_arg_struct_type(method, slot)));
            kept.extend((0..locals).filter_map(|slot| self.method_local_struct_type(method, slot)));
        }
        let mut pending: Vec<TypeId> = kept.iter().copied().collect();
        while let Some(owner) = pending.pop() {
            let slots = self.type_field_offsets(owner).map_or(0, |layout| layout.slot_count());
            for slot in 0..slots {
                if let Some(FieldStorage::ValueType(nested)) = self.type_field_storage(owner, slot) {
                    if kept.insert(nested) {
                        pending.push(nested);
                    }
                }
            }
        }
        self.field_offsets.retain(|type_id, _| kept.contains(type_id));
    }

    /// Drains `field_offsets` into one run of words per type, addressed by a sparse table keyed by
    /// [`TypeId`], carrying an earlier table's entries forward on a re-freeze.
    fn freeze_field_offsets(&mut self) {
        if self.field_offsets.is_empty() {
            return;
        }
        let mut records: BTreeMap<u64, (u32, u32)> = self
            .frozen
            .field_offset_runs
            .entries_of(&self.arena)
            .into_iter()
            .map(|(key, offset, words)| (key, (offset, words)))
            .collect();
        for (type_id, run) in core::mem::take(&mut self.field_offsets) {
            let offset = self.arena.bytes.len() as u32;
            for word in run.iter() {
                self.arena.push_u32(*word);
            }
            records.insert(u64::from(type_id), (offset, run.len() as u32));
        }
        self.frozen.field_offset_runs = SortedWideTable::write(
            &mut self.arena,
            records
                .into_iter()
                .map(|(key, (offset, words))| (key, offset, words))
                .collect(),
        );
    }

    fn freeze_field_storage(&mut self) {
        if self.field_storage.is_empty() {
            return;
        }
        let mut records: BTreeMap<u64, (u32, u32)> = self.frozen.field_storage_runs
            .entries_of(&self.arena).into_iter()
            .map(|(key, offset, words)| (key, (offset, words))).collect();
        for (type_id, run) in core::mem::take(&mut self.field_storage) {
            let offset = self.arena.bytes.len() as u32;
            for word in run.iter() {
                self.arena.push_u32(*word);
            }
            records.insert(u64::from(type_id), (offset, run.len() as u32));
        }
        self.frozen.field_storage_runs = SortedWideTable::write(&mut self.arena,
            records.into_iter().map(|(key, (offset, words))| (key, offset, words)).collect());
    }

    /// Drains the slot kinds into the arena: each method's run copied whole, a dense column of the
    /// runs' offsets by [`MethodId`], and the struct types keyed by method and position in the run,
    /// carrying an earlier freeze's entries forward.
    fn freeze_slot_kinds(&mut self) {
        if self.slot_kinds.starts.is_empty() {
            return;
        }
        let table = core::mem::take(&mut self.slot_kinds);
        let old = self.frozen.slot_kind_runs;
        let entries = self.methods.len().max(old.entries).max(table.starts.len());
        let mut runs = alloc::vec![0u32; entries];
        for (method, run) in runs.iter_mut().enumerate().take(old.entries) {
            *run = self.arena.read_u32(old.offset + method * 4).unwrap_or(0);
        }
        let mut struct_types: BTreeMap<u64, u32> =
            self.frozen.slot_struct_types.entries_of(&self.arena).into_iter().collect();
        for (method, run) in runs.iter_mut().enumerate() {
            let Ok(id) = MethodId::try_from(method) else { continue };
            let Some((codes, args, locals)) = table.run(id) else { continue };
            let (Some(bytes), Ok(offset)) =
                (table.bytes.get(codes - 4..codes + args + locals), u32::try_from(self.arena.bytes.len()))
            else {
                continue;
            };
            self.arena.bytes.to_mut().extend_from_slice(bytes);
            *run = offset + 1;
            let (Ok(start), Ok(end)) = (u32::try_from(codes), u32::try_from(codes + args + locals)) else { continue };
            let first = table.struct_types.partition_point(|&(at, _)| at < start);
            for &(at, type_id) in table.struct_types[first..].iter().take_while(|&&(at, _)| at < end) {
                struct_types.insert((u64::from(id) << 32) | u64::from(at - start), type_id);
            }
        }
        let offset = self.arena.bytes.len();
        for run in &runs {
            self.arena.push_u32(*run);
        }
        self.frozen.slot_kind_runs = DenseIdColumn { offset, entries };
        self.frozen.slot_struct_types = SortedTokenTable::write(&mut self.arena, struct_types.into_iter().collect());
    }

    /// Drains `static_storage` into a dense column indexed by static slot, each entry
    /// `(tag << 32) | value` of the slot's [`FieldStorage::words`], carrying an earlier column forward.
    fn freeze_static_storage(&mut self) {
        if self.static_storage.is_empty() {
            return;
        }
        let recorded = core::mem::take(&mut self.static_storage);
        let old = self.frozen.static_storage;
        let entries = self.static_defaults.len().max(old.entries).max(recorded.len());
        let mut words = alloc::vec![0u64; entries];
        for (slot, word) in words.iter_mut().enumerate().take(old.entries) {
            *word = self.arena.read_u64(old.offset + slot * 8).unwrap_or(0);
        }
        for (word, [tag, value]) in words.iter_mut().zip(recorded) {
            if tag != 0 {
                *word = (u64::from(tag) << 32) | u64::from(value);
            }
        }
        let offset = self.arena.bytes.len();
        for word in &words {
            self.arena.push_u64(*word);
        }
        self.frozen.static_storage = DenseU64Column { offset, entries };
    }

    /// Drains `static_slot_types` into a dense column indexed by static slot, carrying an earlier
    /// column forward on a re-freeze. A run reaching past the slots this freeze covers stays in the
    /// builder, which [`Module::type_of_static_slot`] consults after the column.
    fn freeze_static_slot_types(&mut self) {
        if self.static_slot_types.is_empty() {
            return;
        }
        let old = self.frozen.static_slot_types;
        let entries = self.static_defaults.len().max(old.entries);
        let mut owners = alloc::vec![0u32; entries];
        for (slot, owner) in owners.iter_mut().enumerate().take(old.entries) {
            *owner = self.arena.read_u32(old.offset + slot * 4).unwrap_or(0);
        }
        let mut beyond = Vec::new();
        for (start, end, type_id) in core::mem::take(&mut self.static_slot_types) {
            match owners.get_mut(start as usize..end as usize) {
                Some(run) => run.fill(type_id + 1),
                None => beyond.push((start, end, type_id)),
            }
        }
        self.static_slot_types = beyond;
        let offset = self.arena.bytes.len();
        for owner in &owners {
            self.arena.push_u32(*owner);
        }
        self.frozen.static_slot_types = DenseIdColumn { offset, entries };
    }

    /// Drains a dense-id-keyed builder map into a fresh arena column of `entries` values,
    /// carrying an earlier column's values forward (a re-freeze after a delta batch). An id past
    /// `entries` stays in the map (it belongs to a method the next freeze will cover).
    fn freeze_dense_id_column(
        arena: &mut TableArena,
        old: DenseIdColumn,
        map: &mut BTreeMap<u32, u32>,
        entries: usize,
    ) -> DenseIdColumn {
        if map.is_empty() && old.entries >= entries {
            return old;
        }
        let mut values = alloc::vec![0u32; entries];
        for index in 0..old.entries.min(entries) {
            values[index] = arena.read_u32(old.offset + index * 4).unwrap_or(0);
        }
        for (id, value) in core::mem::take(map) {
            match values.get_mut(id as usize) {
                Some(slot) => *slot = value + 1,
                None => {
                    map.insert(id, value);
                }
            }
        }
        let offset = arena.bytes.len();
        for value in &values {
            arena.push_u32(*value);
        }
        DenseIdColumn { offset, entries }
    }

    /// Splits `by_token` into the arena's frozen form: `MethodDef` keys pack into one dense
    /// direct-index column per assembly (their rows are contiguous from 1 -- the census confirms
    /// a column entry per method); everything else (`MemberRef` bindings) sorts into the spill
    /// table. An earlier spill's entries are carried into the rebuilt table, so a second freeze
    /// after a delta batch stays correct.
    fn freeze_by_token(&mut self) {
        if self.by_token.is_empty() {
            return;
        }
        let map = core::mem::take(&mut self.by_token);

        let mut row_extent: BTreeMap<(u8, u32), (u32, u32)> = BTreeMap::new();
        for handle in map.keys() {
            let token = *handle as u32;
            let row = token & Token::MAX_ROW;
            if row != 0 {
                let group = ((*handle >> 32) as u8, token >> 24);
                let (max_row, bound_count) = row_extent.entry(group).or_insert((0, 0));
                *max_row = (*max_row).max(row);
                *bound_count += 1;
            }
        }
        for ((asm, table), (max_row, bound_count)) in &row_extent {
            if *max_row as usize <= (*bound_count as usize) * 4 + 64
                && !self
                    .frozen
                    .token_columns
                    .iter()
                    .any(|column| column.asm == *asm && column.table == *table)
            {
                let offset = self.arena.bytes.len();
                self.arena.bytes.to_mut().resize(offset + *max_row as usize * 4, 0);
                self.frozen.token_columns.push(DenseTokenColumn {
                    asm: *asm,
                    table: *table,
                    rows: *max_row,
                    offset,
                });
            }
        }

        let mut spill: Vec<(u64, u32)> = self.frozen.token_spill.entries_of(&self.arena);
        for (handle, id) in map {
            let token = handle as u32;
            let asm = (handle >> 32) as u8;
            let table = token >> 24;
            let row = token & Token::MAX_ROW;
            if let Some(column) = self.frozen.token_columns.iter().find(|column| {
                column.asm == asm && column.table == table && row >= 1 && row <= column.rows
            }) {
                self.arena
                    .write_u32(column.offset + (row as usize - 1) * 4, id + 1);
                continue;
            }
            spill.push((handle, id));
        }
        self.frozen.token_spill = SortedTokenTable::write(&mut self.arena, spill);
    }

    /// The string an `ldstr` token in assembly `asm` loads, as little-endian UTF-16 bytes
    /// (a flash-pool slice once frozen; [`crate::Heap::alloc_string_le`] consumes it).
    #[must_use]
    pub fn resolve_string_le(&self, asm: u8, token: Token) -> Option<&[u8]> {
        let key = asm_key(asm, token.0);
        self.frozen
            .strings
            .get(&self.arena, key)
            .or_else(|| self.strings.get(&key).map(AsRef::as_ref))
    }

    /// The method with the given id, if it exists.
    #[must_use]
    pub fn method(&self, id: MethodId) -> Option<&Method> {
        self.methods.get(id as usize)
    }

    /// One 16-byte baked type record's words `(base + 1, flags, defaults offset, count)`.
    #[cfg(feature = "code-in-place")]
    fn baked_type_record(&self, type_id: TypeId) -> Option<(u32, u32, u32, u32)> {
        let baked = self.baked.as_ref()?;
        if type_id as usize >= baked.type_count {
            return None;
        }
        let at = baked.type_table + type_id as usize * 16;
        Some((
            self.arena.read_u32(at)?,
            self.arena.read_u32(at + 4)?,
            self.arena.read_u32(at + 8)?,
            self.arena.read_u32(at + 12)?,
        ))
    }

    /// One baked method record, borrowed whole from the image with a single bounds check, if this
    /// module is baked and has one. Its six words are `[kind, argument count, code offset, code
    /// length, exception-clause offset, exception-clause count]`; an intrinsic's record (kind not 0)
    /// holds its registry id and registry-index hint in the code words. The argument count is the low
    /// half of its word, and [`RECORD_TAKES_THIS`], [`RECORD_UNINTERRUPTED`] and [`RECORD_INITIALIZES_CLASS`] are
    /// bits of the high half. Each accessor reads only the words it uses, through [`record_word`].
    #[cfg(feature = "code-in-place")]
    fn baked_method_record(&self, id: MethodId) -> Option<&'static [u8; 24]> {
        let baked = self.baked.as_ref()?;
        if id as usize >= baked.count {
            return None;
        }
        let at = (id as usize).checked_mul(24)?.checked_add(baked.table)?;
        baked.arena_static.get(at..at.checked_add(24)?)?.try_into().ok()
    }

    /// The callable form of `id` -- see [`MethodKind`]. The one method-table accessor the
    /// interpreter's call sites need.
    #[must_use]
    pub fn method_kind(&self, id: MethodId) -> Option<MethodKind> {
        #[cfg(feature = "code-in-place")]
        if let Some(baked) = &self.baked {
            let record = self.baked_method_record(id)?;
            return if record_word(record, 0) == 0 {
                Some(MethodKind::Managed)
            } else if baked.hints_valid {
                crate::intrinsic_registry::intrinsic_at(record_word(record, 3) as u16)
                    .map(MethodKind::Intrinsic)
            } else {
                baked
                    .intrinsic_index
                    .get(id as usize)
                    .and_then(|index| crate::intrinsic_registry::intrinsic_at(*index))
                    .map(MethodKind::Intrinsic)
            };
        }
        match self.methods.get(id as usize)? {
            Method::Managed { .. } => Some(MethodKind::Managed),
            Method::Intrinsic { func, .. } => Some(MethodKind::Intrinsic(*func)),
        }
    }

    /// The stable registry id of the intrinsic `method` is bound to, or `None` if it is managed.
    ///
    /// This is the identity to test a bound intrinsic AGAINST, and [`Module::method_kind`]'s
    /// function pointer is not. An id is derived from the intrinsic's NAME at bind time, so two
    /// intrinsics stay distinguishable however their bodies compile; comparing the pointers does
    /// not, because a build may merge identical code onto one address. Several intrinsics are
    /// deliberately identical -- an identity anchor whose behavior the interpreter supplies has
    /// nothing in its body to differ by -- so for exactly the ones worth telling apart, the
    /// pointers are the least reliable.
    #[must_use]
    #[cfg(any(feature = "bcl", all(test, feature = "code-in-place")))]
    pub(crate) fn intrinsic_id(&self, method: MethodId) -> Option<u32> {
        #[cfg(feature = "code-in-place")]
        if let Some(baked) = &self.baked {
            let record = self.baked_method_record(method)?;
            if record_word(record, 0) == 0 {
                return None;
            }
            let index = if baked.hints_valid {
                record_word(record, 3) as u16
            } else {
                *baked.intrinsic_index.get(method as usize)?
            };
            return crate::intrinsic_registry::id_at(index);
        }
        match self.methods.get(method as usize)? {
            Method::Managed { .. } => None,
            Method::Intrinsic { id, .. } => Some(*id),
        }
    }

    /// How many stack arguments a call to `id` takes.
    #[must_use]
    pub fn method_arg_count(&self, id: MethodId) -> Option<u16> {
        #[cfg(feature = "code-in-place")]
        if self.baked.is_some() {
            return Some(record_word(self.baked_method_record(id)?, 1) as u16);
        }
        self.methods.get(id as usize).map(Method::arg_count)
    }

    /// The decoded body of a managed method (see [`ManagedBody`] for the `code_loading` levels), or
    /// `None` for an intrinsic or unknown method. On the default `on_use` build it decodes lazily on
    /// the first call and caches; under `code-preload` it is a direct read of the resident body.
    /// Absent under `code-in-place`, which never materializes a decoded body -- an in-place consumer
    /// reads [`Module::method_code_bytes`] and [`Module::method_eh_clause`] instead.
    #[must_use]
    #[cfg(not(feature = "code-in-place"))]
    pub fn method_body(&self, id: MethodId) -> Option<&MethodBodyImage> {
        match self.method(id)? {
            Method::Managed { body, .. } => Some(body.image()),
            Method::Intrinsic { .. } => None,
        }
    }

    /// A managed method's DECODED instructions, in whichever way THIS build materializes a body --
    /// borrowed from the cache where there is one, decoded from the resident bytes where there is
    /// not. `None` for an intrinsic or unknown method, and for a body whose bytes do not decode.
    ///
    /// # Why the seam is here and not at the caller
    ///
    /// [`Module::method_body`] exists only under `not(code-in-place)` and
    /// [`Module::method_code_bytes`] only under `code-in-place`, so a consumer that wants
    /// instructions has to pick between them -- and **a cargo feature is not visible to `cfg`
    /// outside the crate that declares it**, so a consumer in another crate cannot make that choice
    /// at all. It can only be made here.
    ///
    /// **Routing every consumer through one accessor is what stops a fourth from having to know.**
    ///
    /// A [`Cow`] rather than an owned `Vec`, so the common build pays nothing: the cached body is
    /// handed back borrowed and only the in-place build allocates. A debugger reading a body is not
    /// a hot path, which is what makes the allocation acceptable where it does happen.
    #[must_use]
    pub fn method_instructions(&self, id: MethodId) -> Option<Cow<'_, [Instruction]>> {
        #[cfg(not(feature = "code-in-place"))]
        {
            self.method_body(id).map(|body| Cow::Borrowed(&body.code[..]))
        }
        #[cfg(feature = "code-in-place")]
        {
            self.method_code_bytes(id)
                .and_then(|code| lamella_cil::decode(code).ok())
                .map(Cow::Owned)
        }
    }

    /// The instruction bytes of a managed method (the `code-in-place` fetch source: decoded one
    /// instruction per step, ip in byte offsets), or `None` for an intrinsic or unknown method.
    ///
    /// Borrowed from the module rather than `'static`. A flash-resident load's bytes do outlive it,
    /// but a RAM-resident one's (a REPL delta) do not, and demanding `'static` here is what obliged
    /// such a load to leak its PE. Where the bytes do outlive the module,
    /// [`Module::method_code_static`] hands them out for keeping; the interpreter reads a RAM body's
    /// bytes here on each step instead.
    #[must_use]
    #[cfg(feature = "code-in-place")]
    pub fn method_code_bytes(&self, id: MethodId) -> Option<&[u8]> {
        if self.baked.is_some() {
            return self.method_code_static(id);
        }
        match self.method(id)? {
            Method::Managed { body, .. } => Some(body.code()),
            Method::Intrinsic { .. } => None,
        }
    }

    /// A managed method's instruction bytes when they outlive this module -- a baked image's, or a
    /// body borrowed from a flash-resident PE -- so a caller may keep them for as long as it runs the
    /// method. `None` for an intrinsic, an unknown method, or a body the module owns in RAM, whose
    /// bytes only [`Module::method_code_bytes`] lends.
    #[must_use]
    #[cfg(feature = "code-in-place")]
    pub fn method_code_static(&self, id: MethodId) -> Option<&'static [u8]> {
        if let Some(baked) = &self.baked {
            let record = self.baked_method_record(id)?;
            if record_word(record, 0) != 0 {
                return None;
            }
            let code_offset = record_word(record, 2) as usize;
            return baked
                .arena_static
                .get(code_offset..code_offset.checked_add(record_word(record, 3) as usize)?);
        }
        match self.method(id)? {
            Method::Managed { body, .. } => body.static_code(),
            Method::Intrinsic { .. } => None,
        }
    }

    /// Exception clause `index` in file order. Regions in a decoded body use
    /// instruction indices. The in-place reader uses byte offsets instead.
    #[must_use]
    #[cfg(not(feature = "code-in-place"))]
    pub fn method_eh_clause(&self, id: MethodId, index: usize) -> Option<EhClause> {
        self.method_body(id)?.handlers.get(index).cloned()
    }

    /// Exception clause `index` of a managed method, in file order, with BYTE-OFFSET regions (directly
    /// comparable to the `code-in-place` byte instruction pointer): one of [`Module::method_eh_count`],
    /// and `None` past them. It needs no memory.
    #[must_use]
    #[cfg(feature = "code-in-place")]
    pub fn method_eh_clause(&self, id: MethodId, index: usize) -> Option<EhClause> {
        if self.baked.is_some() {
            let record = self.baked_method_record(id)?;
            if record_word(record, 0) != 0 || index >= record_word(record, 5) as usize {
                return None;
            }
            return Some(self.decode_baked_eh(record_word(record, 4) as usize + index * 24));
        }
        match self.method(id)? {
            Method::Managed { body, .. } => body.eh().get(index).cloned(),
            Method::Intrinsic { .. } => None,
        }
    }

    /// How many exception clauses a managed method declares, read without materializing them, so a
    /// frame can be sized for its handlers when it is set up. `0` for an intrinsic or unknown method.
    #[must_use]
    #[cfg(feature = "code-in-place")]
    pub fn method_eh_count(&self, id: MethodId) -> usize {
        if self.baked.is_some() {
            return match self.baked_method_record(id) {
                Some(record) if record_word(record, 0) == 0 => record_word(record, 5) as usize,
                _ => 0,
            };
        }
        match self.method(id) {
            Some(Method::Managed { body, .. }) => body.eh().len(),
            _ => 0,
        }
    }

    /// The exception clause that a baked image's 24-byte record at `at` of the arena holds.
    #[cfg(feature = "code-in-place")]
    fn decode_baked_eh(&self, at: usize) -> EhClause {
        let read = |delta: usize| self.arena.read_u32(at + delta).unwrap_or(0);
        EhClause {
            try_range: lamella_cil::InstructionRange {
                start: read(0),
                end: read(4),
            },
            handler_range: lamella_cil::InstructionRange {
                start: read(8),
                end: read(12),
            },
            kind: match read(16) {
                0 => lamella_cil::EhKind::Catch(Token(read(20))),
                1 => lamella_cil::EhKind::Filter {
                    filter_start: read(20),
                },
                3 => lamella_cil::EhKind::Fault,
                _ => lamella_cil::EhKind::Finally,
            },
        }
    }

    /// Eagerly decode every managed method's body, populating the lazy cache up front -- the
    /// **`preload`** level of the `code_loading` knob. Trades RAM (all bodies resident) for speed: no
    /// per-method decode the first time it runs (no runtime decode jitter), suited to a RAM-rich host
    /// or a latency-sensitive target. The default is `on_use` (lazy, see [`Module::method_body`]);
    /// pick `preload` only where the memory is available. Returns how many bodies were decoded.
    pub fn preload_bodies(&self) -> usize {
        #[cfg(not(feature = "code-in-place"))]
        {
            (0..self.methods.len())
                .filter(|&index| self.method_body(index as MethodId).is_some())
                .count()
        }
        #[cfg(feature = "code-in-place")]
        {
            0
        }
    }

    /// Bakes this module into one self-contained little-endian image: header, directory, and
    /// the arena -- with the method table (managed code bytes + byte-form exception clauses,
    /// intrinsics as registry ids), the per-type residue (field-default value trees, base,
    /// flags), the statics, and the scalars appended into the arena first. The image is what a
    /// device flashes; [`Module::from_baked`] boots it with the arena BORROWED in place.
    ///
    /// # Errors
    /// [`BakeError::UnregisteredIntrinsic`] if a bound intrinsic has no registry id.
    #[cfg(feature = "code-in-place")]
    pub fn write_baked(&mut self, entry: Option<MethodId>) -> Result<Vec<u8>, BakeError> {
        self.drop_unaddressed_field_offsets();
        self.freeze();

        let method_count = self.methods.len();
        let mut method_records: Vec<(u32, u32, u32, u32, u32, u32)> =
            Vec::with_capacity(method_count);
        let mut code_ranges: BTreeMap<&[u8], u32> = BTreeMap::new();
        for (id, method) in self.methods.iter().enumerate() {
            match method {
                Method::Managed { body, .. } => {
                    let code = body.code();
                    let code_offset = match code_ranges.get(code) {
                        Some(&shared) => shared,
                        None => {
                            let at = self.arena.bytes.len() as u32;
                            self.arena.bytes.to_mut().extend_from_slice(code);
                            code_ranges.insert(code, at);
                            at
                        }
                    };
                    let eh = body.eh();
                    let eh_offset = self.arena.bytes.len() as u32;
                    for clause in eh {
                        self.arena.push_u32(clause.try_range.start);
                        self.arena.push_u32(clause.try_range.end);
                        self.arena.push_u32(clause.handler_range.start);
                        self.arena.push_u32(clause.handler_range.end);
                        let (kind, payload) = match &clause.kind {
                            lamella_cil::EhKind::Catch(token) => (0, token.0),
                            lamella_cil::EhKind::Filter { filter_start } => (1, *filter_start),
                            lamella_cil::EhKind::Finally => (2, 0),
                            lamella_cil::EhKind::Fault => (3, 0),
                        };
                        self.arena.push_u32(kind);
                        self.arena.push_u32(payload);
                    }
                    method_records.push((
                        0,
                        record_arguments(method),
                        code_offset,
                        code.len() as u32,
                        eh_offset,
                        eh.len() as u32,
                    ));
                }
                Method::Intrinsic { id: intrinsic, .. } => {
                    let hint = crate::intrinsic_registry::intrinsic_index_of(*intrinsic)
                        .ok_or(BakeError::UnregisteredIntrinsic(id as MethodId))?;
                    method_records.push((
                        1,
                        record_arguments(method),
                        *intrinsic,
                        u32::from(hint),
                        0,
                        0,
                    ));
                }
            }
        }
        let method_table = self.arena.bytes.len();
        for (kind, argc, a, b, c, d) in &method_records {
            self.arena.push_u32(*kind);
            self.arena.push_u32(*argc);
            self.arena.push_u32(*a);
            self.arena.push_u32(*b);
            self.arena.push_u32(*c);
            self.arena.push_u32(*d);
        }
        let method_asm = self.arena.bytes.len();
        self.arena.bytes.to_mut().extend_from_slice(&self.method_asm);

        let type_count = self.types.len();
        let mut type_records: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(type_count);
        for info in &self.types {
            let defaults_offset = self.arena.bytes.len() as u32;
            for value in info.field_defaults.iter() {
                encode_value_tree(&mut self.arena, value);
            }
            type_records.push((
                info.base.map_or(0, |base| base + 1),
                u32::from(info.value_type),
                defaults_offset,
                info.field_defaults.len() as u32,
            ));
        }
        let type_table = self.arena.bytes.len();
        for (base, flags, defaults, count) in &type_records {
            self.arena.push_u32(*base);
            self.arena.push_u32(*flags);
            self.arena.push_u32(*defaults);
            self.arena.push_u32(*count);
        }

        let statics = self.arena.bytes.len();
        for value in &self.static_defaults {
            encode_value_tree(&mut self.arena, value);
        }
        let static_ctors = self.arena.bytes.len();
        for ctor in &self.static_ctors {
            self.arena.push_u32(*ctor);
        }

        let mut out = Vec::new();
        out.extend_from_slice(&BAKED_IMAGE_MAGIC[..]);
        out.extend_from_slice(&u32::from(BAKED_IMAGE_FORMAT).to_le_bytes());
        image_push(&mut out, entry.map_or(0, |method| u64::from(method) + 1));
        image_push(&mut out, method_count as u64);
        image_push(&mut out, method_table as u64);
        image_push(&mut out, method_asm as u64);
        image_push(&mut out, type_count as u64);
        image_push(&mut out, type_table as u64);
        image_push(&mut out, self.static_defaults.len() as u64);
        image_push(&mut out, statics as u64);
        image_push(&mut out, self.static_ctors.len() as u64);
        image_push(&mut out, static_ctors as u64);
        image_push(&mut out, self.string_type_id.map_or(0, |id| u64::from(id) + 1));
        image_push(&mut out, self.primitive_int32_token.unwrap_or(0));
        image_push(&mut out, self.primitive_int64_token.unwrap_or(0));
        image_push(&mut out, self.primitive_native_int_token.unwrap_or(0));
        #[cfg(feature = "float")]
        image_push(&mut out, self.primitive_float_token.unwrap_or(0));
        #[cfg(not(feature = "float"))]
        image_push(&mut out, 0);
        image_push(&mut out, crate::intrinsic_registry::registry_fingerprint());
        let mut directory = Vec::new();
        self.frozen.write_directory(&mut directory);
        image_push(&mut out, directory.len() as u64);
        image_push(&mut out, self.arena.bytes.len() as u64);
        image_push(&mut out, image_checksum(&directory, &self.arena.bytes));
        debug_assert_eq!(out.len(), DIRECTORY_START, "the header written is the format's header");
        out.extend_from_slice(&directory);
        out.extend_from_slice(&self.arena.bytes);
        Ok(out)
    }

    /// Boots a module from a baked image, the arena BORROWED from the (flash-resident) bytes:
    /// no loader, no metadata parse, no table construction -- the binding layer costs no RAM.
    /// Returns the module and the image's entry method, if it recorded one.
    ///
    /// # Errors
    /// [`BakeError`] for a non-image, a version mismatch, or an intrinsic id this build lacks.
    #[cfg(feature = "code-in-place")]
    pub fn from_baked(image: &'static [u8]) -> Result<(Module, Option<MethodId>), BakeError> {
        let (words, arena_bytes, frozen) = checked_image(image)?;
        let word = |index: usize| words[index];
        let entry = word(HEADER_ENTRY_INDEX);
        let method_count = word(HEADER_METHOD_COUNT_INDEX) as usize;
        let method_table = word(HEADER_METHOD_TABLE_INDEX) as usize;
        let method_asm = word(HEADER_METHOD_ASM_INDEX) as usize;
        let type_count = word(4) as usize;
        let type_table = word(5) as usize;
        let static_count = word(6) as usize;
        let statics = word(7) as usize;
        let static_ctor_count = word(HEADER_STATIC_CTOR_COUNT_INDEX) as usize;
        let static_ctors_at = word(HEADER_STATIC_CTORS_INDEX) as usize;
        let string_type_id = word(10);
        let primitive_int32 = word(11);
        let primitive_int64 = word(12);
        let primitive_native = word(13);
        let primitive_float = word(14);
        let fingerprint = word(15);
        let arena = TableArena {
            bytes: alloc::borrow::Cow::Borrowed(arena_bytes),
        };

        let hints_valid =
            fingerprint == crate::intrinsic_registry::registry_fingerprint();
        let mut intrinsic_index: Vec<u16> = Vec::new();
        if !hints_valid {
            intrinsic_index.reserve_exact(method_count);
        }
        for index in 0..method_count {
            let at = method_table + index * 24;
            let kind = arena.read_u32(at).ok_or(BakeError::NotAnImage)?;
            if kind == 0 {
                if !hints_valid {
                    intrinsic_index.push(u16::MAX);
                }
            } else if hints_valid {
                let hint = arena.read_u32(at + 12).ok_or(BakeError::NotAnImage)?;
                let id = arena.read_u32(at + 8).ok_or(BakeError::NotAnImage)?;
                if crate::intrinsic_registry::intrinsic_at(hint as u16).is_none() {
                    return Err(BakeError::MissingIntrinsic(id));
                }
            } else {
                let id = arena.read_u32(at + 8).ok_or(BakeError::NotAnImage)?;
                let position = crate::intrinsic_registry::intrinsic_index_of(id)
                    .ok_or(BakeError::MissingIntrinsic(id))?;
                intrinsic_index.push(position);
            }
        }
        let baked = BakedMethods {
            table: method_table,
            count: method_count,
            arena_static: arena_bytes,
            intrinsic_index: intrinsic_index.into_boxed_slice(),
            hints_valid,
            method_asm,
            type_table,
            type_count,
            statics_offset: statics,
            static_count,
        };

        let static_ctor_list: Vec<MethodId> = (0..static_ctor_count)
            .filter_map(|index| arena.read_u32(static_ctors_at + index * 4))
            .collect();
        let module = Module {
            methods: Vec::new(),
            baked: Some(baked),
            arena,
            frozen,
            static_ctors: static_ctor_list,
            string_type_id: string_type_id.checked_sub(1).map(|id| id as u32),
            primitive_int32_token: (primitive_int32 != 0).then_some(primitive_int32),
            primitive_int64_token: (primitive_int64 != 0).then_some(primitive_int64),
            primitive_native_int_token: (primitive_native != 0).then_some(primitive_native),
            #[cfg(feature = "float")]
            primitive_float_token: (primitive_float != 0).then_some(primitive_float),
            ..Module::default()
        };
        #[cfg(not(feature = "float"))]
        let _ = primitive_float;
        let entry = entry.checked_sub(1).map(|method| method as MethodId);
        let mut module = module;
        if let Some(entry) = entry {
            let asm = module.method_asm(entry);
            module.bind_entry_assembly(asm);
            module.bind_entry_method(entry);
        }
        module.baked_first_access_init = module.static_ctors.iter().all(|&cctor| {
            module.method_type(cctor).and_then(|type_id| module.cctor_of_type(type_id)) == Some(cctor)
        });
        Ok((module, entry))
    }

    /// Marks the methods and types the program can actually reach, for the bake-time trim:
    /// a worklist from `entry` and every static constructor, decoding each reached body and
    /// following its tokens. Reachable TYPES pull their vtable targets, signature-dispatch
    /// targets, and finalizer (runtime dispatch is type-driven). Runs on a LIVE (pre-freeze) module,
    /// where every binding is still in its builder.
    ///
    /// A type that a lookup of members can be asked about is a REFLECTION ROOT: one named by `ldtoken`
    /// (C# `typeof`), and the base classes of each. A root keeps the members that the lookups reached
    /// hand out ([`crate::intrinsic_registry::MemberLookups`]), so that `Type.GetMethod` and `Invoke`
    /// over it work after the trim. Where the program's code or a library's calls `Object.GetType` and a
    /// lookup, itself or through what it calls of the class library, each kept type that the program or a
    /// library declares is a root of that lookup too. A `typeof` that only asks which type it is, as in
    /// `type == typeof(string)`, makes no root of a class library's type ([`Self::note_typeof`]). The
    /// types that the members handed out name in their signatures are kept too, by their records; one
    /// that reflection makes a box of, a field's type or a result's, with what dispatches on the box.
    /// Where the walk reaches `Activator.CreateInstance`, each type that a `typeof` names keeps its public
    /// constructor without parameters, and where that code calls it, each that the program or a library
    /// declares.
    ///
    /// A class whose values the runtime makes and no code names -- `System.RuntimeType`, the class
    /// a `Type` value dispatches as, `System.Reflection.RuntimeAssembly`, an assembly value's, and
    /// `System.Array`, every array's -- is kept by its call sites instead: once the module can hold such
    /// a value, each reached virtual call site keeps the body that value dispatches to there. An
    /// exception the runtime raises by itself is one more case. It dispatches as `System.Exception`,
    /// which is kept so from the first handler the walk reaches; and once the program can ask an object
    /// its type, the records of the raised exceptions' own classes are kept too, without a body, because
    /// no call reaches one through such an exception.
    ///
    /// The returned sets are `(methods, types, ldstr string keys)` to keep.
    #[cfg(feature = "code-in-place")]
    #[must_use]
    pub fn reachable_set(&self, entry: Option<MethodId>) -> (Vec<bool>, Vec<bool>, BTreeSet<u64>) {
        let mut keep_method = alloc::vec![false; self.methods.len()];
        let mut keep_type = alloc::vec![false; self.types.len()];
        let mut reflected = alloc::vec![false; self.types.len()];
        let mut strings: BTreeSet<u64> = BTreeSet::new();
        let mut queue: Vec<MethodId> = Vec::new();

        let push = |method: MethodId, keep: &mut Vec<bool>, queue: &mut Vec<MethodId>| {
            if let Some(slot) = keep.get_mut(method as usize) {
                if !*slot {
                    *slot = true;
                    queue.push(method);
                }
            }
        };
        let keep_members = |root: TypeId, lookups: MemberLookups, keep: &mut Vec<bool>, queue: &mut Vec<MethodId>| {
            let Some(handle) = self.type_handles.get(&root) else {
                return;
            };
            for member in self.listed_methods(*handle) {
                if lookups.find_method(self.member_name(member)) {
                    if let Some(id) = self.resolve_by_handle(member) {
                        push(id, keep, queue);
                    }
                }
            }
        };
        let mut roots: Vec<TypeId> = Vec::new();
        let mut lookups = MemberLookups::NONE;
        const CREATE_INSTANCE: u32 = crate::intrinsic_registry::intrinsic_id("activator_create_instance");
        let mut makes_instances = false;
        let mut made: Vec<MethodId> = Vec::new();
        const FIELD_READERS: [u32; 2] = [
            crate::intrinsic_registry::intrinsic_id("field_get_value"),
            crate::intrinsic_registry::intrinsic_id("field_get_raw_constant"),
        ];
        const METHOD_INVOKE: u32 = crate::intrinsic_registry::intrinsic_id("method_invoke");
        let mut boxes = BoxedByReflection::default();
        let declared = |type_id: TypeId| {
            self.type_handles.get(&type_id).is_some_and(|handle| {
                handle >> 32 != 0 && !self.reflect_types.get(handle).is_some_and(|known| known.constructed_generic)
            })
        };
        let mut asked = alloc::vec![false; self.methods.len()];
        let ask = |method: MethodId, asked: &mut Vec<bool>, keep: &[bool], queue: &mut Vec<MethodId>| {
            if let Some(slot) = asked.get_mut(method as usize) {
                if !core::mem::replace(slot, true) && keep.get(method as usize) == Some(&true) {
                    queue.push(method);
                }
            }
        };
        let mut asked_lookups = MemberLookups::NONE;
        let mut asks_objects = false;
        let mut asked_instances = false;
        let mut made_of_objects: Vec<MethodId> = Vec::new();
        let mut object_roots: BTreeSet<TypeId> = BTreeSet::new();
        let mut object_queue: Vec<TypeId> = Vec::new();
        if let Some(entry) = entry {
            push(entry, &mut keep_method, &mut queue);
        }
        for &ctor in &self.static_ctors {
            push(ctor, &mut keep_method, &mut queue);
        }
        for door in self.runtime_method_roots() {
            push(door, &mut keep_method, &mut queue);
        }
        let mut type_queue: Vec<(TypeId, bool)> = Vec::new();
        // The attributes that no reached code can read yet, or whose target is not kept yet, each with its target.
        let mut reads_attributes = false;
        let mut attributes: Vec<(u64, AttributeRecord<'_>)> = self
            .field_rva_data
            .iter()
            .filter(|(key, _)| *key & ATTRIBUTES_OF != 0)
            .flat_map(|(key, bytes)| attributes_in(bytes).map(move |each| (key & !ATTRIBUTES_OF, each)))
            .collect();

        let mut overrides_by_site: BTreeMap<u64, Vec<(TypeId, MethodId)>> = BTreeMap::new();
        let mut overrides_by_type: BTreeMap<TypeId, Vec<(u64, MethodId)>> = BTreeMap::new();
        for (&(type_id, site), &body) in &self.explicit_overrides {
            overrides_by_site.entry(site).or_default().push((type_id, body));
            overrides_by_type.entry(type_id).or_default().push((site, body));
        }
        let array_type = self.intrinsic_type_id(IntrinsicType::Array);
        let mut reached_sites: BTreeSet<u64> = BTreeSet::new();
        let mut reached_keys: BTreeSet<u32> = BTreeSet::new();
        let mut refused_by_key: BTreeMap<u32, Vec<MethodId>> = BTreeMap::new();

        const TYPE_VALUE_PRODUCERS: [u32; 7] = [
            crate::intrinsic_registry::intrinsic_id("object_get_type"),
            crate::intrinsic_registry::intrinsic_id("type_from_handle"),
            crate::intrinsic_registry::intrinsic_id("member_get_type"),
            crate::intrinsic_registry::intrinsic_id("member_declaring_type"),
            crate::intrinsic_registry::intrinsic_id("method_parameter_type"),
            crate::intrinsic_registry::intrinsic_id("assembly_get_type"),
            crate::intrinsic_registry::intrinsic_id("assembly_get_types"),
        ];
        struct RuntimeClass {
            class: TypeId,
            base: Option<TypeId>,
            producers: &'static [u32],
            /// Whether a handler makes a value of it reachable: an exception the runtime raised.
            caught: bool,
            live: bool,
        }
        let mut runtime_classes: Vec<RuntimeClass> = self
            .intrinsic_type_id(IntrinsicType::RuntimeType)
            .map(|class| RuntimeClass {
                class,
                base: self.type_base(class),
                producers: &TYPE_VALUE_PRODUCERS,
                caught: false,
                live: false,
            })
            .into_iter()
            .collect();
        for (name, producers, with_base) in [
            ("System.Reflection.RuntimeAssembly", &crate::intrinsic_registry::ASSEMBLY_VALUE_PRODUCERS[..], true),
            ("System.Reflection.Module", &crate::intrinsic_registry::MODULE_VALUE_PRODUCERS[..], false),
        ] {
            if let Some(class) = self.type_handle_by_name(name).and_then(|handle| self.type_id_by_handle(handle)) {
                runtime_classes.push(RuntimeClass {
                    class,
                    base: if with_base { self.type_base(class) } else { None },
                    producers,
                    caught: false,
                    live: false,
                });
            }
        }
        if let Some(class) = self.intrinsic_type_id(IntrinsicType::Exception) {
            runtime_classes.push(RuntimeClass { class, base: None, producers: &[], caught: true, live: false });
        }
        const FIELD_AT: [u32; 1] = [crate::intrinsic_registry::intrinsic_id("value_type_field_at")];
        let numbers: BTreeSet<TypeId> = self
            .types
            .iter()
            .filter(|info| info.value_type)
            .flat_map(|info| info.field_defaults.iter())
            .filter_map(|field| self.type_id_by_handle(crate::intrinsics::scalar_box(self, field)?))
            .collect();
        for class in numbers {
            runtime_classes.push(RuntimeClass { class, base: None, producers: &FIELD_AT, caught: false, live: false });
        }
        let mut records: BTreeSet<TypeId> = BTreeSet::new();
        if let Some(class) = array_type {
            runtime_classes.push(RuntimeClass { class, base: None, producers: &[], caught: false, live: true });
            records.insert(class);
        }
        const OBJECT_GET_TYPE: u32 = crate::intrinsic_registry::intrinsic_id("object_get_type");
        let mut raised_classes_kept = false;
        let mut virtual_sites: Vec<(u8, Token)> = Vec::new();
        let wake = |runtime: &mut RuntimeClass,
                    records: &mut BTreeSet<TypeId>,
                    keep_method: &mut Vec<bool>,
                    queue: &mut Vec<MethodId>,
                    sites: &[(u8, Token)]| {
            runtime.live = true;
            let mut class = Some(runtime.class);
            while let Some(type_id) = class.filter(|&type_id| records.insert(type_id)) {
                class = self.type_base(type_id);
            }
            for &(asm, token) in sites {
                if let Some(body) = self.dispatch_target_for(runtime.class, asm, token) {
                    push(body, keep_method, queue);
                }
            }
        };

        loop {
            while let Some(type_id) = object_queue.pop() {
                if object_roots.insert(type_id) {
                    type_queue.push((type_id, false));
                    keep_members(type_id, asked_lookups, &mut keep_method, &mut queue);
                    object_queue.extend(self.type_base(type_id));
                }
            }
            if queue.is_empty() && type_queue.is_empty() {
                self.add_signature_types(lookups, boxes, &keep_method, &keep_type, &mut records, &mut type_queue);
                if reads_attributes {
                    attributes.retain(|(target, attribute)| {
                        let kept = self.keeps_attribute_target(*target, &keep_method, |type_id| {
                            keep_type.get(type_id as usize) == Some(&true) || records.contains(&type_id)
                        });
                        if kept {
                            push(attribute.ctor, &mut keep_method, &mut queue);
                            type_queue.push((attribute.type_id, false));
                            let mut arguments = attribute.arguments;
                            for _ in 0..arguments.word().unwrap_or(0) {
                                self.types_of_attribute_value(&mut arguments, &mut type_queue);
                            }
                            while let Some(member) = arguments.word() {
                                if member & 1 != 0 {
                                    push(member >> 1, &mut keep_method, &mut queue);
                                }
                                self.types_of_attribute_value(&mut arguments, &mut type_queue);
                            }
                            let named = type_queue.iter().filter(|(_, as_reflection_root)| *as_reflection_root);
                            made.extend(named.filter_map(|(type_id, _)| self.type_ctors.get(self.type_handles.get(type_id)?)));
                        }
                        !kept
                    });
                }
                if type_queue.is_empty() && queue.is_empty() {
                    break;
                }
            }
            while let Some((type_id, as_reflection_root)) = type_queue.pop() {
                let index = type_id as usize;
                let first_visit = matches!(keep_type.get(index), Some(false));
                if let Some(slot) = keep_type.get_mut(index) {
                    *slot = true;
                }
                let promote =
                    as_reflection_root && matches!(reflected.get(index), Some(false));
                if !(first_visit || promote) {
                    continue;
                }
                if promote {
                    if let Some(slot) = reflected.get_mut(index) {
                        *slot = true;
                    }
                }
                if first_visit && declared(type_id) {
                    let ctor = self.type_handles.get(&type_id).and_then(|handle| self.type_ctors.get(handle));
                    made_of_objects.extend(ctor.copied());
                    if asks_objects && !asked_lookups.is_none() {
                        object_queue.push(type_id);
                    }
                }
                if first_visit {
                    for runtime in runtime_classes.iter_mut() {
                        if !runtime.live && runtime.base == Some(type_id) {
                            wake(runtime, &mut records, &mut keep_method, &mut queue, &virtual_sites);
                        }
                    }
                }
                if let Some(info) = self.types.get(index) {
                    if first_visit {
                        // A constructed structure can have declared field types without byte offsets.
                        for slot in 0..info.field_defaults.len() {
                            if let Some(FieldStorage::ValueType(nested)) = self.type_field_storage(type_id, slot) {
                                type_queue.push((nested, false));
                            }
                        }
                        for &target in info.vtable.iter() {
                            push(target, &mut keep_method, &mut queue);
                        }
                        for (&key, &target) in &info.sig_methods {
                            if !reached_keys.contains(&key) && self.is_refused_body(target) {
                                refused_by_key.entry(key).or_default().push(target);
                            } else {
                                push(target, &mut keep_method, &mut queue);
                            }
                        }
                        for &target in info.sig_methods_nonvirtual.values() {
                            push(target, &mut keep_method, &mut queue);
                        }
                        if let Some(base) = info.base {
                            type_queue.push((base, as_reflection_root));
                        }
                        for &interface in &info.interfaces {
                            type_queue.push((interface, false));
                        }
                        if let Some(finalizer) = self.finalizers.get(&type_id).copied() {
                            push(finalizer, &mut keep_method, &mut queue);
                        }
                        for &(site, body) in overrides_by_type.get(&type_id).into_iter().flatten() {
                            if reached_sites.contains(&site) {
                                push(body, &mut keep_method, &mut queue);
                            }
                        }
                    }
                }
                if promote {
                    if !first_visit {
                        if let Some(base) = self.types.get(index).and_then(|info| info.base) {
                            type_queue.push((base, true));
                        }
                    }
                    roots.push(type_id);
                    keep_members(type_id, lookups, &mut keep_method, &mut queue);
                }
            }

            for (constructors, kept) in [(&mut made, makes_instances), (&mut made_of_objects, asked_instances)] {
                if kept {
                    for ctor in constructors.drain(..) {
                        push(ctor, &mut keep_method, &mut queue);
                    }
                }
            }
            let Some(method) = queue.pop() else { continue };
            let asks = self.method_asm(method) != 0 || asked.get(method as usize) == Some(&true);
            if let Some(type_id) = self.method_type.get(&method).copied() {
                type_queue.push((type_id, false));
            }
            if let Some(Method::Intrinsic { id, .. }) = self.methods.get(method as usize) {
                let reached = lookups.with(*id);
                if reached != lookups {
                    lookups = reached;
                    for &root in &roots {
                        keep_members(root, lookups, &mut keep_method, &mut queue);
                    }
                }
                makes_instances |= *id == CREATE_INSTANCE;
                if asks {
                    asked_instances |= *id == CREATE_INSTANCE;
                    asks_objects |= *id == OBJECT_GET_TYPE;
                    let wanted = asked_lookups.with(*id);
                    if wanted != asked_lookups {
                        asked_lookups = wanted;
                        for &root in &object_roots {
                            keep_members(root, asked_lookups, &mut keep_method, &mut queue);
                        }
                    }
                    if asks_objects && !asked_lookups.is_none() {
                        let kept = (0..).zip(keep_type.iter()).filter(|(_, kept)| **kept).map(|(type_id, _)| type_id);
                        object_queue.extend(kept.filter(|type_id| declared(*type_id)));
                    }
                }
                reads_attributes |= crate::intrinsic_registry::ATTRIBUTE_READERS.contains(id);
                boxes.fields |= FIELD_READERS.contains(id);
                boxes.results |= *id == METHOD_INVOKE;
                for runtime in runtime_classes.iter_mut() {
                    if !runtime.live && runtime.producers.contains(id) {
                        wake(runtime, &mut records, &mut keep_method, &mut queue, &virtual_sites);
                    }
                }
                if *id == OBJECT_GET_TYPE && !raised_classes_kept {
                    raised_classes_kept = true;
                    for chain in crate::RAISED_EXCEPTIONS {
                        let mut class = chain
                            .first()
                            .and_then(|name| self.type_handle_by_name(name))
                            .and_then(|handle| self.type_id_by_handle(handle));
                        while let Some(type_id) = class {
                            if !records.insert(type_id) {
                                break;
                            }
                            class = self.type_base(type_id);
                        }
                    }
                }
            }
            if let Some((args, locals)) = self.method_slot_kinds(method) {
                let (args, locals) = (args.len(), locals.len());
                for slot in 0..args {
                    if let Some(declared) = self.method_arg_struct_type(method, slot) {
                        type_queue.push((declared, false));
                    }
                }
                for slot in 0..locals {
                    if let Some(declared) = self.method_local_struct_type(method, slot) {
                        type_queue.push((declared, false));
                    }
                }
            }
            let asm = self.method_asm(method);
            let Some(Method::Managed { body, .. }) = self.methods.get(method as usize) else {
                continue;
            };
            let Ok(code) = lamella_cil::decode(body.code()) else {
                continue;
            };
            for clause in body.eh() {
                if let lamella_cil::EhKind::Catch(token) = clause.kind {
                    if let Some(type_id) = self.type_id_by_handle(asm_key(asm, token.0)) {
                        type_queue.push((type_id, false));
                    }
                }
                if matches!(clause.kind, lamella_cil::EhKind::Catch(_) | lamella_cil::EhKind::Filter { .. }) {
                    for runtime in runtime_classes.iter_mut().filter(|runtime| runtime.caught && !runtime.live) {
                        wake(runtime, &mut records, &mut keep_method, &mut queue, &virtual_sites);
                    }
                }
            }
            for instruction in &code {
                let lamella_cil::Operand::Token(token) = instruction.operand else {
                    continue;
                };
                use lamella_cil::Opcode;
                match instruction.opcode {
                    Opcode::Call
                    | Opcode::Callvirt
                    | Opcode::Newobj
                    | Opcode::Jmp
                    | Opcode::Ldftn
                    | Opcode::Ldvirtftn => {
                        if asks {
                            let target = self.resolve(asm, token);
                            let by_class = matches!(instruction.opcode, Opcode::Callvirt | Opcode::Ldvirtftn);
                            let classes = runtime_classes.iter().filter(|_| by_class);
                            let bodies = classes.filter_map(|each| self.dispatch_target_for(each.class, asm, token));
                            for body in target.into_iter().chain(bodies) {
                                ask(body, &mut asked, &keep_method, &mut queue);
                            }
                        }
                        if let Some(target) = self.resolve(asm, token) {
                            push(target, &mut keep_method, &mut queue);
                        }
                        if instruction.opcode == Opcode::Newobj && self.is_delegate_ctor(asm, token) {
                            if let Some(type_id) = self.delegate_ctor_type(asm, token) {
                                type_queue.push((type_id, false));
                            }
                        }
                        // A rectangular-array constructor carries the allocated element's type.
                        // Keep it even when the array is empty and no element is constructed.
                        if instruction.opcode == Opcode::Newobj {
                            if let Some(type_id) = self.cast_elem(asm_key(asm, token.0))
                                .and_then(|shape| self.array_shape_element(&shape))
                            {
                                type_queue.push((type_id, false));
                            }
                        }
                        if matches!(instruction.opcode, Opcode::Callvirt | Opcode::Ldvirtftn)
                            && reached_sites.insert(asm_key(asm, token.0))
                        {
                            let site = asm_key(asm, token.0);
                            for &(type_id, body) in overrides_by_site.get(&site).into_iter().flatten() {
                                let type_kept = keep_type.get(type_id as usize).copied().unwrap_or(false);
                                if type_kept || Some(type_id) == array_type {
                                    push(body, &mut keep_method, &mut queue);
                                }
                            }
                            if let Some((key, _)) = self.call_target(asm, token) {
                                if reached_keys.insert(key) {
                                    for refused in refused_by_key.remove(&key).into_iter().flatten() {
                                        push(refused, &mut keep_method, &mut queue);
                                    }
                                }
                            }
                            virtual_sites.push((asm, token));
                            for runtime in runtime_classes.iter().filter(|runtime| runtime.live) {
                                if let Some(body) = self.dispatch_target_for(runtime.class, asm, token) {
                                    push(body, &mut keep_method, &mut queue);
                                }
                            }
                        }
                    }
                    Opcode::Ldstr => {
                        strings.insert(asm_key(asm, token.0));
                    }
                    Opcode::Ldtoken => {
                        if let Some(type_id) = self.type_id_of(asm, token) {
                            let handle = self.type_handles.get(&type_id);
                            let only_named = self.typeofs.get(&asm_key(asm, token.0)) == Some(&false)
                                && handle.is_some_and(|handle| handle >> 32 == 0);
                            type_queue.push((type_id, !only_named));
                            made.extend(handle.and_then(|handle| self.type_ctors.get(handle)).copied());
                        }
                        let shape = self.cast_elem(asm_key(asm, token.0));
                        if let Some(type_id) = shape.as_ref().and_then(|shape| self.array_shape_element(shape)) {
                            type_queue.push((type_id, false));
                        }
                        if let Some(type_id) = shape.as_ref().and_then(|shape| self.shape_leaf_type(shape)) {
                            records.insert(type_id);
                        }
                    }
                    Opcode::Ldfld
                    | Opcode::Stfld
                    | Opcode::Ldflda
                    | Opcode::Ldsfld
                    | Opcode::Stsfld
                    | Opcode::Ldsflda => {
                        if let Some(type_id) = self.field_type(asm, token) {
                            type_queue.push((type_id, false));
                        }
                        if matches!(instruction.opcode, Opcode::Ldsfld | Opcode::Stsfld | Opcode::Ldsflda)
                            && let Some(FieldStorage::ValueType(declared)) =
                                self.static_field_slot(asm, token).and_then(|slot| self.static_storage(slot))
                        {
                            type_queue.push((declared, false));
                        }
                    }
                    Opcode::Box
                    | Opcode::Unbox
                    | Opcode::UnboxAny
                    | Opcode::Castclass
                    | Opcode::Isinst
                    | Opcode::Constrained
                    | Opcode::Initobj
                    | Opcode::Newarr
                    | Opcode::Cpobj
                    | Opcode::Ldobj
                    | Opcode::Stobj => {
                        if let Some(type_id) = self.type_id_of(asm, token) {
                            type_queue.push((type_id, false));
                        }
                        if let Some(type_id) = self
                            .cast_elem(asm_key(asm, token.0))
                            .and_then(|shape| self.array_shape_element(&shape))
                        {
                            type_queue.push((type_id, false));
                        }
                    }
                    _ => {}
                }
            }
        }
        for type_id in records {
            if let Some(slot) = keep_type.get_mut(type_id as usize) {
                *slot = true;
            }
        }
        (keep_method, keep_type, strings)
    }

    /// Adds the types that the signatures of the members handed out name ([`Self::reachable_set`]): those of the
    /// fields, if `lookups` find fields, and of the kept methods that they find, of each kept type. A value type that
    /// reflection makes a box of, by `boxes`, goes to `type_queue`, for what dispatches on the box has to be kept
    /// with it; any other goes to `records` with its base classes, unless it is kept already.
    #[cfg(feature = "code-in-place")]
    fn add_signature_types(
        &self,
        lookups: MemberLookups,
        boxes: BoxedByReflection,
        keep_method: &[bool],
        keep_type: &[bool],
        records: &mut BTreeSet<TypeId>,
        type_queue: &mut Vec<(TypeId, bool)>,
    ) {
        if lookups.is_none() {
            return;
        }
        let kept = |type_id: TypeId| keep_type.get(type_id as usize).copied().unwrap_or(false);
        let mut pending: Vec<TypeId> = (0..self.types.len() as TypeId).filter(|type_id| kept(*type_id)).collect();
        pending.extend(records.iter().filter(|type_id| !kept(**type_id)));
        while let Some(type_id) = pending.pop() {
            let Some(handle) = self.type_handles.get(&type_id) else {
                continue;
            };
            let fields = self.type_fields.get(handle).into_iter().flatten().map(|field| (field.handle, boxes.fields));
            let fields = fields.filter(|_| lookups.any_of(MemberLookups::FIELDS));
            let methods = self.listed_methods(*handle).filter(|&member| {
                lookups.find_method(self.member_name(member))
                    && self.resolve_by_handle(member).is_none_or(|id| keep_method.get(id as usize) == Some(&true))
            });
            for (member, boxed) in fields.chain(methods.map(|member| (member, boxes.results))) {
                let own = self.member_type_handle.get(&member).map(|named| (*named, boxed));
                let parameters = self.method_params.get(&member).into_iter().flatten();
                for (named, boxed) in own.into_iter().chain(parameters.map(|each| (each.type_handle, false))) {
                    let Some(named) = self.type_behind(named).filter(|named| !kept(*named)) else {
                        continue;
                    };
                    if boxed && self.type_is_value_type(named) {
                        type_queue.push((named, false));
                        continue;
                    }
                    let mut class = Some(named);
                    while let Some(type_id) = class.filter(|&type_id| !kept(type_id) && records.insert(type_id)) {
                        pending.push(type_id);
                        class = self.type_base(type_id);
                    }
                }
            }
        }
    }

    /// Whether an attribute's target is in the image that the walk makes: a type that is kept, a method that is kept, and
    /// each other member, assembly or module of the program and its libraries. Of the class library's members only its
    /// methods are asked for, because a program holds one of them where it keeps it.
    #[cfg(feature = "code-in-place")]
    fn keeps_attribute_target(&self, target: u64, keep_method: &[bool], kept: impl Fn(TypeId) -> bool) -> bool {
        // A parameter's attributes go with its method (`param_attr_key`).
        let member = target & ((1 << 40) - 1);
        if let Some(type_id) = self.type_id_by_handle(member) {
            return kept(type_id);
        }
        match self.resolve_by_handle(member) {
            Some(method) => keep_method.get(method as usize) == Some(&true),
            None => member >> 32 != 0,
        }
    }

    /// The type that a handle names, or for an array or a pointer the type of its innermost elements.
    #[cfg(feature = "code-in-place")]
    fn type_behind(&self, handle: u64) -> Option<TypeId> {
        self.type_id_by_handle(handle).or_else(|| {
            let shape = crate::intrinsics::type_shape(self, handle)?;
            self.array_shape_element(&shape).or_else(|| self.shape_leaf_type(&shape))
        })
    }

    /// The types that the next value of an attribute's record names. A program can ask one that it gets as a `Type` for
    /// its members, as one that it names itself.
    #[cfg(feature = "code-in-place")]
    fn types_of_attribute_value(&self, words: &mut Words<'_>, out: &mut Vec<(TypeId, bool)>) -> Option<()> {
        use attribute_value::{ARRAY, BOXED, DOUBLE, INT, LONG, SINGLE, TEXT, TYPE};
        let head = words.word()?;
        let (kind, count) = (head & 0xFF, head >> 8);
        match kind {
            TYPE => out.extend(self.type_behind(words.long()?).map(|type_id| (type_id, true))),
            BOXED | ARRAY => {
                let element = CastElem::from_frozen_record(words.word()?, words.word()?)?;
                out.extend(crate::intrinsics::element_type(self, &element).map(|type_id| (type_id, false)));
                for _ in 0..if kind == BOXED { 1 } else { count } {
                    self.types_of_attribute_value(words, out)?;
                }
            }
            _ => {
                let behind = match kind {
                    INT | SINGLE => 1,
                    LONG | DOUBLE => 2,
                    TEXT => count.div_ceil(2),
                    _ => 0,
                };
                for _ in 0..behind {
                    words.word()?;
                }
            }
        }
        Some(())
    }

    /// The handles of the methods and the constructors that are recorded for reflection of the type whose handle
    /// is `type_handle`.
    #[cfg(feature = "code-in-place")]
    fn listed_methods(&self, type_handle: u64) -> impl Iterator<Item = u64> + '_ {
        let methods = self.type_methods.get(&type_handle).into_iter().flatten().map(|method| method.handle);
        methods.chain(self.type_ctors_list.get(&type_handle).into_iter().flatten().map(|&(member, _)| member))
    }

    /// The name that is recorded of the method whose handle is `member`, empty where none is.
    #[cfg(feature = "code-in-place")]
    fn member_name(&self, member: u64) -> &str {
        self.type_names.get(&member).map_or("", String::as_str)
    }

    /// The method a `callvirt` of `token`, in the code of assembly `asm`, dispatches to when its receiver is
    /// an instance of `class`, by the rule the interpreter dispatches with.
    #[must_use]
    pub fn dispatch_target_for(&self, class: TypeId, asm: u8, token: Token) -> Option<MethodId> {
        let static_method = self.resolve(asm, token);
        let sig_key = self.call_target(asm, token).map(|(key, _)| key);
        let explicit_override = self.explicit_override(asm, class, token);
        crate::interp::resolve_callvirt(self, static_method, sig_key, Some(class), explicit_override)
    }

    /// Whether `method` is nothing but a call through a token the loader marked as unlowered, which is
    /// the body it gives a method whose lowering it refused: running it raises what the refusal says.
    #[cfg(feature = "code-in-place")]
    fn is_refused_body(&self, method: MethodId) -> bool {
        let Some(Method::Managed { body, .. }) = self.methods.get(method as usize) else {
            return false;
        };
        let Ok(code) = lamella_cil::decode(body.code()) else {
            return false;
        };
        match code.as_slice() {
            [call, ret] if call.opcode == lamella_cil::Opcode::Call && ret.opcode == lamella_cil::Opcode::Ret => {
                matches!(call.operand, lamella_cil::Operand::Token(token)
                    if self.is_unlowered_generic(self.method_asm(method), token))
            }
            _ => false,
        }
    }

    /// The named element type reached through an array, pointer or vector-interface shape.
    #[cfg(feature = "code-in-place")]
    fn array_shape_element(&self, shape: &CastElem) -> Option<TypeId> {
        match shape {
            CastElem::Array(element) | CastElem::MdArray { element, .. }
            | CastElem::VectorInterface(element) | CastElem::Pointer(element) => match element.as_ref() {
                CastElem::Named(handle) => self.type_id_by_handle(*handle),
                deeper => self.array_shape_element(deeper),
            },
            _ => None,
        }
    }

    /// The type an array, pointer or vector-interface shape ends in, the class library's definition of one
    /// where the shape names it without a token.
    #[cfg(feature = "code-in-place")]
    fn shape_leaf_type(&self, shape: &CastElem) -> Option<TypeId> {
        let mut leaf = shape;
        while let CastElem::Array(element)
        | CastElem::MdArray { element, .. }
        | CastElem::VectorInterface(element)
        | CastElem::Pointer(element) = leaf
        {
            leaf = element;
        }
        crate::intrinsics::element_handle(self, leaf).and_then(|handle| self.type_id_by_handle(handle))
    }

    /// Checks every kept managed body against THIS build's capability profile (the baking
    /// build is compiled with the target's features, so its `cfg` set IS the profile): an
    /// opcode a feature gate traps on, or a reachable call token that resolves to nothing
    /// (an intrinsic the profile compiles out), is reported as a [`ProfileViolation`] with
    /// the method named where debug names are on. Empty means the image will not hit a
    /// profile trap the workstation could have caught -- the "runs on interpreter-P means
    /// runs on device-P" guarantee, enforced at bake.
    #[cfg(feature = "code-in-place")]
    #[must_use]
    pub fn validate_profile(&self, keep: Option<&[bool]>) -> Vec<ProfileViolation> {
        let mut violations = Vec::new();
        for (id, method) in self.methods.iter().enumerate() {
            if keep.is_some_and(|keep| !keep.get(id).copied().unwrap_or(false)) {
                continue;
            }
            let Method::Managed { body, .. } = method else {
                continue;
            };
            let method = id as MethodId;
            let name = || self.method_name(method).map(String::from);
            let asm = self.method_asm(method);
            if !cfg!(feature = "exceptions") && !body.eh().is_empty() {
                violations.push(ProfileViolation::UnsupportedOpcode {
                    method,
                    name: name(),
                    opcode: "try/catch/finally",
                });
            }
            let Ok(code) = lamella_cil::decode(body.code()) else {
                continue;
            };
            for instruction in &code {
                use lamella_cil::Opcode;
                let unsupported = match instruction.opcode {
                    Opcode::LdcR4
                    | Opcode::LdcR8
                    | Opcode::ConvR4
                    | Opcode::ConvR8
                    | Opcode::ConvRUn
                    | Opcode::Ckfinite
                    | Opcode::LdindR4
                    | Opcode::LdindR8
                    | Opcode::StindR4
                    | Opcode::StindR8
                    | Opcode::LdelemR4
                    | Opcode::LdelemR8
                    | Opcode::StelemR4
                    | Opcode::StelemR8 => !cfg!(feature = "float"),
                    Opcode::Throw
                    | Opcode::Rethrow
                    | Opcode::Leave
                    | Opcode::LeaveS
                    | Opcode::Endfinally
                    | Opcode::Endfilter => !cfg!(feature = "exceptions"),
                    Opcode::Mkrefany | Opcode::Refanyval | Opcode::Refanytype => {
                        !cfg!(feature = "typed-references")
                    }
                    Opcode::Arglist => !cfg!(feature = "varargs"),
                    _ => false,
                };
                if unsupported {
                    violations.push(ProfileViolation::UnsupportedOpcode {
                        method,
                        name: name(),
                        opcode: instruction.opcode.mnemonic(),
                    });
                    continue;
                }
                let lamella_cil::Operand::Token(token) = instruction.operand else {
                    continue;
                };
                if self.is_unlowered_generic(asm, token) {
                    violations.push(ProfileViolation::UnloweredGeneric {
                        method,
                        name: name(),
                        token: token.0,
                    });
                    continue;
                }
                let unresolved = match instruction.opcode {
                    Opcode::Call | Opcode::Jmp => self.resolve(asm, token).is_none(),
                    Opcode::Ldftn => {
                        self.resolve(asm, token).is_none() && self.delegate_invoke(asm, token).is_none()
                    }
                    Opcode::Newobj => {
                        self.resolve(asm, token).is_none()
                            && !self.is_delegate_ctor(asm, token)
                            && self.md_array_ctor_rank(asm, token).is_none()
                            && self.string_builder_ctor_params(asm, token).is_none()
                            && self.list_ctor_params(asm, token).is_none()
                    }
                    Opcode::Callvirt | Opcode::Ldvirtftn => {
                        self.resolve(asm, token).is_none()
                            && self.call_target(asm, token).is_none()
                            && self.delegate_invoke(asm, token).is_none()
                    }
                    _ => false,
                };
                if unresolved {
                    violations.push(ProfileViolation::UnresolvedCall {
                        method,
                        name: name(),
                        token: token.0,
                    });
                }
            }
        }
        violations
    }

    /// Discards everything [`Module::reachable_set`] did not keep, BEFORE the freeze, so every
    /// frozen table and pool shrinks to the kept surface: an unreachable managed body bakes
    /// EMPTY (calling it traps `FellThroughEnd` -- it cannot be called from kept code), an
    /// unreachable INTRINSIC demotes to that same empty managed body (so the baked image
    /// demands only the intrinsics kept code can reach -- the boot-time registry check then
    /// gates on the app's real surface, not the whole corlib's), an unreachable type loses its
    /// shape and reflection records, and the ldstr pool keeps only the strings kept code loads.
    /// What is recorded of a member is dropped where no kept lookup can hand the member out.
    #[cfg(feature = "code-in-place")]
    pub fn retain_reachable(
        &mut self,
        keep_method: &[bool],
        keep_type: &[bool],
        strings: &BTreeSet<u64>,
    ) {
        if let Some(id) = self.task_dispatch()
            && !keep_method.get(id as usize).copied().unwrap_or(false)
        {
            self.runtime_methods.remove(&RUNTIME_METHOD_TASK_DISPATCH);
            self.runtime_methods.remove(&RUNTIME_METHOD_TASK_INVOKE);
        }
        if let Some(id) = self.task_run_put_off()
            && !keep_method.get(id as usize).copied().unwrap_or(false)
        {
            self.runtime_methods.remove(&RUNTIME_METHOD_TASK_RUN_PUT_OFF);
        }
        if let Some(id) = self.task_taken_over()
            && !keep_method.get(id as usize).copied().unwrap_or(false)
        {
            self.runtime_methods.remove(&RUNTIME_METHOD_TASK_TAKEN_OVER);
        }
        let type_kept = |type_id: &TypeId| keep_type.get(*type_id as usize).copied().unwrap_or(false);
        let mut lookups = MemberLookups::NONE;
        let mut makes_instances = false;
        let mut reads_module = false;
        let mut reads_attributes = false;
        for (method, _) in self.methods.iter().zip(keep_method).filter(|(_, kept)| **kept) {
            if let Method::Intrinsic { id, .. } = method {
                lookups = lookups.with(*id);
                if *id == crate::intrinsic_registry::ENTRY_POINT_MEMBER {
                    lookups = MemberLookups::ALL;
                }
                makes_instances |= *id == crate::intrinsic_registry::intrinsic_id("activator_create_instance");
                reads_module |= crate::intrinsic_registry::MODULE_VALUE_PRODUCERS.contains(id);
                reads_attributes |= crate::intrinsic_registry::ATTRIBUTE_READERS.contains(id);
            }
        }
        let names = self.type_names.clone();
        let read = |member: u64| lookups.find_method(names.get(&member).map_or("", String::as_str));
        let handle_of_kept_type: BTreeSet<u64> = self
            .type_handles
            .iter()
            .filter(|(type_id, _)| type_kept(type_id))
            .map(|(_, handle)| *handle)
            .collect();
        let bodyless_of_kept_type: BTreeSet<u64> = self
            .type_methods
            .iter()
            .filter(|(type_handle, _)| handle_of_kept_type.contains(*type_handle))
            .flat_map(|(_, methods)| methods.iter().map(|method| method.handle))
            .chain(
                self.type_methods_by_name
                    .iter()
                    .filter(|((type_handle, _), _)| handle_of_kept_type.contains(type_handle))
                    .map(|(_, member)| *member),
            )
            .filter(|member| self.resolve_by_handle(*member).is_none())
            .collect();
        let kept_method = |handle_map: &BTreeMap<u64, MethodId>, handle: u64| {
            handle_map.contains_key(&handle) || bodyless_of_kept_type.contains(&handle)
        };
        let empty_raw: RawCil = RawCil::Flash(&[]);
        for (id, method) in self.methods.iter_mut().enumerate() {
            if keep_method.get(id).copied().unwrap_or(false) {
                continue;
            }
            // Only a call frame reads the argument and local layout. With
            // the body gone, freeze_slot_kinds can omit both the slot codes
            // and the value types at positions in this run.
            if let Some(start) = self.slot_kinds.starts.get_mut(id) {
                *start = u32::MAX;
            }
            match method {
                Method::Managed { body, .. } => *body = ManagedBody::from_raw(empty_raw.clone()),
                Method::Intrinsic { arg_count, takes_this, .. } => {
                    *method = Method::Managed {
                        body: ManagedBody::from_raw(empty_raw.clone()),
                        arg_count: *arg_count,
                        takes_this: *takes_this,
                        uninterrupted: false,
                        initializes_class: false,
                    };
                }
            }
        }
        let method_keep =
            |id: &MethodId| keep_method.get(*id as usize).copied().unwrap_or(false);
        self.by_token.retain(|_, id| method_keep(id));
        self.method_slots.retain(|id, _| method_keep(id));
        self.method_debug.retain(|id, _| method_keep(id));
        for (type_id, info) in self.types.iter_mut().enumerate() {
            if !keep_type.get(type_id).copied().unwrap_or(false) {
                info.vtable = Box::new([]);
                info.interfaces = Vec::new();
                info.sig_methods = BTreeMap::new();
                info.sig_methods_nonvirtual = BTreeMap::new();
                info.field_defaults = Box::new([]);
            } else {
                info.sig_methods.retain(|_, id| method_keep(id));
                info.sig_methods_nonvirtual.retain(|_, id| method_keep(id));
            }
        }
        self.type_tokens.retain(|_, id| type_kept(id));
        self.type_full_names.retain(|id, _| type_kept(id));
        self.field_offsets.retain(|id, _| type_kept(id));
        self.field_storage.retain(|id, _| type_kept(id));
        self.vtable_slot_keys.retain(|id, _| type_kept(id));
        self.finalizers.retain(|id, _| type_kept(id));
        let by_token = core::mem::take(&mut self.by_token);
        let fields_read = lookups.any_of(MemberLookups::FIELDS);
        let rows_read = lookups.any_of(MemberLookups::ROWS);
        self.type_fields
            .retain(|handle, _| fields_read && handle_of_kept_type.contains(handle));
        self.type_methods.retain(|handle, methods| {
            if !handle_of_kept_type.contains(handle) {
                return false;
            }
            methods.retain(|method| read(method.handle) && kept_method(&by_token, method.handle));
            !methods.is_empty()
        });
        self.type_ctors_list.retain(|handle, ctors| {
            if !handle_of_kept_type.contains(handle) {
                return false;
            }
            let has_public = self.type_ctors.contains_key(handle);
            ctors.retain(|&(ctor, parameters)| {
                (read(ctor) && kept_method(&by_token, ctor)) || (makes_instances && parameters == 0 && !has_public)
            });
            !ctors.is_empty()
        });
        self.type_ctors
            .retain(|handle, id| handle_of_kept_type.contains(handle) && method_keep(id));
        self.type_fields_by_name
            .retain(|(handle, _), _| fields_read && handle_of_kept_type.contains(handle));
        self.type_methods_by_name.retain(|(handle, _), member| {
            handle_of_kept_type.contains(handle) && read(*member) && kept_method(&by_token, *member)
        });
        self.type_properties_by_name
            .retain(|(handle, _), _| rows_read && handle_of_kept_type.contains(handle));
        self.type_events_by_name
            .retain(|(handle, _), _| rows_read && handle_of_kept_type.contains(handle));
        let rows = self.type_events_by_name.values().chain(self.type_properties_by_name.values());
        let kept_rows: BTreeSet<u64> = rows.copied().collect();
        self.reflect_types
            .retain(|handle, _| handle_of_kept_type.contains(handle));
        self.name_to_handle
            .retain(|_, handle| handle_of_kept_type.contains(handle));
        for handles in self.assembly_types.values_mut() {
            handles.retain(|handle| handle_of_kept_type.contains(handle));
        }
        let listed: BTreeSet<u64> = self
            .type_fields
            .values()
            .flatten()
            .map(|field| field.handle)
            .chain(self.type_methods.values().flatten().map(|method| method.handle))
            .chain(self.type_ctors_list.values().flatten().map(|&(member, _)| member))
            .collect();
        self.method_params
            .retain(|handle, _| read(*handle) && kept_method(&by_token, *handle));
        self.method_attrs
            .retain(|handle, _| read(*handle) && kept_method(&by_token, *handle));
        self.member_type_handle
            .retain(|handle, _| listed.contains(handle) || (read(*handle) && kept_method(&by_token, *handle)));
        let bound = |handle: u64| {
            let token = Token(handle as u32);
            member_table(token) == token.table() || listed.contains(&handle)
        };
        let mut by_token = by_token;
        by_token.retain(|handle, _| bound(*handle));
        self.field_slots.retain(|&handle, _| {
            #[cfg(feature = "csharp-1-and-2-rules")]
            let handle = handle & !INITIALIZING_FIELD;
            bound(handle)
        });
        self.field_types.retain(|handle, _| bound(*handle));
        self.static_fields.retain(|handle, _| bound(*handle));
        self.call_targets.retain(|handle, _| bound(*handle));
        self.explicit_overrides
            .retain(|(type_id, site), body| type_kept(type_id) && method_keep(body) && bound(*site));
        self.variants.retain(|(type_id, other)| type_kept(type_id) && type_kept(other));
        self.field_rva_data.retain(|&key, bytes| {
            let target = key & !(ATTRIBUTES_OF | USAGE_OF | ABSTRACT_SIGNATURE_OF);
            if key & ABSTRACT_SIGNATURE_OF != 0 {
                return read(target) && kept_method(&by_token, target);
            }
            if key & USAGE_OF != 0 {
                return reads_attributes && handle_of_kept_type.contains(&target);
            }
            if key & ATTRIBUTES_OF == 0 {
                return true;
            }
            // Only a parameter's key has something above the token and its assembly.
            let member = target & ((1 << 40) - 1);
            let row = Token(member as u32).table();
            let kept = handle_of_kept_type.contains(&member) || kept_method(&by_token, member)
                || kept_rows.contains(&member) || listed.contains(&member)
                || (member >> 32 != 0 && matches!(row, 0x00 | 0x20));
            if !(reads_attributes && kept) {
                return false;
            }
            // An attribute whose constructor the walk did not keep was on a target that it did not keep.
            let mut left = Vec::new();
            for attribute in attributes_in(bytes).filter(|attribute| method_keep(&attribute.ctor)) {
                let own = [attribute.ctor.to_le_bytes(), attribute.type_id.to_le_bytes()];
                left.extend_from_slice(&((attribute.arguments.0.len() + 8) as u32).to_le_bytes());
                left.extend_from_slice(own.as_flattened());
                left.extend_from_slice(attribute.arguments.0);
            }
            if left.is_empty() {
                return false;
            }
            *bytes = left.into_boxed_slice();
            true
        });
        self.by_token = by_token;
        self.strings.retain(|key, _| strings.contains(key));
        self.enum_constants
            .retain(|handle, _| handle_of_kept_type.contains(handle));
        let by_token_after = core::mem::take(&mut self.by_token);
        self.type_names.retain(|handle, _| {
            // A type parameter list or a signature name goes with its owner.
            let owner = handle & ((1 << 40) - 1);
            handle_of_kept_type.contains(&owner)
                || (read(owner) && kept_method(&by_token_after, owner))
                || (handle & SIGNATURE_TYPE != 0 && listed.contains(&owner))
                || (reads_module && owner as u32 == 1)
        });
        self.by_token = by_token_after;
        self.type_handles.retain(|id, _| type_kept(id));
        self.nullable_underlying.retain(|id, _| type_kept(id));
    }

    /// A rough per-structure breakdown of the module's resident heap (content + per-entry header
    /// bytes), for LOCALIZING the load footprint -- the Phase-2 metadata-skeleton work. Approximate;
    /// the relative sizes are what matter (which structure to lean first).
    #[must_use]
    pub fn heap_report(&self) -> Vec<(&'static str, usize)> {
        let str_entry = |s: &str| s.len() + 40;
        #[cfg(not(feature = "flash-image"))]
        let raw_header = 24;
        #[cfg(feature = "flash-image")]
        let raw_header = 0;
        let methods = self
            .methods
            .iter()
            .map(|method| match method {
                Method::Managed { body, .. } => body.footprint().0 + raw_header,
                Method::Intrinsic { .. } => 8,
            })
            .sum();
        let decoded_bodies: usize = self
            .methods
            .iter()
            .map(|method| match method {
                Method::Managed { body, .. } => body.footprint().1,
                Method::Intrinsic { .. } => 0,
            })
            .sum();
        let sig_methods = self
            .types
            .iter()
            .map(|info| (info.sig_methods.len() + info.sig_methods_nonvirtual.len()) * 12)
            .sum::<usize>()
            + self.sig_lookup.keys().map(|key| str_entry(key)).sum::<usize>()
            + self.sig_pool.iter().map(|key| str_entry(key)).sum::<usize>();
        let vtables = self
            .types
            .iter()
            .map(|info| {
                info.vtable.len() * 4
                    + info.field_defaults.len() * core::mem::size_of::<Value>()
                    + info.interfaces.len() * 4
            })
            .sum();
        let vtable_slot_keys = self
            .vtable_slot_keys
            .values()
            .map(|slots| slots.len() * 8 + 24)
            .sum();
        let method_debug = self
            .method_debug
            .values()
            .map(|debug| debug.name.len() + 24 + debug.args.iter().map(|arg| arg.len() + 24).sum::<usize>())
            .sum();
        let by_name = self
            .type_methods_by_name
            .keys()
            .chain(self.type_fields_by_name.keys())
            .chain(self.type_properties_by_name.keys())
            .chain(self.type_events_by_name.keys())
            .map(|(_, name)| str_entry(name))
            .sum();
        let call_targets = self.call_targets.len() * (16 + 24);
        let strings = self.strings.values().map(|text| text.len() + 24).sum();
        let type_names = self
            .type_names
            .values()
            .chain(self.type_full_names.values())
            .map(|name| name.len() + 40)
            .sum();
        let method_structs = self.methods.len() * core::mem::size_of::<Method>();
        let token_maps = (self.by_token.len()
            + self.method_type.len()
            + self.field_slots.len()
            + self.field_types.len()
            + self.array_defaults.len()
            + self.array_prim_kinds.len()
            + self.method_slots.len()
            + self.static_fields.len()
            + self.type_tokens.len()
            + self.type_handles.len()
            + self.nullable_underlying.len()
            + self.vararg_sites.len()
            + self.explicit_overrides.len()
            + self.variants.len()
            + self.delegate_invokes.len()
            + self.finalizers.len()
            + self.cctor_types.len()
            + self.static_slot_types.len()
            + self.enum_widths.len()
            + self.md_array_ctors.len()
            + self.delegate_ctor_types.len()
            + self.intrinsic_type_ids.len()
            + self.runtime_field_slots.len()
            + self.runtime_methods.len()
            + self.string_builder_ctors.len()
            + self.list_ctors.len()
            + self.type_sizes.len()
            + self.catch_type_tags.len()
            + self.value_type_ctors.len()
            + self.delegate_ctors.len()
            + self.enum_wide.len()
            + self.enum_flags.len()
            + self.enum_unsigned.len()
            + self.cast_elems.len()
            + self.array_base_names.len()
            + self.object_type_tokens.len()
            + self.string_type_tokens.len())
            * 48;
        let data = self.method_asm.len()
            + self.static_defaults.len() * core::mem::size_of::<Value>()
            + self.field_rva_data.values().map(|bytes| bytes.len() + 24).sum::<usize>()
            + self.enum_constants.values().flatten().map(|(_, name)| name.len() + 40).sum::<usize>();
        Vec::from([
            ("methods (raw IL)", methods),
            ("decoded bodies (OnceCell, once run)", decoded_bodies),
            ("method structs (inline)", method_structs),
            ("token->id maps/sets (~26 BTreeMaps)", token_maps),
            ("sig interner (Strings x2) + builder id maps", sig_methods),
            ("types.vtable+field_defaults", vtables),
            ("vtable_slot_keys", vtable_slot_keys),
            ("method_debug (debugger names)", method_debug),
            ("type_*_by_name indexes", by_name),
            ("call_targets", call_targets),
            ("strings (ldstr UTF-16)", strings),
            ("type_names+full_names", type_names),
            ("data (asm/static/rva/enum)", data),
            (
                "board bus table (as set, before a freeze)",
                self.board_buses.as_ref().map_or(0, |table| table.len() * 4),
            ),
            ("arena (frozen flat tables, owned)", self.arena.resident_len()),
            #[cfg(feature = "code-in-place")]
            (
                "baked intrinsic index column (u16/method)",
                self.baked
                    .as_ref()
                    .map_or(0, |baked| baked.intrinsic_index.len() * 2),
            ),
        ])
    }

    /// Per-table ENTRY COUNTS behind [`Module::heap_report`]'s byte totals -- the flatten/bake
    /// design input: which tables are dense-keyed (a direct-index array in the flat image), which
    /// are sparse (a sorted binary-search table), and how large each string/blob pool must be.
    #[must_use]
    pub fn table_census(&self) -> Vec<(&'static str, usize)> {
        Vec::from([
            ("methods", self.methods.len()),
            ("types", self.types.len()),
            ("arena bytes (frozen, resident)", self.arena.resident_len()),
            ("arena bytes (total incl. borrowed image)", self.arena.bytes.len()),
            ("token columns (dense, frozen)", self.frozen.token_columns.len()),
            ("token spill entries (frozen)", self.frozen.token_spill.entries),
            ("method_type column entries (frozen)", self.frozen.method_type.entries),
            ("method_slot column entries (frozen)", self.frozen.method_slot.entries),
            ("by_token", self.by_token.len()),
            ("method_type", self.method_type.len()),
            ("field_slots", self.field_slots.len()),
            ("field_types", self.field_types.len()),
            ("array_defaults", self.array_defaults.len()),
            ("array_prim_kinds", self.array_prim_kinds.len()),
            ("method_slots", self.method_slots.len()),
            ("static_fields", self.static_fields.len()),
            ("type_tokens", self.type_tokens.len()),
            ("type_handles", self.type_handles.len()),
            ("nullable_underlying", self.nullable_underlying.len()),
            ("vararg_sites", self.vararg_sites.len()),
            ("explicit_overrides", self.explicit_overrides.len()),
            ("variants", self.variants.len()),
            ("delegate_invokes", self.delegate_invokes.len()),
            ("finalizers", self.finalizers.len()),
            ("cctor_types", self.cctor_types.len()),
            ("cctor_types (frozen)", self.frozen.cctor_types.entries),
            ("static_slot_types", self.static_slot_types.len()),
            ("static slot owner column entries (frozen)", self.frozen.static_slot_types.entries),
            ("field_offsets", self.field_offsets.len()),
            ("field offset runs (frozen)", self.frozen.field_offset_runs.entries),
            ("field_storage", self.field_storage.len()),
            ("field storage runs (frozen)", self.frozen.field_storage_runs.entries),
            ("slot_kinds bytes", self.slot_kinds.bytes.len()),
            ("slot kind run column entries (frozen)", self.frozen.slot_kind_runs.entries),
            ("slot struct types (frozen)", self.frozen.slot_struct_types.entries),
            ("static_storage", self.static_storage.len()),
            ("static storage column entries (frozen)", self.frozen.static_storage.entries),
            ("board bus table words", self.board_buses.as_ref().map_or(0, |table| table.len())),
            ("board bus table words (frozen)", self.frozen.board_buses.entries),
            ("enum_widths", self.enum_widths.len()),
            ("md_array_ctors", self.md_array_ctors.len()),
            ("delegate_ctor_types", self.delegate_ctor_types.len()),
            ("intrinsic_type_ids", self.intrinsic_type_ids.len()),
            ("runtime_field_slots", self.runtime_field_slots.len()),
            ("runtime_methods", self.runtime_methods.len()),
            ("string_builder_ctors", self.string_builder_ctors.len()),
            ("list_ctors", self.list_ctors.len()),
            ("type_sizes", self.type_sizes.len()),
            ("catch_type_tags", self.catch_type_tags.len()),
            ("value_type_ctors", self.value_type_ctors.len()),
            ("delegate_ctors", self.delegate_ctors.len()),
            ("enum_wide", self.enum_wide.len()),
            ("enum_flags", self.enum_flags.len()),
            ("enum_unsigned", self.enum_unsigned.len()),
            ("cast_elems", self.cast_elems.len()),
            ("array_base_names", self.array_base_names.len()),
            ("object_type_tokens", self.object_type_tokens.len()),
            ("string_type_tokens", self.string_type_tokens.len()),
            ("call_targets", self.call_targets.len()),
            ("strings (ldstr)", self.strings.len()),
            ("custom_attribute targets", self.field_rva_data.keys().filter(|key| *key & ATTRIBUTES_OF != 0).count()),
            ("type_names", self.type_names.len()),
            ("type_full_names", self.type_full_names.len()),
            ("name_to_handle", self.name_to_handle.len()),
            ("type_fields_by_name", self.type_fields_by_name.len()),
            ("type_methods_by_name", self.type_methods_by_name.len()),
            ("type_properties_by_name", self.type_properties_by_name.len()),
            ("type_events_by_name", self.type_events_by_name.len()),
            ("event names (frozen)", self.frozen.events_by_name.entries),
            ("method_debug", self.method_debug.len()),
            ("sig pool (unique sigs interned)", self.sig_pool.len()),
            (
                "sig_methods entries (all types)",
                self.types.iter().map(|info| info.sig_methods.len()).sum(),
            ),
            (
                "sig_methods_nonvirtual entries",
                self.types.iter().map(|info| info.sig_methods_nonvirtual.len()).sum(),
            ),
            (
                "vtable slots (all types)",
                self.types.iter().map(|info| info.vtable.len()).sum(),
            ),
            (
                "vtable_slot_keys entries",
                self.vtable_slot_keys.values().map(Vec::len).sum(),
            ),
            (
                "interface impls (all types)",
                self.types.iter().map(|info| info.interfaces.len()).sum(),
            ),
            (
                "field_defaults slots (all types)",
                self.types.iter().map(|info| info.field_defaults.len()).sum(),
            ),
            ("static_defaults", self.static_defaults.len()),
            ("field_rva_data", self.field_rva_data.len()),
            (
                "enum_constants (all enums)",
                self.enum_constants.values().map(Vec::len).sum(),
            ),
        ])
    }

    /// The number of declared reference types in the module -- the global [`TypeId`]
    /// offset at which the next assembly's first type will land in a multi-assembly load.
    #[must_use]
    pub fn type_count(&self) -> usize {
        #[cfg(feature = "code-in-place")]
        if let Some(baked) = &self.baked {
            return baked.type_count;
        }
        self.types.len()
    }

    /// The number of methods the module holds -- managed bodies and intrinsics together. The
    /// method-side twin of [`Module::type_count`], and the measure of what a lazily-resolved corlib
    /// actually materialized as against what an eager load brings in whole.
    #[must_use]
    pub fn method_count(&self) -> usize {
        #[cfg(feature = "code-in-place")]
        if let Some(baked) = &self.baked {
            return baked.count;
        }
        self.methods.len()
    }

    /// Records debug names for method `id`: its qualified name (e.g. `Program.Fact`) and
    /// its argument names in CIL slot order (`this` first for an instance method). The
    /// debugger surfaces these on stack frames and in the arguments view.
    pub fn set_method_debug(&mut self, id: MethodId, name: String, args: Vec<String>) {
        self.method_debug.insert(id, MethodDebug { name, args });
    }

    /// The qualified display name recorded for method `id`, if any.
    #[must_use]
    pub fn method_name(&self, id: MethodId) -> Option<&str> {
        self.method_debug.get(&id).map(|debug| debug.name.as_str())
    }

    /// The name recorded for argument slot `index` of method `id`, if present and
    /// non-empty (`this` is slot 0 of an instance method).
    #[must_use]
    pub fn arg_name(&self, id: MethodId, index: usize) -> Option<&str> {
        self.method_debug
            .get(&id)
            .and_then(|debug| debug.args.get(index))
            .map(String::as_str)
            .filter(|name| !name.is_empty())
    }

    /// Adds a declared reference type with the zero values of its instance fields
    /// (one per slot, declaration order) and returns its [`TypeId`].
    pub fn add_type(&mut self, field_defaults: Vec<Value>) -> TypeId {
        let id = self.types.len() as TypeId;
        self.types.push(TypeInfo {
            field_defaults: field_defaults.into_boxed_slice(),
            vtable: Box::default(),
            base: None,
            interfaces: Vec::new(),
            sig_methods: BTreeMap::new(),
            sig_methods_nonvirtual: BTreeMap::new(),
            value_type: false,
        });
        id
    }

    /// Records that `method` is declared by `type_id`, so `newobj` can resolve a
    /// constructor to the type it instantiates.
    pub fn set_method_type(&mut self, method: MethodId, type_id: TypeId) {
        self.method_type.insert(method, type_id);
    }

    /// Binds an `ldfld`/`stfld` field token in assembly `asm` to its instance-field slot.
    pub fn bind_field(&mut self, asm: u8, token: Token, slot: u32) {
        self.field_slots.insert(asm_key(asm, token.0), slot);
    }

    /// Records the declaring type of an instance-field token in assembly `asm`.
    pub fn bind_field_type(&mut self, asm: u8, token: Token, type_id: TypeId) {
        self.field_types.insert(asm_key(asm, token.0), type_id);
    }

    /// The declaring type of a field token in assembly `asm`, if recorded.
    #[must_use]
    pub fn field_type(&self, asm: u8, token: Token) -> Option<TypeId> {
        {
        let key = asm_key(asm, token.0);
        self.frozen.field_types.get(&self.arena, key).or_else(|| self.field_types.get(&key).copied())
    }
    }

    /// The declaring type of `method`, if recorded.
    #[must_use]
    pub fn method_type(&self, method: MethodId) -> Option<TypeId> {
        self.frozen.method_type
            .get(&self.arena, method)
            .or_else(|| self.method_type.get(&method).copied())
    }

    /// The instance-field slot a field token in assembly `asm` names, if bound.
    #[must_use]
    pub fn field_slot(&self, asm: u8, token: Token) -> Option<u32> {
        self.field_slot_by_handle(asm_key(asm, token.0))
    }

    /// The instance-field slot of the field whose asm-folded handle is `handle` (a `FieldInfo`
    /// handle that reflection carries), if it names an instance field.
    #[must_use]
    pub fn field_slot_by_handle(&self, handle: u64) -> Option<u32> {
        let slot = self.direct_field_slot(handle);
        #[cfg(feature = "csharp-1-and-2-rules")]
        let slot = slot.or_else(|| self.direct_field_slot(handle | INITIALIZING_FIELD));
        slot
    }

    /// The ordinary lookup also used by the interpreter before it considers
    /// whether an instance field triggers a static constructor.
    pub(crate) fn direct_field_slot(&self, handle: u64) -> Option<u32> {
        self.frozen.field_slots.get(&self.arena, handle).or_else(|| self.field_slots.get(&handle).copied())
    }

    /// The static storage slot of the field whose asm-folded handle is `handle` (a `FieldInfo`
    /// handle), if it names a static field.
    #[must_use]
    pub fn static_field_slot_by_handle(&self, handle: u64) -> Option<usize> {
        self.frozen.static_fields.get(&self.arena, handle).map(|slot| slot as usize).or_else(|| self.static_fields.get(&handle).copied())
    }

    /// The zero values of `type_id`'s instance fields, for allocating an instance.
    #[must_use]
    pub fn type_field_defaults(&self, type_id: TypeId) -> Option<Vec<Value>> {
        #[cfg(feature = "code-in-place")]
        if self.baked.is_some() {
            let (_, _, defaults_offset, count) = self.baked_type_record(type_id)?;
            let mut at = defaults_offset as usize;
            let mut fields = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let (value, next) = decode_value_tree(&self.arena, at, 0)?;
                fields.push(value);
                at = next;
            }
            return Some(fields);
        }
        self.types
            .get(type_id as usize)
            .map(|info| info.field_defaults.to_vec())
    }

    /// [`Module::type_field_defaults`] with every allocation fallible, for `newobj`: `Ok(None)` for a
    /// type the module does not hold, and `Err(Refused)` when the memory for the fields cannot be had,
    /// which the instruction answers with the program's `OutOfMemoryException` (ECMA-335 6th ed
    /// III.4.21).
    pub(crate) fn try_type_field_defaults(&self, type_id: TypeId) -> Result<Option<Vec<Value>>, Refused> {
        #[cfg(feature = "code-in-place")]
        if self.baked.is_some() {
            let Some((_, _, defaults_offset, count)) = self.baked_type_record(type_id) else {
                return Ok(None);
            };
            let mut at = defaults_offset as usize;
            let mut fields = Vec::new();
            fields.try_reserve_exact(count as usize).map_err(|_| Refused)?;
            for _ in 0..count {
                let Some((value, next)) = try_decode_value_tree(&self.arena, at, 0)? else {
                    return Ok(None);
                };
                fields.push(value);
                at = next;
            }
            return Ok(Some(fields));
        }
        match self.types.get(type_id as usize) {
            Some(info) => crate::object::try_copy_values(&info.field_defaults).map(Some).ok_or(Refused),
            None => Ok(None),
        }
    }

    /// The base type of `type_id`, if it has a resolvable one -- the subtype walks' step.
    ///
    /// Public because the LOADER needs it to answer "is this referenced type a delegate": a
    /// delegate's `Invoke` has no body, so a cross-assembly `MemberRef` to it cannot be bound by
    /// the ordinary name lookup and has to be recognized from the parent type's base instead.
    pub fn type_base(&self, type_id: TypeId) -> Option<TypeId> {
        #[cfg(feature = "code-in-place")]
        if self.baked.is_some() {
            return self.baked_type_record(type_id)?.0.checked_sub(1);
        }
        self.types.get(type_id as usize)?.base
    }

    /// Records where `type_id`'s instance fields sit, in bytes: `offsets` holds each slot's offset,
    /// in the order [`Module::type_field_defaults`] lists the slots, `end` the offset just past the
    /// last field (a value type's size), and `alignment` the type's alignment, by which a value
    /// type is placed inside another type's layout.
    pub fn set_type_field_offsets(
        &mut self,
        type_id: TypeId,
        end: u32,
        alignment: u32,
        offsets: &[u32],
    ) {
        let mut run = Vec::with_capacity(offsets.len() + 2);
        run.push(end);
        run.push(alignment);
        run.extend_from_slice(offsets);
        self.field_offsets.insert(type_id, run.into_boxed_slice());
    }

    /// Where `type_id`'s instance fields sit, in bytes, if the loader recorded it.
    ///
    /// A record can describe fewer slots than an instance has: an incremental REPL delta grows a
    /// loaded type by a field after its layout was recorded. A caller compares
    /// [`FieldOffsets::slot_count`] with the storage it is about to address.
    #[must_use]
    pub fn type_field_offsets(&self, type_id: TypeId) -> Option<FieldOffsets<'_>> {
        if let Some(run) = self.field_offsets.get(&type_id) {
            return Some(FieldOffsets {
                words: OffsetWords::Live(run),
            });
        }
        let (offset, len) = self
            .frozen
            .field_offset_runs
            .get(&self.arena, u64::from(type_id))?;
        Some(FieldOffsets {
            words: OffsetWords::Arena {
                arena: &self.arena,
                offset: offset as usize,
                len: len as usize,
            },
        })
    }

    /// Records the storage type of each instance slot, in the same order as the byte offsets.
    pub fn set_type_field_storage(&mut self, type_id: TypeId, fields: &[FieldStorage]) {
        let words = fields.iter().flat_map(|field| field.words()).collect::<Vec<_>>();
        self.field_storage.insert(type_id, words.into_boxed_slice());
    }

    /// The exact storage of an instance slot, if its signature was resolved by the loader.
    #[must_use]
    pub fn type_field_storage(&self, type_id: TypeId, slot: usize) -> Option<FieldStorage> {
        let at = slot.checked_mul(2)?;
        let (tag, value) = if let Some(run) = self.field_storage.get(&type_id) {
            (*run.get(at)?, *run.get(at.checked_add(1)?)?)
        } else {
            let (offset, len) = self.frozen.field_storage_runs.get(&self.arena, u64::from(type_id))?;
            if at.checked_add(1)? >= len as usize {
                return None;
            }
            let offset = (offset as usize).checked_add(at.checked_mul(4)?)?;
            (self.arena.read_u32(offset)?, self.arena.read_u32(offset.checked_add(4)?)?)
        };
        FieldStorage::from_words(tag, value)
    }

    /// Replaces `type_id`'s full instance-field layout (base fields first, then own),
    /// computed once every base type is known.
    pub fn set_type_field_defaults(&mut self, type_id: TypeId, field_defaults: Vec<Value>) {
        if let Some(info) = self.types.get_mut(type_id as usize) {
            info.field_defaults = field_defaults.into_boxed_slice();
        }
    }

    /// Appends one instance field of zero value `default` to an ALREADY-LOADED `type_id`,
    /// returning the new field's slot index (its position in the grown layout). This is the
    /// incremental-REPL seam: a submission delta naming a `__Repl` field the persistent type
    /// does not yet have grows the type by this one slot, and the caller grows the single live
    /// instance to match ([`crate::Heap::grow_instance`]). Appending keeps every prior slot
    /// stable, so a field's slot (and the values already stored there) never shifts. Returns
    /// `None` if `type_id` is not a declared type.
    pub fn add_type_field(&mut self, type_id: TypeId, default: Value) -> Option<u32> {
        let info = self.types.get_mut(type_id as usize)?;
        let slot = info.field_defaults.len() as u32;
        let mut grown = Vec::from(core::mem::take(&mut info.field_defaults));
        grown.push(default);
        info.field_defaults = grown.into_boxed_slice();
        Some(slot)
    }

    /// Binds a `newarr` element-type token in assembly `asm` to the zero value its
    /// elements take.
    pub fn bind_array_default(&mut self, asm: u8, token: Token, default: Value) {
        self.array_defaults.insert(asm_key(asm, token.0), default);
    }

    /// Gives each `newarr` element-type token that has a zero value bound and names one of the types in `zeros` the zero that
    /// stands beside it. For a loader, which binds the zero of a generic body's `new T[n]` before every structure is laid out.
    ///
    /// A token of an enum among them gets one in any case: without one, `newarr` makes an instance of the type out of its field.
    pub fn renew_array_defaults(&mut self, zeros: &[(TypeId, Value)]) {
        for (key, named) in &self.type_tokens {
            let Some((_, zero)) = zeros.iter().find(|(type_id, _)| type_id == named) else {
                continue;
            };
            if !matches!(zero, Value::Struct(_)) || self.array_defaults.contains_key(key) {
                self.array_defaults.insert(*key, zero.clone());
            }
        }
    }

    /// The zero value of a `newarr` element-type token's elements in assembly `asm`, if bound.
    #[must_use]
    pub fn array_default(&self, asm: u8, token: Token) -> Option<Value> {
        let key = asm_key(asm, token.0);
        self.frozen
            .array_defaults
            .get(&self.arena, key)
            .or_else(|| self.array_defaults.get(&key).cloned())
    }

    /// Binds a `newarr` element-type token in assembly `asm` to the element type's primitive
    /// kind ([`PrimKind`]: `Byte`/`Boolean` = `U1`, `SByte` = `I1`, `Int16` = `I2`,
    /// `UInt16`/`Char` = `U2`, ...). Only sized primitive element types are bound; a
    /// reference / value-type element array is left unbound (its elements stay boxed).
    pub fn bind_array_prim_kind(&mut self, asm: u8, token: Token, kind: PrimKind) {
        self.array_prim_kinds.insert(asm_key(asm, token.0), kind);
    }

    /// Records the [`CastElem`] shape of a cast-test token in assembly `asm` (a `castclass` /
    /// `isinst` / `unbox.any` operand, a `newarr` element type or a rectangular-array constructor),
    /// decoded by the loader --
    /// including an array `TypeSpec`'s signature blob, which is what lets `castclass` compare
    /// an array operand's element type against an array-typed target.
    pub fn bind_cast_elem(&mut self, asm: u8, token: Token, elem: CastElem) {
        self.cast_elems.insert(asm_key(asm, token.0), elem);
    }

    /// An array or pointer named by an attribute has the same reflection record
    /// as any other array or pointer of its shape. A closed generic type has a
    /// record of its own and a token that names it as an element.
    #[cfg(feature = "reflection")]
    pub fn bind_attribute_shape(&mut self, asm: u8, named: Option<(String, CastElem)>) -> Option<Token> {
        // Each new token adds one shape. Freezing moves shapes into the arena.
        let row = self.frozen.cast_elems.entries + self.cast_elems.len() + 1;
        if row > Token::MAX_ROW as usize {
            return None;
        }
        let token = Token::new(ATTRIBUTE_TYPE, row as u32);
        let handle = asm_key(asm, token.0);
        let shape = match named {
            Some((name, shape)) => {
                if !self.name_to_handle.contains_key(&name) {
                    self.name_to_handle.insert(name, handle);
                }
                shape
            }
            None => CastElem::Named(handle),
        };
        self.bind_cast_elem(asm, token, shape);
        Some(token)
    }

    /// Records that the cast-test token `token` in assembly `asm` names a type every array is an
    /// instance of: `System.Array`, or one of the interfaces .NET's `System.Array` implements. The
    /// loader decides it by the token's name, so it holds with no corlib loaded, where nothing
    /// resolves the name to a type the cast could ask.
    pub fn mark_array_base_name(&mut self, asm: u8, token: Token) {
        self.array_base_names.insert(asm_key(asm, token.0));
    }

    /// Whether the cast-test token `handle` (asm-folded) names a type every array is an instance
    /// of, as [`Module::mark_array_base_name`] recorded it.
    #[must_use]
    pub fn cast_names_array_base(&self, handle: u64) -> bool {
        self.array_base_names.contains(&handle)
            || self
                .frozen
                .cast_elems
                .get(&self.arena, handle)
                .is_some_and(|(shape, _)| (shape >> 8) & 0xFF == CAST_LEAF_NAMED_ARRAY_BASE)
    }

    /// The recorded [`CastElem`] shape of an already-asm-folded type-token handle, or `None`
    /// if the loader recorded none (the cast checks then match leniently). Owned rather than
    /// borrowed, because a frozen module holds each shape as a record and decodes it here; only
    /// an array shape allocates.
    #[must_use]
    pub fn cast_elem(&self, handle: u64) -> Option<CastElem> {
        self.frozen
            .cast_elems
            .get(&self.arena, handle)
            .and_then(|(shape, token)| CastElem::read_frozen_record(&self.arena, shape, token))
            .or_else(|| self.cast_elems.get(&handle).cloned())
    }

    /// The element type's primitive kind of a `newarr` element-type token in assembly `asm`,
    /// or `None` when none was bound (a reference / value-type element array). `newarr` packs
    /// the array's element storage at this kind, which also sizes it for `System.Buffer`.
    #[must_use]
    pub fn array_prim_kind(&self, asm: u8, token: Token) -> Option<PrimKind> {
        let key = asm_key(asm, token.0);
        self.frozen
            .array_prim_kinds
            .get(&self.arena, key)
            .and_then(|code| u8::try_from(code).ok())
            .or_else(|| self.array_prim_kinds.get(&key).map(|kind| kind.code()))
            .and_then(PrimKind::from_code)
    }

    /// Sets `type_id`'s virtual method table (slot -> implementation).
    pub fn set_vtable(&mut self, type_id: TypeId, vtable: Vec<MethodId>) {
        if let Some(info) = self.types.get_mut(type_id as usize) {
            info.vtable = vtable.into_boxed_slice();
        }
    }

    /// Puts `method` into the slot `slot` of `type_id`'s virtual method table, where the table has one.
    pub fn set_vtable_entry(&mut self, type_id: TypeId, slot: u32, method: MethodId) {
        let slot = slot as usize;
        if let Some(held) = self.types.get_mut(type_id as usize).and_then(|info| info.vtable.get_mut(slot)) {
            *held = method;
        }
        if let Some((_, held)) = self.vtable_slot_keys.get_mut(&type_id).and_then(|slots| slots.get_mut(slot)) {
            *held = method;
        }
    }

    /// Records `type_id`'s vtable as `(signature key, implementation)` slots in slot order, so a
    /// later type whose base is reached by a cross-assembly `TypeRef` can inherit this layout
    /// (the loader seeds the derived vtable from these slots, matching overrides by key).
    pub fn set_vtable_slot_keys(&mut self, type_id: TypeId, slots: Vec<(String, MethodId)>) {
        let interned: Vec<(u32, MethodId)> = slots
            .into_iter()
            .map(|(key, method)| (self.intern_sig(&key), method))
            .collect();
        self.vtable_slot_keys.insert(type_id, interned);
    }

    /// `type_id`'s vtable slots as `(signature key, implementation)` pairs in slot order, if
    /// recorded -- the seed a derived type with a cross-assembly base inherits.
    #[must_use]
    pub fn vtable_slot_keys(&self, type_id: TypeId) -> Option<Vec<(String, MethodId)>> {
        let slots = self
            .frozen_slot_run(type_id)
            .or_else(|| self.vtable_slot_keys.get(&type_id).cloned())?;
        Some(
            slots
                .into_iter()
                .map(|(sig, method)| (self.sig_text(sig), method))
                .collect(),
        )
    }

    /// One type's frozen vtable slot run, if the freeze recorded one.
    fn frozen_slot_run(&self, type_id: TypeId) -> Option<Vec<(u32, MethodId)>> {
        let packed = self.frozen.vtable_slot_runs.get(&self.arena, type_id)?;
        let offset = ((packed >> 32) as usize).checked_sub(1)?;
        let count = (packed & 0xFFFF_FFFF) as usize;
        Some(
            (0..count)
                .filter_map(|index| {
                    Some((
                        self.arena.read_u32(offset + index * 8)?,
                        self.arena.read_u32(offset + index * 8 + 4)?,
                    ))
                })
                .collect(),
        )
    }

    /// Interns a signature dispatch key, returning its stable 1-based id.
    pub fn intern_sig(&mut self, key: &str) -> u32 {
        if let Some(id) = self.sig_lookup.get(key) {
            return *id;
        }
        let id = (self.sig_pool.len() + 1) as u32;
        self.sig_pool.push(String::from(key));
        self.sig_lookup.insert(String::from(key), id);
        id
    }

    /// The interned text of `sig` (empty for an unknown id) -- load-time consumers only.
    fn sig_text(&self, sig: u32) -> String {
        sig.checked_sub(1)
            .and_then(|index| self.sig_pool.get(index as usize))
            .cloned()
            .unwrap_or_default()
    }

    /// Records a virtual method's vtable slot (for `callvirt` dispatch).
    pub fn bind_method_slot(&mut self, method: MethodId, slot: u32) {
        self.method_slots.insert(method, slot);
    }

    /// Takes `method`'s vtable slot from it, so that a `callvirt` that names it goes by its name and
    /// parameters: for an override of a method that has none, as an abstract one.
    pub fn unbind_method_slot(&mut self, method: MethodId) {
        self.method_slots.remove(&method);
    }

    /// The vtable slot of `method`, if it is virtual.
    #[must_use]
    pub fn method_slot(&self, method: MethodId) -> Option<u32> {
        self.frozen.method_slot
            .get(&self.arena, method)
            .or_else(|| self.method_slots.get(&method).copied())
    }

    /// The implementation at `slot` in `type_id`'s vtable, if present -- the
    /// `callvirt` target for a `this` of that runtime type.
    #[must_use]
    pub fn vtable_entry(&self, type_id: TypeId, slot: u32) -> Option<MethodId> {
        if let Some(packed) = self.frozen.vtable_runs.get(&self.arena, type_id) {
            let offset = ((packed >> 32) as usize).checked_sub(1)?;
            let count = packed & 0xFFFF_FFFF;
            if u64::from(slot) < count {
                return self.arena.read_u32(offset + slot as usize * 4);
            }
            return None;
        }
        self.types
            .get(type_id as usize)?
            .vtable
            .get(slot as usize)
            .copied()
    }

    /// Registers a static field in assembly `asm` with its zero value, assigning the next
    /// storage slot.
    pub fn bind_static_field(&mut self, asm: u8, token: Token, default: Value) {
        let slot = self.static_defaults.len();
        self.static_defaults.push(default);
        self.static_fields.insert(asm_key(asm, token.0), slot);
    }

    /// Records the declared storage of the static field in storage slot `slot` (ECMA-335 6th ed II.22.15:
    /// the field's signature): the width a floating value stored there takes (I.12.1.3) and the bytes
    /// a pointer to it reaches.
    pub fn set_static_storage(&mut self, slot: usize, storage: FieldStorage) {
        if self.static_storage.len() <= slot {
            self.static_storage.resize(slot + 1, [0, 0]);
        }
        self.static_storage[slot] = storage.words();
    }

    /// The declared storage of the static field in storage slot `slot`, where the loader recorded it
    /// ([`Module::set_static_storage`]).
    #[must_use]
    pub fn static_storage(&self, slot: usize) -> Option<FieldStorage> {
        match self.static_storage.get(slot) {
            Some(&[tag, value]) if tag != 0 => FieldStorage::from_words(tag, value),
            _ => {
                let word = self.frozen.static_storage.get(&self.arena, u32::try_from(slot).ok()?)?;
                FieldStorage::from_words((word >> 32) as u32, word as u32)
            }
        }
    }

    /// Replaces the zero value of an already-bound static slot. The loader binds a static field
    /// before it can know a STRUCT-typed one's zero -- that is a zero instance, and no instance
    /// layout is final until every type in the assembly has been added -- so the struct-typed
    /// statics are revisited once they are. Silently ignores an out-of-range slot.
    pub fn set_static_default(&mut self, slot: usize, default: Value) {
        if let Some(existing) = self.static_defaults.get_mut(slot) {
            *existing = default;
        }
    }

    /// Reserves a static storage slot that belongs to NO metadata token, returning its index.
    ///
    /// A host needs this to park a value where managed code cannot reach it -- an incremental
    /// session roots its persistent instance in one, so the collector marks and relocates it. Taking
    /// the slot one past the end instead only holds while the module's static count is FIXED: a
    /// module that keeps materializing members hands out that very slot to the next static field it
    /// binds, and the host's value is then overwritten by a `.cctor` writing what it believes is its
    /// own storage.
    pub fn reserve_static_slot(&mut self, default: Value) -> usize {
        let slot = self.static_defaults.len();
        self.static_defaults.push(default);
        slot
    }

    /// Binds a static-field reference token in assembly `asm` to an EXISTING storage slot,
    /// without allocating a new one. This is the cross-assembly case: a program references a
    /// corlib static field by a `MemberRef` token, which the loader resolves by name to the
    /// slot [`Self::bind_static_field`] already assigned under the corlib's own `FieldDef`
    /// token, so the two tokens share one storage slot (the corlib `.cctor` writes it, the
    /// program reads it).
    pub fn bind_static_field_ref(&mut self, asm: u8, token: Token, slot: usize) {
        self.static_fields.insert(asm_key(asm, token.0), slot);
    }

    /// The storage slot of a static field token in assembly `asm`, if registered.
    #[must_use]
    pub fn static_field_slot(&self, asm: u8, token: Token) -> Option<usize> {
        {
        let key = asm_key(asm, token.0);
        self.frozen.static_fields.get(&self.arena, key).map(|slot| slot as usize).or_else(|| self.static_fields.get(&key).copied())
    }
    }

    /// How many static-field slots the module declares -- the cheap per-access guard the
    /// interpreter compares against the [`crate::interp::Vm`]'s live statics before deciding to
    /// seed them.
    #[must_use]
    pub fn static_field_count(&self) -> usize {
        #[cfg(feature = "code-in-place")]
        if let Some(baked) = &self.baked {
            return baked.static_count;
        }
        self.static_defaults.len()
    }

    /// The static fields' seed values, decoded/cloned ON THE SEEDING PATH ONLY (the per-access
    /// guard is [`Module::static_field_count`]): from the image's value trees on a baked module,
    /// from the loader's Vec on a live one.
    #[must_use]
    pub fn decode_static_defaults(&self) -> Vec<Value> {
        #[cfg(feature = "code-in-place")]
        if let Some(baked) = &self.baked {
            let mut at = baked.statics_offset;
            let mut seeds = Vec::with_capacity(baked.static_count);
            for _ in 0..baked.static_count {
                let Some((value, next)) = decode_value_tree(&self.arena, at, 0) else {
                    break;
                };
                seeds.push(value);
                at = next;
            }
            return seeds;
        }
        self.static_defaults.clone()
    }

    /// The zero values of all static fields, indexed by slot (to initialize storage).
    #[must_use]
    pub fn static_field_defaults(&self) -> &[Value] {
        &self.static_defaults
    }

    /// Records a static constructor (`.cctor`), which runs at its type's first access. The
    /// declaring type (already bound via [`Module::set_method_type`]) keys the lazy-trigger map.
    pub fn add_static_ctor(&mut self, method: MethodId) {
        if let Some(type_id) = self.method_type(method) {
            self.cctor_types.insert(type_id, method);
        }
        self.static_ctors.push(method);
    }

    /// The `.cctor` of `type_id`, if it declares one -- the lazy-initialization trigger map.
    #[must_use]
    pub fn cctor_of_type(&self, type_id: TypeId) -> Option<MethodId> {
        self.frozen
            .cctor_types
            .get(&self.arena, u64::from(type_id))
            .or_else(|| self.cctor_types.get(&type_id).copied())
    }

    /// Records the `[DllImport]` target of the bodyless PinvokeImpl method `token`.
    pub fn bind_pinvoke_target(&mut self, asm: u8, token: u32, target: PInvokeTarget) {
        self.pinvoke_targets.insert(asm_key(asm, token), target);
    }

    /// The `[DllImport]` target of the method `token` in assembly `asm`, if it is one.
    #[must_use]
    pub fn pinvoke_target(&self, asm: u8, token: u32) -> Option<&PInvokeTarget> {
        self.pinvoke_targets.get(&asm_key(asm, token))
    }

    /// Records that static storage slots `start..end` belong to `type_id`, so a static
    /// access can trigger that type's lazy `.cctor`.
    pub fn bind_static_slot_range(&mut self, start: u32, end: u32, type_id: TypeId) {
        if end > start {
            self.static_slot_types.push((start, end, type_id));
        }
    }

    /// The type owning static storage slot `slot`, if recorded.
    #[must_use]
    pub fn type_of_static_slot(&self, slot: usize) -> Option<TypeId> {
        let slot = u32::try_from(slot).ok()?;
        self.frozen
            .static_slot_types
            .get(&self.arena, slot)
            .or_else(|| {
                self.static_slot_types
                    .iter()
                    .find(|&&(start, end, _)| slot >= start && slot < end)
                    .map(|&(_, _, type_id)| type_id)
            })
    }

    /// Records `type_id`'s `Finalize` method (its destructor), so allocating an instance
    /// registers it for finalization and the collector can run it on reclamation.
    pub fn set_finalizer(&mut self, type_id: TypeId, method: MethodId) {
        self.finalizers.insert(type_id, method);
    }

    /// The `Finalize` an instance of `type_id` runs when it is finalized: the one its type declares,
    /// or else the nearest one a base type declares. A type with no destructor of its own inherits
    /// its base's, and is finalized (ECMA-334 17.12: when an instance is destructed, the destructors
    /// in its inheritance chain are called). `None` when no type in the chain declares one --
    /// System.Object's own `Finalize` is never recorded.
    #[must_use]
    pub fn finalizer_of(&self, type_id: TypeId) -> Option<MethodId> {
        if self.frozen.finalizers.entries == 0 && self.finalizers.is_empty() {
            return None;
        }
        let mut current = Some(type_id);
        for _ in 0..=self.type_count() {
            let id = current?;
            if let Some(method) = self.declared_finalizer(id) {
                return Some(method);
            }
            current = self.type_base(id);
        }
        None
    }

    /// The `Finalize` `type_id` itself declares, as [`Self::set_finalizer`] recorded it.
    fn declared_finalizer(&self, type_id: TypeId) -> Option<MethodId> {
        self.frozen.finalizers.get(&self.arena, type_id as u64).or_else(|| self.finalizers.get(&type_id).copied())
    }

    /// Records that the type `token` in assembly `asm` IS an enum, before or without any constant:
    /// an enum with no members is still an enum.
    pub fn mark_enum(&mut self, asm: u8, token: u32) {
        self.enum_constants.entry(asm_key(asm, token)).or_default();
    }

    /// Records that the enum type `token` in assembly `asm` has a constant `name` with
    /// underlying `value`.
    pub fn set_enum_constant(&mut self, asm: u8, token: u32, value: i64, name: String) {
        let constants = self.enum_constants.entry(asm_key(asm, token)).or_default();
        let place = constants.partition_point(|(other, _)| *other <= value);
        constants.insert(place, (value, name));
    }

    /// The name of the constant with underlying `value` in the enum type `token` of
    /// assembly `asm`, if any.
    #[must_use]
    pub fn enum_value_name(&self, asm: u8, token: u32, value: i64) -> Option<&str> {
        self.enum_value_name_by_handle(asm_key(asm, token), value)
    }

    /// The name of the constant with underlying `value`, the first of several, in the enum type identified by an
    /// already-asm-folded `handle` (the box tag / `RuntimeTypeHandle` an intrinsic holds, so it
    /// keys the map directly rather than re-folding a raw token).
    #[must_use]
    pub fn enum_value_name_by_handle(&self, handle: u64, value: i64) -> Option<&str> {
        if let Some((offset, count)) = self.frozen.enum_constants.get(&self.arena, handle) {
            for index in 0..count as usize {
                let at = offset as usize + index * 16;
                if self.arena.read_u64(at).map(|bits| bits as i64) == Some(value) {
                    let id = self.arena.read_u32(at + 8)?;
                    return self.frozen.name_pool.str_at(&self.arena, id);
                }
            }
            return None;
        }
        self.enum_constants
            .get(&handle)
            .and_then(|constants| constants.iter().find(|(of, _)| *of == value))
            .map(|(_, name)| name.as_str())
    }

    /// The name of the constant with underlying `value` in the enum named by `handle`, resolving
    /// ACROSS assemblies: first the direct handle (the same-assembly case, where the box tag /
    /// constraint token equals the enum's own folded `TypeDef` token), then -- on a miss -- the
    /// enum's CANONICAL handle reached through the shared [`TypeId`]. A program boxing or calling
    /// `.ToString()` on a CORLIB enum (e.g. `DayOfWeek`) carries that enum's `TypeRef` in the
    /// program's token space, which keys nothing in `enum_constants` (the constants were recorded
    /// under the corlib's `TypeDef`); mapping `handle -> TypeId -> canonical handle` lands on the
    /// corlib entry, so the member name resolves like .NET rather than falling back to the number.
    #[must_use]
    pub fn enum_value_name_resolved(&self, handle: u64, value: i64) -> Option<&str> {
        if let Some(name) = self.enum_value_name_by_handle(handle, value) {
            return Some(name);
        }
        self.enum_value_name_by_handle(self.canonical_type_handle(handle)?, value)
    }

    /// The underlying value of the constant named `name` in the enum type `token` of
    /// assembly `asm`, if any -- the reverse of [`Self::enum_value_name`], for `Enum.Parse`.
    #[must_use]
    pub fn enum_value_by_name(
        &self,
        asm: u8,
        token: u32,
        name: &str,
        ignore_case: bool,
    ) -> Option<i64> {
        self.enum_value_by_name_handle(asm_key(asm, token), name, ignore_case)
    }

    /// The underlying value of the constant named `name` in the enum type identified by an
    /// already-asm-folded `handle` -- the by-handle form for an intrinsic holding a folded tag.
    /// Resolves across assemblies, as [`Self::enum_value_name_resolved`] does: a program's
    /// `typeof(DayOfWeek)` carries the corlib enum's `TypeRef` in the program's token space, and
    /// the members are recorded under the corlib's `TypeDef`.
    #[must_use]
    pub fn enum_value_by_name_handle(
        &self,
        handle: u64,
        name: &str,
        ignore_case: bool,
    ) -> Option<i64> {
        for (value, constant) in self.enum_members_resolved(handle)? {
            let matched = if ignore_case {
                constant.eq_ignore_ascii_case(name)
            } else {
                constant == name
            };
            if matched {
                return Some(value);
            }
        }
        None
    }

    /// The members of exactly the enum `handle` names (no cross-assembly resolution), ordered
    /// ascending by value: the frozen run materialized, else the builder map.
    fn enum_members_resolved_direct(&self, handle: u64) -> Option<Vec<(i64, String)>> {
        if let Some((offset, count)) = self.frozen.enum_constants.get(&self.arena, handle) {
            return Some(
                (0..count as usize)
                    .filter_map(|index| {
                        let at = offset as usize + index * 16;
                        let value = self.arena.read_u64(at)? as i64;
                        let name = self
                            .frozen
                            .name_pool
                            .str_at(&self.arena, self.arena.read_u32(at + 8)?)?;
                        Some((value, String::from(name)))
                    })
                    .collect(),
            );
        }
        self.enum_constants.get(&handle).cloned()
    }

    /// Whether the type named by `handle` is an enum -- it has at least one recorded constant --
    /// resolving ACROSS assemblies like [`Self::enum_value_name_resolved`] (the program's
    /// `TypeRef` to a corlib enum maps through the shared [`TypeId`] to the corlib's entry). The
    /// constrained-`ToString` path needs this to tell an enum (whose `ToString` renders the
    /// underlying NUMBER when no member matches) from a plain value type (whose inherited
    /// `ValueType.ToString` renders the type NAME).
    #[must_use]
    pub fn is_enum_by_handle(&self, handle: u64) -> bool {
        let known = |handle: u64| {
            self.frozen.enum_constants.get(&self.arena, handle).is_some()
                || self.enum_constants.contains_key(&handle)
        };
        if known(handle) {
            return true;
        }
        self.canonical_type_handle(handle).is_some_and(known)
    }

    /// The constant map of the enum named by `handle`, resolving ACROSS assemblies the same way
    /// [`Self::enum_value_name_resolved`] does: the direct handle (same-assembly), then -- on a
    /// miss -- the enum's CANONICAL handle via the shared [`TypeId`] (a program naming a corlib
    /// enum by `TypeRef`). The map is `value -> name`, ordered ascending by value (a `BTreeMap`),
    /// which is the order `Enum.GetNames` / `GetValues` report and the flags formatter walks.
    fn enum_members_resolved(&self, handle: u64) -> Option<Vec<(i64, String)>> {
        if let Some(members) = self.enum_members_resolved_direct(handle) {
            return Some(members);
        }
        self.enum_members_resolved_direct(self.canonical_type_handle(handle)?)
    }

    /// Records for the enum that `handle` names what is recorded for the one that `definition` names: its constants, its width, its
    /// sign and its `[Flags]`.
    ///
    /// An enum that stands in a generic type is a type of its own in each construction of that type (ECMA-335 6th ed I.10.7.1, Nested
    /// types and type parameter re-declaration), and metadata has its constants once, for the definition.
    pub fn copy_enum(&mut self, definition: u64, handle: u64) {
        let Some(members) = self.enum_members_resolved_direct(definition) else {
            return;
        };
        self.enum_constants.insert(handle, members);
        if let Some(width) = self.enum_width_of(definition) {
            self.enum_widths.insert(handle, width);
        }
        if self.enum_flags_contains(definition) {
            self.enum_flags.insert(handle);
        }
        if self.enum_unsigned_contains(definition) {
            self.enum_unsigned.insert(handle);
        }
        if self.enum_wide_contains(definition) {
            self.enum_wide.insert(handle);
        }
    }

    /// Records that the enum type `token` in assembly `asm` carries `[FlagsAttribute]`.
    pub fn set_enum_flags(&mut self, asm: u8, token: u32) {
        self.enum_flags.insert(asm_key(asm, token));
    }

    /// Whether the enum named by `handle` carries `[FlagsAttribute]`, resolving across assemblies
    /// (direct handle, then the canonical handle via the shared [`TypeId`]) like the name lookups.
    #[must_use]
    pub fn enum_is_flags_by_handle(&self, handle: u64) -> bool {
        if self.enum_flags_contains(handle) {
            return true;
        }
        self.canonical_type_handle(handle)
            .is_some_and(|canonical| self.enum_flags_contains(canonical))
    }

    /// Records the underlying byte `width` (1/2/4/8) of the enum type `token` in assembly `asm`.
    pub fn set_enum_width(&mut self, asm: u8, token: u32, width: u8) {
        self.enum_widths.insert(asm_key(asm, token), width);
    }

    /// Records that the enum type named by `token` in assembly `asm` has an UNSIGNED underlying
    /// type (`byte`/`ushort`/`uint`/`ulong`), read from its members' constant types at load.
    pub fn set_enum_unsigned(&mut self, asm: u8, token: u32) {
        self.enum_unsigned.insert(asm_key(asm, token));
    }

    /// The exact underlying [`CastPrim`] of the enum named by `handle` (resolving across
    /// assemblies), or `None` if the handle names no known enum. `unbox.any` normalizes an
    /// enum side to this before comparing: a box of an `int`-backed enum unboxes as that enum,
    /// any same-underlying enum, or exactly `int` -- and nothing else.
    #[must_use]
    pub fn enum_underlying_prim_by_handle(&self, handle: u64) -> Option<CastPrim> {
        if !self.is_enum_by_handle(handle) {
            return None;
        }
        let unsigned = self.enum_unsigned_contains(handle)
            || self
                .canonical_type_handle(handle)
                .is_some_and(|canonical| self.enum_unsigned_contains(canonical));
        Some(match (self.enum_width_by_handle(handle), unsigned) {
            (1, false) => CastPrim::I1,
            (1, true) => CastPrim::U1,
            (2, false) => CastPrim::I2,
            (2, true) => CastPrim::U2,
            (8, false) => CastPrim::I8,
            (8, true) => CastPrim::U8,
            (_, false) => CastPrim::I4,
            (_, true) => CastPrim::U4,
        })
    }

    /// `value`, a value of the enum named by `handle` as a box or the evaluation stack holds it,
    /// read with the sign of the enum's declared underlying type: an unsigned type's bits
    /// zero-extended, so a `uint` enum's 0xFFFFFFFF is 4294967295, the value its member is recorded
    /// under, and a signed type's bits sign-extended. An eight-byte type, or a handle that names no
    /// enum, leaves it as it is.
    #[must_use]
    pub fn enum_value_declared(&self, handle: u64, value: i64) -> i64 {
        match self.enum_underlying_prim_by_handle(handle) {
            Some(CastPrim::I1) => i64::from(value as i8),
            Some(CastPrim::U1) => i64::from(value as u8),
            Some(CastPrim::I2) => i64::from(value as i16),
            Some(CastPrim::U2) => i64::from(value as u16),
            Some(CastPrim::I4) => i64::from(value as i32),
            Some(CastPrim::U4) => i64::from(value as u32),
            _ => value,
        }
    }

    /// A value of the enum named by `handle` as .NET prints it when no member names it: in
    /// decimal, and unsigned for a `ulong` enum, whose values above `long.MaxValue` are held by
    /// their bit pattern.
    #[must_use]
    pub fn enum_value_text(&self, handle: u64, value: i64) -> String {
        if matches!(self.enum_underlying_prim_by_handle(handle), Some(CastPrim::U8)) {
            (value as u64).to_string()
        } else {
            value.to_string()
        }
    }

    /// The underlying byte width of the enum named by `handle` (resolving across assemblies),
    /// defaulting to 4 (`int`) when unknown -- the width `Enum.Format`'s "X" zero-pads to.
    #[must_use]
    pub fn enum_width_by_handle(&self, handle: u64) -> u8 {
        if let Some(width) = self.enum_width_of(handle) {
            return width;
        }
        self.canonical_type_handle(handle)
            .and_then(|canonical| self.enum_width_of(canonical))
            .unwrap_or(4)
    }

    /// One enum handle's recorded byte width, frozen table first.
    fn enum_width_of(&self, handle: u64) -> Option<u8> {
        self.frozen
            .enum_widths
            .get(&self.arena, handle)
            .map(|width| width as u8)
            .or_else(|| self.enum_widths.get(&handle).copied())
    }

    /// Whether the enum named by `handle` has an unsigned underlying type, frozen set first.
    fn enum_unsigned_contains(&self, handle: u64) -> bool {
        self.frozen.enum_unsigned.contains(&self.arena, handle) || self.enum_unsigned.contains(&handle)
    }

    /// Whether the enum named by `handle` carries `[Flags]`, frozen set first.
    fn enum_flags_contains(&self, handle: u64) -> bool {
        self.frozen.enum_flags.contains(&self.arena, handle) || self.enum_flags.contains(&handle)
    }

    /// Whether the enum named by `handle` has a 64-bit underlying type, frozen set first.
    fn enum_wide_contains(&self, handle: u64) -> bool {
        self.frozen.enum_wide.contains(&self.arena, handle) || self.enum_wide.contains(&handle)
    }

    /// The enum's members as `(value, name)` pairs in the order `Enum.GetNames` and
    /// `Enum.GetValues` report: by each member's binary value read as unsigned at the enum's width.
    /// Resolves across assemblies; `None` if the handle names no known enum.
    #[must_use]
    pub fn enum_members_by_handle(&self, handle: u64) -> Option<Vec<(i64, String)>> {
        self.enum_members_in_order(handle)
    }

    /// The enum's members in .NET's order: by each member's binary value read as unsigned at the
    /// enum's own width. So a signed enum's negative members come after its positive ones (an
    /// `sbyte` enum's -5 is 251), and a `ulong` enum's members, recorded by their bit pattern, are
    /// ordered by the unsigned value.
    fn enum_members_in_order(&self, handle: u64) -> Option<Vec<(i64, String)>> {
        let mut members = self.enum_members_resolved(handle)?;
        let width = u32::from(self.enum_width_by_handle(handle).clamp(1, 8));
        let mask = u64::MAX >> (64 - width * 8);
        members.sort_by_key(|(value, _)| (*value as u64) & mask);
        Some(members)
    }

    /// Renders `value` as `Enum.ToString` / the "G" format does: for a `[Flags]` enum, the
    /// comma-joined member names the value decomposes into (`Enum.FormatFlags`); otherwise the
    /// single member name. `None` when no name applies (the caller renders the underlying number,
    /// matching .NET's fallback). Resolves across assemblies. `flags` forces the flags algorithm
    /// regardless of the attribute (the "F" format).
    #[must_use]
    pub fn enum_name_or_flags(&self, handle: u64, value: i64, flags: bool) -> Option<String> {
        let constants = self.enum_members_in_order(handle)?;
        if flags || self.enum_is_flags_by_handle(handle) {
            let unsigned_wide = matches!(self.enum_underlying_prim_by_handle(handle), Some(CastPrim::U8));
            Some(format_flag_names(&constants, value, unsigned_wide))
        } else {
            constants
                .iter()
                .find(|(member, _)| *member == value)
                .map(|(_, name)| name.clone())
        }
    }

    /// Records that the enum type `token` in assembly `asm` has a 64-bit underlying type
    /// (long / ulong).
    pub fn set_enum_wide(&mut self, asm: u8, token: u32) {
        self.enum_wide.insert(asm_key(asm, token));
    }

    /// Whether the enum type identified by an already-asm-folded `handle` has a 64-bit underlying
    /// type (long / ulong) -- the by-handle form for an intrinsic holding a folded tag. Resolves
    /// across assemblies, as [`Self::enum_is_flags_by_handle`] does.
    #[must_use]
    pub fn enum_is_wide_by_handle(&self, handle: u64) -> bool {
        if self.enum_wide_contains(handle) {
            return true;
        }
        self.canonical_type_handle(handle)
            .is_some_and(|canonical| self.enum_wide_contains(canonical))
    }

    /// Records the [`BoxedPrimitive`] display kind of a `box` operand type token in assembly `asm`
    /// (`System.Boolean` / `System.Char`), so a boxed value of that type displays as `"True"` /
    /// `"False"` or its character rather than its raw underlying `Int32`. The loader derives the
    /// kind from the operand's metadata type name at load; only these two primitives are recorded.
    pub fn bind_box_primitive(&mut self, asm: u8, token: Token, kind: BoxedPrimitive) {
        self.box_primitives.insert(asm_key(asm, token.0), kind);
    }

    /// The [`BoxedPrimitive`] display kind of the box whose value type's asm-folded token is
    /// `handle` -- the token an [`Object::Boxed`](crate::Object::Boxed) carries -- if the loader
    /// recorded one. `None` for any other boxed value type (a plain integer, an enum, a struct),
    /// which renders through its normal display path.
    #[must_use]
    pub fn box_primitive_by_handle(&self, handle: u64) -> Option<BoxedPrimitive> {
        if let Some(kind) = self.frozen.box_primitives.get(&self.arena, handle) {
            return match kind {
                0 => Some(BoxedPrimitive::Boolean),
                1 => Some(BoxedPrimitive::Char),
                _ => None,
            };
        }
        self.box_primitives.get(&handle).copied()
    }

    /// Records the [`TypeId`] of an [`IntrinsicType`], so an object this runtime represents
    /// structurally can name its runtime type: a `callvirt` on a heap string dispatches through
    /// String's vtable, and one on an array receiver through `System.Array`'s.
    ///
    /// Called by BOTH loaders. The eager one walks every type it loads; the lazy one materializes
    /// a member at a time and must record the same fact as it goes, or the two tiers answer the
    /// same program differently -- which is the divergence `lazy_program_corlib` exists to catch.
    pub fn set_intrinsic_type_id(&mut self, which: IntrinsicType, id: TypeId) {
        self.intrinsic_type_ids.insert(which.key(), id);
        if matches!(which, IntrinsicType::String) {
            self.string_type_id = Some(id);
        }
    }

    /// The recorded [`TypeId`] of an [`IntrinsicType`], if a loaded assembly defined it.
    ///
    /// This is the type the object DISPATCHES as, which is its exact type only where
    /// [`IntrinsicType::is_exact`] says so. A caller answering `GetType()` must ask that first:
    /// `System.Array` is the right receiver type for an `int[]` and the wrong `GetType()`.
    #[must_use]
    pub fn intrinsic_type_id(&self, which: IntrinsicType) -> Option<TypeId> {
        self.frozen
            .intrinsic_type_ids
            .get(&self.arena, which.key())
            .or_else(|| self.intrinsic_type_ids.get(&which.key()).copied())
    }

    /// Records the canonical `TypeDef` `token` of a primitive value type a corlib defines (in
    /// assembly `asm`), keyed by the [`Value`] kind it loads as, so `System.Array.GetValue` can
    /// box an element with its real value-type identity. The token is asm-folded to match the
    /// key `type_id_by_handle` resolves a box's tag through. `kind` is a zero value of the
    /// representative kind (`Value::Int32(0)` for `System.Int32`, etc.); a non-primitive kind is
    /// ignored.
    pub fn set_primitive_type_token(&mut self, asm: u8, token: Token, kind: &Value) {
        let handle = asm_key(asm, token.0);
        match kind {
            Value::Int32(_) => self.primitive_int32_token = Some(handle),
            Value::Int64(_) => self.primitive_int64_token = Some(handle),
            Value::NativeInt(_) => self.primitive_native_int_token = Some(handle),
            #[cfg(feature = "float")]
            Value::Float(_) => self.primitive_float_token = Some(handle),
            _ => {}
        }
    }

    /// The canonical (asm-folded) `TypeDef` token of the primitive value type the boxed
    /// `value`'s [`Value`] kind represents, if a corlib defined it -- the type tag
    /// `System.Array.GetValue` stamps on the box it returns for a value-type element. `None`
    /// when no corlib registered the kind (then the element boxes with a placeholder tag, as
    /// before).
    #[must_use]
    pub fn primitive_type_token(&self, value: &Value) -> Option<u64> {
        match value {
            Value::Int32(_) => self.primitive_int32_token,
            Value::Int64(_) => self.primitive_int64_token,
            Value::NativeInt(_) => self.primitive_native_int_token,
            #[cfg(feature = "float")]
            Value::Float(_) => self.primitive_float_token,
            _ => None,
        }
    }

    /// The static constructors, in the order to run them.
    #[must_use]
    pub fn static_ctors(&self) -> &[MethodId] {
        &self.static_ctors
    }

    /// Whether this module fires each type initializer at its type's first access, the lazy
    /// initialization of ECMA-335 II.10.5.3.
    ///
    /// A loaded module always does. A baked image does when it carries the trigger tables, which
    /// every image baked since they were added does. An image baked before them does not: its
    /// static constructors must run before its entry point, which [`crate::boot_baked`] does.
    #[must_use]
    pub fn initializes_types_on_first_access(&self) -> bool {
        #[cfg(feature = "code-in-place")]
        {
            self.baked.is_none() || self.baked_first_access_init
        }
        #[cfg(not(feature = "code-in-place"))]
        {
            true
        }
    }

    /// Whether this module BOOTED from a baked image ([`Module::from_baked`]) rather than
    /// being built by the loader.
    #[must_use]
    pub fn is_baked(&self) -> bool {
        #[cfg(feature = "code-in-place")]
        {
            self.baked.is_some()
        }
        #[cfg(not(feature = "code-in-place"))]
        {
            false
        }
    }

    /// Records `type_id`'s base type, for subtype checks.
    pub fn set_type_base(&mut self, type_id: TypeId, base: Option<TypeId>) {
        if let Some(info) = self.types.get_mut(type_id as usize) {
            info.base = base;
        }
    }

    /// Marks `type_id` as a value type (a struct / primitive), so a `callvirt` to one of its
    /// own instance methods on a boxed receiver auto-unboxes `this` to a managed pointer.
    pub fn set_type_is_value_type(&mut self, type_id: TypeId, value_type: bool) {
        if let Some(info) = self.types.get_mut(type_id as usize) {
            info.value_type = value_type;
        }
    }

    /// Whether `type_id` is a value type (a struct / primitive / enum), as recorded at load.
    ///
    /// [`Module::method_declares_value_type`] asks the same question of a METHOD's declaring type
    /// and is the older caller; this is the direct form, for a token whose type is in hand.
    #[must_use]
    pub fn type_is_value_type(&self, type_id: TypeId) -> bool {
        #[cfg(feature = "code-in-place")]
        if self.baked.is_some() {
            return self
                .baked_type_record(type_id)
                .is_some_and(|(_, flags, _, _)| flags & 1 != 0);
        }
        self.types
            .get(type_id as usize)
            .is_some_and(|info| info.value_type)
    }

    /// The zero value of the PRIMITIVE `type_id` is, if a corlib registered that type for a
    /// [`Value`] kind.
    ///
    /// The inverse of [`Module::primitive_type_token`], over the same four recorded tokens. Only
    /// the kinds whose zero DIFFERS need an entry: `bool`, `char`, `byte` and `short` all load as
    /// `Value::Int32`, so a primitive this cannot name still takes the `Int32` zero its caller
    /// falls back to.
    ///
    #[must_use]
    pub fn primitive_zero_of_type(&self, type_id: TypeId) -> Option<Value> {
        let is = |token: Option<u64>| {
            token.and_then(|handle| self.type_id_by_handle(handle)) == Some(type_id)
        };
        if is(self.primitive_int64_token) {
            return Some(Value::Int64(0));
        }
        if is(self.primitive_native_int_token) {
            return Some(Value::NativeInt(0));
        }
        #[cfg(feature = "float")]
        if is(self.primitive_float_token) {
            return Some(Value::Float(0.0));
        }
        if is(self.primitive_int32_token) {
            return Some(Value::Int32(0));
        }
        match self.type_full_name(type_id)? {
            "System.Boolean" | "System.Byte" | "System.SByte" | "System.Int16" | "System.UInt16"
            | "System.Char" | "System.Int32" | "System.UInt32" => Some(Value::Int32(0)),
            "System.Int64" | "System.UInt64" => Some(Value::Int64(0)),
            "System.IntPtr" | "System.UIntPtr" => Some(Value::NativeInt(0)),
            #[cfg(feature = "float")]
            "System.Double" => Some(Value::Float(0.0)),
            #[cfg(feature = "float")]
            "System.Single" => Some(Value::Single(0.0)),
            _ => None,
        }
    }

    /// Whether `method`'s declaring type is a value type. A `callvirt` that resolves to such a
    /// method on a boxed receiver must hand `this` as a managed pointer into the box (III.4.2),
    /// not the box reference itself, so the body's `ldarg.0; ldind.*` reads the boxed value.
    #[must_use]
    pub fn method_declares_value_type(&self, method: MethodId) -> bool {
        let Some(type_id) = self.method_type(method) else {
            return false;
        };
        #[cfg(feature = "code-in-place")]
        if self.baked.is_some() {
            return self
                .baked_type_record(type_id)
                .is_some_and(|(_, flags, _, _)| flags & 1 != 0);
        }
        self.types
            .get(type_id as usize)
            .is_some_and(|info| info.value_type)
    }

    /// The `index`th direct interface of `type_id` (frozen run first, builder during load),
    /// `None` past the end -- the allocation-free iteration the subtype walks use.
    #[must_use]
    pub fn type_interface_at(&self, type_id: TypeId, index: usize) -> Option<TypeId> {
        if let Some(packed) = self.frozen.interface_runs.get(&self.arena, type_id) {
            let offset = ((packed >> 32) as usize).checked_sub(1)?;
            let count = (packed & 0xFFFF_FFFF) as usize;
            if index < count {
                return self.arena.read_u32(offset + index * 4);
            }
            return None;
        }
        self.types
            .get(type_id as usize)?
            .interfaces
            .get(index)
            .copied()
    }

    /// Records the interfaces `type_id` directly implements (resolved to module [`TypeId`]s),
    /// so `castclass` / `isinst` to an interface can test the implements relation.
    pub fn set_type_interfaces(&mut self, type_id: TypeId, interfaces: Vec<TypeId>) {
        if let Some(info) = self.types.get_mut(type_id as usize) {
            info.interfaces = interfaces;
        }
    }

    /// Adds `interfaces` to the ones `type_id` already records, skipping any it records already --
    /// for a pass that learns an interface later than the walk that recorded the rest (a constructed
    /// generic interface, which names an instantiation the load walk could not yet resolve).
    pub fn add_type_interfaces(&mut self, type_id: TypeId, interfaces: &[TypeId]) {
        if let Some(info) = self.types.get_mut(type_id as usize) {
            for &interface in interfaces {
                if !info.interfaces.contains(&interface) {
                    info.interfaces.push(interface);
                }
            }
        }
    }

    /// Binds a `TypeDef` token in assembly `asm` to its [`TypeId`] (for `castclass` / `isinst`),
    /// and records the reverse handle (the first token bound to a type id) so
    /// `Object.GetType()` can recover a reference instance's `Type` handle.
    pub fn bind_type_token(&mut self, asm: u8, token: Token, type_id: TypeId) {
        let handle = asm_key(asm, token.0);
        self.type_tokens.insert(handle, type_id);
        self.type_handles.entry(type_id).or_insert(handle);
    }

    /// The asm-folded `TypeDef` token (the `Type` handle) of `type_id`, if one was bound --
    /// what `Object.GetType()` hands back for a reference instance so a following `.Name`
    /// resolves through the same path `typeof(T).Name` uses.
    #[must_use]
    pub fn type_handle_of(&self, type_id: TypeId) -> Option<u64> {
        self.frozen.type_handles.get(&self.arena, type_id).or_else(|| self.type_handles.get(&type_id).copied())
    }

    /// Records that `type_id` is an instantiation of `System.Nullable<T>` whose underlying type
    /// `T` has the asm-folded handle `underlying`.
    ///
    /// Bound where the instantiation's identity is created, so every token that later names it --
    /// a closed `TypeSpec` in a program, a synthetic token in a rewritten body -- reaches the same
    /// answer through [`Module::type_id_of`].
    pub fn bind_nullable_underlying(&mut self, type_id: TypeId, underlying: u64) {
        self.nullable_underlying.insert(type_id, underlying);
    }

    /// The asm-folded handle of `T` when `type_id` is an instantiation of `System.Nullable<T>`,
    /// else `None`.
    ///
    /// `Some` IS the "this type is a nullable" test, which is what the four instruction-set arms
    /// that special-case one (III.4.1 `box`, III.4.3 `castclass`, III.4.6 `isinst`, III.4.32 /
    /// III.4.33 `unbox` / `unbox.any`) ask first.
    #[must_use]
    pub fn nullable_underlying(&self, type_id: TypeId) -> Option<u64> {
        self.frozen
            .nullable_underlying
            .get(&self.arena, u64::from(type_id))
            .map(|(high, low)| (u64::from(high) << 32) | u64::from(low))
            .or_else(|| self.nullable_underlying.get(&type_id).copied())
    }

    /// The [`TypeId`] a type token in assembly `asm` names, if it is a same-module type.
    #[must_use]
    pub fn type_id_of(&self, asm: u8, token: Token) -> Option<TypeId> {
        self.type_id_by_handle(asm_key(asm, token.0))
    }

    /// The [`TypeId`] an already-asm-folded type-token handle names, if it is a declared type.
    /// (A boxed value carries its value type's folded token; this maps it back to a [`TypeId`]
    /// so a cast on the box can consult the value type's implemented interfaces.)
    #[must_use]
    pub fn type_id_by_handle(&self, handle: u64) -> Option<TypeId> {
        self.frozen.type_tokens.get(&self.arena, handle).or_else(|| self.type_tokens.get(&handle).copied())
    }

    /// The DEFINING assembly's handle for the type `handle` names, when `handle` reaches it from
    /// somewhere else -- `None` when `handle` is already canonical, names no declared type, or
    /// the type has no recorded defining handle.
    ///
    /// `ldtoken` folds the EXECUTING assembly's id onto its token operand, so the runtime type
    /// handle for a type `T` another assembly declares is in the naming assembly's `TypeRef` space,
    /// while every load-time record for `T` is keyed by the DEFINING assembly's `TypeDef` handle.
    /// Mapping `handle -> TypeId -> defining handle` crosses that gap; a lookup keyed by a type
    /// handle wants it as a FALLBACK after its direct hit, never instead of one, so a
    /// same-assembly answer is reached without the indirection and cannot be displaced by it.
    /// This lookup rule is separate from interning the `System.Type` reference returned to
    /// managed code: the original metadata tokens remain valid keys for their own records.
    ///
    /// The `Some` case is exactly "these are two names for one type", which is why the callers
    /// can retry against it without a second identity test.
    #[must_use]
    pub(crate) fn canonical_type_handle(&self, handle: u64) -> Option<u64> {
        let canonical = self.type_handle_of(self.type_id_by_handle(handle)?)?;
        (canonical != handle).then_some(canonical)
    }

    /// Whether `sub` is `ancestor` or a type derived from it, walking the base chain.
    /// Bounded by the type count so malformed cyclic metadata cannot loop forever.
    ///
    /// Both the step and the bound go through the accessors rather than the builder's `types`
    /// vector, because a BAKED module does not have one: its type records live in the arena, and
    /// reading the vector directly finds an empty table. That failed in a way designed to be
    /// missed -- the first comparison is against `sub` itself, so an exact-type cast still
    /// answered true while every cast to a base answered false.
    #[must_use]
    pub fn is_subtype(&self, sub: TypeId, ancestor: TypeId) -> bool {
        let mut current = Some(sub);
        for _ in 0..=self.type_count() {
            match current {
                Some(type_id) if type_id == ancestor => return true,
                Some(type_id) => current = self.type_base(type_id),
                None => break,
            }
        }
        false
    }

    /// Records that the constructed interface or delegate `type_id` stands for `other` by variance: an `IEnumerable<string>` for an
    /// `IEnumerable<object>`. Every type test then finds it as it finds an interface that another one extends.
    pub fn add_variant(&mut self, type_id: TypeId, other: TypeId) {
        if (0..).map_while(|index| self.type_interface_at(type_id, index)).all(|listed| listed != other) {
            self.variants.insert((type_id, other));
        }
    }

    /// Whether `type_id` implements `interface_id` -- directly, by inheriting an
    /// implementation from a base type, or because an implemented interface itself extends
    /// `interface_id` or stands for it by variance. Walks `type_id`'s base chain (a type matches when it lists
    /// `interface_id` among the interfaces it implements, recorded by
    /// [`Self::set_type_interfaces`]) AND the interface-extends-interface graph reachable
    /// from each implemented interface.
    ///
    #[must_use]
    pub fn implements_interface(&self, type_id: TypeId, interface_id: TypeId) -> bool {
        let mut visited = Vec::new();
        let variants = |of: TypeId| self.variants.range((of, 0)..=(of, TypeId::MAX)).map(|&(_, other)| other);
        let mut pending: Vec<TypeId> = variants(type_id).collect();

        let mut current = Some(type_id);
        for _ in 0..=self.type_count() {
            match current {
                Some(id) => {
                    for index in 0.. {
                        let Some(iface) = self.type_interface_at(id, index) else {
                            break;
                        };
                        if !pending.contains(&iface) {
                            pending.push(iface);
                        }
                    }
                    current = self.type_base(id);
                }
                None => break,
            }
        }

        while let Some(iface) = pending.pop() {
            if iface == interface_id {
                return true;
            }
            if visited.contains(&iface) {
                continue;
            }
            visited.push(iface);
            for index in 0.. {
                let Some(base_iface) = self.type_interface_at(iface, index) else {
                    break;
                };
                if !visited.contains(&base_iface) {
                    pending.push(base_iface);
                }
            }
            pending.extend(variants(iface).filter(|other| !visited.contains(other)));
        }
        false
    }

    /// Records `type_id`'s methods keyed by signature, for interface / abstract
    /// dispatch (the map should include inherited methods).
    pub fn set_sig_methods(&mut self, type_id: TypeId, methods: BTreeMap<String, MethodId>) {
        let interned: BTreeMap<u32, MethodId> = methods
            .into_iter()
            .map(|(key, method)| (self.intern_sig(&key), method))
            .collect();
        if let Some(info) = self.types.get_mut(type_id as usize) {
            info.sig_methods = interned;
        }
    }

    /// One type's signature-keyed VIRTUAL instance methods, as TEXT keys -- the seed a type
    /// built AFTER this one inherits when the two are laid out in separate passes.
    ///
    /// [`Module::set_sig_methods`] interns its keys, and [`Module::sig_dispatch`] takes an
    /// interned id, so neither can hand a later builder the map it has to extend. A type
    /// deriving from a CONSTRUCTED GENERIC base is exactly that case: its base's identity does
    /// not exist until the monomorphizer has emitted it, so the derived type's own maps are
    /// built in a second pass that has to start from what the base ended up with.
    #[must_use]
    pub fn sig_method_keys(&self, type_id: TypeId) -> Vec<(String, MethodId)> {
        self.sig_run_keys(self.frozen.sig_virtual_runs, type_id).unwrap_or_else(|| {
            self.types
                .get(type_id as usize)
                .map(|info| {
                    info.sig_methods
                        .iter()
                        .map(|(sig, method)| (self.sig_text(*sig), *method))
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    /// [`Module::sig_method_keys`] for the NON-VIRTUAL instance map.
    #[must_use]
    pub fn sig_method_keys_nonvirtual(&self, type_id: TypeId) -> Vec<(String, MethodId)> {
        self.sig_run_keys(self.frozen.sig_nonvirtual_runs, type_id).unwrap_or_else(|| {
            self.types
                .get(type_id as usize)
                .map(|info| {
                    info.sig_methods_nonvirtual
                        .iter()
                        .map(|(sig, method)| (self.sig_text(*sig), *method))
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    /// One type's frozen `(SigId, method)` run as text keys, or `None` when the freeze recorded
    /// none -- in which case the caller reads the builder's own map instead.
    fn sig_run_keys(&self, runs: DenseU64Column, type_id: TypeId) -> Option<Vec<(String, MethodId)>> {
        let packed = runs.get(&self.arena, type_id)?;
        let offset = ((packed >> 32) as usize).checked_sub(1)?;
        let count = (packed & 0xFFFF_FFFF) as usize;
        Some(
            (0..count)
                .filter_map(|index| {
                    Some((
                        self.sig_text(self.arena.read_u32(offset + index * 8)?),
                        self.arena.read_u32(offset + index * 8 + 4)?,
                    ))
                })
                .collect(),
        )
    }

    /// Adds ONE entry to `type_id`'s dispatch map, leaving the rest intact -- the incremental
    /// counterpart of [`Module::set_sig_methods`]. A lazily-resolved session learns which
    /// signatures it actually dispatches as it goes, so it tops a type's map up when a later
    /// submission introduces a new one rather than rebuilding (or over-building) the whole map.
    pub fn add_sig_method(&mut self, type_id: TypeId, key: &str, method: MethodId) {
        let interned = self.intern_sig(key);
        if let Some(info) = self.types.get_mut(type_id as usize) {
            info.sig_methods.insert(interned, method);
        }
    }

    /// The method of `type_id` matching `sig_key` -- the `callvirt` target for an
    /// interface or abstract method on a `this` of that runtime type.
    #[must_use]
    pub fn sig_dispatch(&self, type_id: TypeId, sig: u32) -> Option<MethodId> {
        self.scan_sig_run(self.frozen.sig_virtual_runs, type_id, sig)
            .or_else(|| self.types.get(type_id as usize)?.sig_methods.get(&sig).copied())
    }

    /// Scans one type's frozen `(SigId, method)` run for `sig` -- a short contiguous walk.
    fn scan_sig_run(&self, runs: DenseU64Column, type_id: TypeId, sig: u32) -> Option<MethodId> {
        let packed = runs.get(&self.arena, type_id)?;
        let offset = ((packed >> 32) as usize).checked_sub(1)?;
        let count = (packed & 0xFFFF_FFFF) as usize;
        for index in 0..count {
            if self.arena.read_u32(offset + index * 8)? == sig {
                return self.arena.read_u32(offset + index * 8 + 4);
            }
        }
        None
    }

    /// Records `type_id`'s non-virtual instance methods keyed by signature (the map should include
    /// inherited methods), for [`Module::sig_dispatch_nonvirtual`].
    pub fn set_sig_methods_nonvirtual(
        &mut self,
        type_id: TypeId,
        methods: BTreeMap<String, MethodId>,
    ) {
        let interned: BTreeMap<u32, MethodId> = methods
            .into_iter()
            .map(|(key, method)| (self.intern_sig(&key), method))
            .collect();
        if let Some(info) = self.types.get_mut(type_id as usize) {
            info.sig_methods_nonvirtual = interned;
        }
    }

    /// The non-virtual instance method of `type_id` matching `sig_key` -- the last-resort
    /// `callvirt` target when the static target is absent (its declaring type is in no loaded
    /// assembly), so dispatch falls to the runtime type's own method by signature.
    #[must_use]
    pub fn sig_dispatch_nonvirtual(&self, type_id: TypeId, sig: u32) -> Option<MethodId> {
        self.scan_sig_run(self.frozen.sig_nonvirtual_runs, type_id, sig)
            .or_else(|| {
                self.types
                    .get(type_id as usize)?
                    .sig_methods_nonvirtual
                    .get(&sig)
                    .copied()
            })
    }

    /// Records a `callvirt` token's target signature key and argument count in assembly
    /// `asm`, for dispatching a method with no vtable slot / no resolvable body.
    pub fn bind_call_target(&mut self, asm: u8, token: Token, sig_key: String, arg_count: u16) {
        let sig = self.intern_sig(&sig_key);
        self.call_targets
            .insert(asm_key(asm, token.0), (sig, arg_count));
    }

    /// A `callvirt` token's target signature key and argument count in assembly `asm`, if
    /// recorded.
    #[must_use]
    pub fn call_target(&self, asm: u8, token: Token) -> Option<(u32, u16)> {
        let table = token.0 >> 24;
        let row = token.0 & Token::MAX_ROW;
        if row != 0 {
            for column in &self.frozen.call_target_columns {
                if column.asm == asm && column.table == table && row <= column.rows {
                    let packed = self
                        .arena
                        .read_u64(column.offset + (row as usize - 1) * 8)
                        .unwrap_or(0);
                    if packed != 0 {
                        return Some(((packed >> 16) as u32, packed as u16));
                    }
                    break;
                }
            }
        }
        let key = asm_key(asm, token.0);
        self.frozen
            .call_targets
            .get(&self.arena, key)
            .map(|(sig, count)| (sig, count as u16))
            .or_else(|| self.call_targets.get(&key).copied())
    }

    /// Records a vararg `call` token's [`VarargSite`] in assembly `asm`.
    pub fn bind_vararg_site(&mut self, asm: u8, token: Token, site: VarargSite) {
        self.vararg_sites.insert(asm_key(asm, token.0), site);
    }

    /// A `call` token's [`VarargSite`] in assembly `asm`, if it is a vararg call site.
    #[must_use]
    pub fn vararg_site(&self, asm: u8, token: Token) -> Option<&VarargSite> {
        self.vararg_sites.get(&asm_key(asm, token.0))
    }

    /// Records an explicit interface implementation (II.22.27 `MethodImpl`): when `type_id`
    /// is the runtime type, a `callvirt` naming `decl_token` (the overridden interface /
    /// virtual method, in assembly `asm`) dispatches to `body`. The token is folded with its
    /// assembly the same way the `callvirt` operand is, so dispatch can look it up directly.
    pub fn add_explicit_override(
        &mut self,
        asm: u8,
        type_id: TypeId,
        decl_token: Token,
        body: MethodId,
    ) {
        self.explicit_overrides
            .insert((type_id, asm_key(asm, decl_token.0)), body);
    }

    /// The explicit-override body for a `callvirt` naming `decl_token` in assembly `asm` on a
    /// receiver of runtime type `type_id`, if one is recorded.
    #[must_use]
    pub fn explicit_override(&self, asm: u8, type_id: TypeId, decl_token: Token) -> Option<MethodId> {
        let handle = asm_key(asm, decl_token.0);
        packed_override_key(type_id, handle)
            .and_then(|key| self.frozen.explicit_overrides.get(&self.arena, key))
            .or_else(|| self.explicit_overrides.get(&(type_id, handle)).copied())
    }

    /// Marks `token` in assembly `asm` as a delegate constructor, so `newobj` on it builds
    /// a delegate -- recording the delegate type it constructs, when the loader knows it.
    ///
    /// `declaring` is what lets the minted delegate answer `GetType()`, and it is an `Option`
    /// because a caller that does not have the type must say so rather than pass a plausible
    /// wrong one. A delegate with no recorded type refuses `GetType()`, which is loud; one
    /// carrying the wrong type answers confidently, which is not.
    pub fn mark_delegate_ctor(&mut self, asm: u8, token: Token, declaring: Option<TypeId>) {
        let key = asm_key(asm, token.0);
        self.delegate_ctors.insert(key);
        if let Some(type_id) = declaring {
            self.delegate_ctor_types.insert(key, type_id);
        }
    }

    /// The delegate type `token` in assembly `asm` constructs, if a loader recorded it.
    ///
    /// `None` for a ctor marked before this table existed (an older baked image) or by a caller
    /// that had no type to give -- both of which leave `GetType()` where it was.
    #[must_use]
    pub fn delegate_ctor_type(&self, asm: u8, token: Token) -> Option<TypeId> {
        let key = asm_key(asm, token.0);
        self.frozen
            .delegate_ctor_types
            .get(&self.arena, key)
            .or_else(|| self.delegate_ctor_types.get(&key).copied())
    }

    /// Whether `token` in assembly `asm` constructs a delegate.
    #[must_use]
    pub fn is_delegate_ctor(&self, asm: u8, token: Token) -> bool {
        {
        let key = asm_key(asm, token.0);
        self.frozen.delegate_ctors.contains(&self.arena, key) || self.delegate_ctors.contains(&key)
    }
    }

    /// Marks `token` in assembly `asm` as a multi-dimensional array constructor of the given
    /// `rank`, so `newobj` allocates the array from that many length arguments.
    pub fn mark_md_array_ctor(&mut self, asm: u8, token: Token, rank: u16) {
        self.md_array_ctors.insert(asm_key(asm, token.0), rank);
    }

    /// Record that `token` reaches through a GENERIC INSTANTIATION that nothing has lowered.
    ///
    /// **TWO AXES USE THIS ONE MARK, AND THEY REACH IT FOR DIFFERENT REASONS.** A `MemberRef`
    /// through a `TypeSpec` parent is marked because it BINDS TO THE WRONG THING if left alone --
    /// before generics that parent could only be an array, so a `.ctor` under one is filed as a
    /// multi-dimensional array constructor and every other name is dropped. A `MethodSpec` is
    /// marked because it would otherwise refuse as an ordinary `UnresolvedCall`, which is the same
    /// violation a call to a MISSING METHOD produces: the program stays safe, but the refusal stops
    /// naming the generic call as the reason. Both are called from the loader, at the one place
    /// that still knows which kind of token it is holding.
    pub fn mark_unlowered_generic(&mut self, asm: u8, token: Token) {
        self.unlowered_generics.insert(asm_key(asm, token.0));
    }

    /// Withdraw the mark above, because `token` HAS now been lowered: a monomorphizer created the
    /// instantiation's own type identity and bound this token to a member of it.
    ///
    /// **THIS IS THE ONE CALL THAT CAN RE-OPEN THE SILENT BAKE, SO IT IS ONLY EVER CORRECT
    /// AFTER THE BINDING EXISTS.** The mark is what stands between a generic program and an image
    /// that runs and is wrong; clearing it on a token whose lowering was partial, refused, or
    /// merely attempted puts the program back in exactly the state the refusal was built for --
    /// and unlike the original defect, it would be a state somebody chose. The monomorphizer
    /// clears per token, after the bind, and leaves every token it refused marked.
    pub fn clear_unlowered_generic(&mut self, asm: u8, token: Token) {
        self.unlowered_generics.remove(&asm_key(asm, token.0));
        self.unlowered_generic_names.remove(&asm_key(asm, token.0));
    }

    /// Every token still marked as reaching an unlowered generic instantiation, as
    /// `(assembly, token)`.
    #[must_use]
    pub fn unlowered_generic_tokens(&self) -> Vec<(u8, Token)> {
        self.unlowered_generics
            .iter()
            .map(|key| ((key >> 32) as u8, Token(*key as u32)))
            .collect()
    }

    /// Records the message a call through the still-marked `token` raises: what the token names and
    /// why it was not lowered, in the words of a `MissingMethodException`.
    pub fn name_unlowered_generic(&mut self, asm: u8, token: Token, message: &str) {
        self.unlowered_generic_names
            .insert(asm_key(asm, token.0), message.into());
    }

    /// The message [`Module::name_unlowered_generic`] recorded for `token`, if any.
    #[must_use]
    pub fn unlowered_generic_name(&self, asm: u8, token: Token) -> Option<&str> {
        self.unlowered_generic_names
            .get(&asm_key(asm, token.0))
            .map(|message| &**message)
    }

    /// Whether `token` reaches through an unlowered generic instantiation.
    ///
    /// This asks the RECORD, not a resolver, and that is the whole point. A resolver answers
    /// "did this bind", and an unlowered instantiation binds to the wrong thing (an md-array ctor)
    /// or to nothing that a caller can distinguish from ordinary interface dispatch. A gate built
    /// on `call_target` would pass its own output.
    #[must_use]
    pub fn is_unlowered_generic(&self, asm: u8, token: Token) -> bool {
        self.unlowered_generics.contains(&asm_key(asm, token.0))
    }

    /// The rank of the multi-dimensional array `token` constructs in assembly `asm`, if it
    /// constructs one.
    #[must_use]
    pub fn md_array_ctor_rank(&self, asm: u8, token: Token) -> Option<u16> {
        {
        let key = asm_key(asm, token.0);
        self.frozen.md_array_ctors.get(&self.arena, key).map(|count| count as u16).or_else(|| self.md_array_ctors.get(&key).copied())
    }
    }

    /// Marks `token` in assembly `asm` as a `StringBuilder` constructor taking `params`
    /// parameters, so `newobj` allocates a builder instead of running a managed constructor.
    pub fn mark_string_builder_ctor(&mut self, asm: u8, token: Token, params: u16) {
        self.string_builder_ctors
            .insert(asm_key(asm, token.0), params);
    }

    /// The parameter count of the `StringBuilder` constructor `token` names in assembly
    /// `asm`, if it is one.
    #[must_use]
    pub fn string_builder_ctor_params(&self, asm: u8, token: Token) -> Option<u16> {
        let key = asm_key(asm, token.0);
        self.frozen
            .string_builder_ctors
            .get(&self.arena, key)
            .map(|count| count as u16)
            .or_else(|| self.string_builder_ctors.get(&key).copied())
    }

    /// Marks `token` in assembly `asm` as an `ArrayList` constructor taking `params`
    /// parameters, so `newobj` allocates an empty list instead of running a managed constructor.
    pub fn mark_list_ctor(&mut self, asm: u8, token: Token, params: u16) {
        self.list_ctors.insert(asm_key(asm, token.0), params);
    }

    /// The parameter count of the `ArrayList` constructor `token` names in assembly `asm`,
    /// if it is one.
    #[must_use]
    pub fn list_ctor_params(&self, asm: u8, token: Token) -> Option<u16> {
        {
        let key = asm_key(asm, token.0);
        self.frozen.list_ctors.get(&self.arena, key).map(|count| count as u16).or_else(|| self.list_ctors.get(&key).copied())
    }
    }

    /// Marks `token` in assembly `asm` as a delegate `Invoke` taking `param_count` parameters.
    pub fn mark_delegate_invoke(&mut self, asm: u8, token: Token, param_count: u16) {
        self.delegate_invokes
            .insert(asm_key(asm, token.0), param_count);
    }

    /// The parameter count of the delegate `Invoke` named by `token` in assembly `asm`, if
    /// it is one.
    #[must_use]
    pub fn delegate_invoke(&self, asm: u8, token: Token) -> Option<u16> {
        {
        let key = asm_key(asm, token.0);
        self.frozen.delegate_invokes.get(&self.arena, key).map(|count| count as u16).or_else(|| self.delegate_invokes.get(&key).copied())
    }
    }

    /// Marks a `newobj` token in assembly `asm` as constructing a value type, so `newobj`
    /// builds a struct value in place rather than a heap instance.
    pub fn mark_value_type_ctor(&mut self, asm: u8, token: Token) {
        self.value_type_ctors.insert(asm_key(asm, token.0));
    }

    /// Whether a `newobj` token in assembly `asm` constructs a value type (a struct).
    #[must_use]
    pub fn is_value_type_ctor(&self, asm: u8, token: Token) -> bool {
        {
        let key = asm_key(asm, token.0);
        self.frozen.value_type_ctors.contains(&self.arena, key) || self.value_type_ctors.contains(&key)
    }
    }

    /// Records the raw little-endian initializer bytes of a field with an RVA data blob in
    /// assembly `asm` (for `RuntimeHelpers.InitializeArray`).
    pub fn bind_field_rva(&mut self, asm: u8, token: Token, data: &[u8]) {
        self.field_rva_data.insert(asm_key(asm, token.0), data.into());
    }

    /// The raw initializer bytes of a field identified by an already-asm-folded `handle` (the
    /// `RuntimeFieldHandle` an `ldtoken <field>` pushed), if it has an RVA blob -- keyed by the
    /// handle directly, as the intrinsic holds the folded form.
    #[must_use]
    pub fn field_rva_by_handle(&self, handle: u64) -> Option<&[u8]> {
        let live = self.field_rva_data.get(&handle).map(AsRef::as_ref);
        live.or_else(|| self.frozen.field_rva_data.get(&self.arena, handle))
    }

    /// Records that a type token in assembly `asm` names `System.Object` (a universal
    /// catch-all target for a type test).
    pub fn mark_object_type_token(&mut self, asm: u8, token: Token) {
        self.object_type_tokens.insert(asm_key(asm, token.0));
    }

    /// Whether a type token in assembly `asm` names `System.Object`.
    #[must_use]
    pub fn is_object_type_token(&self, asm: u8, token: Token) -> bool {
        {
        let key = asm_key(asm, token.0);
        self.frozen.object_type_tokens.contains(&self.arena, key) || self.object_type_tokens.contains(&key)
    }
    }

    /// Records that a type token in assembly `asm` names `System.String`.
    pub fn mark_string_type_token(&mut self, asm: u8, token: Token) {
        self.string_type_tokens.insert(asm_key(asm, token.0));
    }

    /// Whether a type token in assembly `asm` names `System.String`.
    #[must_use]
    pub fn is_string_type_token(&self, asm: u8, token: Token) -> bool {
        {
        let key = asm_key(asm, token.0);
        self.frozen.string_type_tokens.contains(&self.arena, key) || self.string_type_tokens.contains(&key)
    }
    }

    /// Records the simple (unqualified) name of a type token in assembly `asm`, for
    /// `System.Type.get_Name`.
    pub fn bind_type_name(&mut self, asm: u8, token: Token, name: String) {
        self.type_names.insert(asm_key(asm, token.0), name);
    }

    /// Records the spelling of a type without a handle in a reflection signature.
    /// Sequence zero names the field type or the method's return type.
    #[cfg(feature = "reflection")]
    pub fn bind_signature_type(&mut self, member: u64, sequence: u16, name: String) {
        self.type_names.insert(signature_type_key(member, sequence), name);
    }

    /// Forgets that name again, for a type that has a handle after all.
    #[cfg(feature = "reflection")]
    pub fn forget_signature_type(&mut self, member: u64, sequence: u16) {
        self.type_names.remove(&signature_type_key(member, sequence));
    }

    /// The declared type name recorded by [Self::bind_signature_type].
    #[cfg(feature = "reflection")]
    pub(crate) fn signature_type(&self, member: u64, sequence: u16) -> Option<&str> {
        self.type_name_by_handle(signature_type_key(member, sequence))
    }

    /// Records the type parameter names of a generic type or method in declaration order.
    #[cfg(feature = "reflection")]
    pub fn bind_type_parameters(&mut self, definition: u64, names: String) {
        self.type_names.insert(definition | TYPE_PARAMETERS, names);
    }

    /// The comma-separated type parameter names of a generic type or method.
    #[cfg(feature = "reflection")]
    pub fn type_parameters(&self, handle: u64) -> Option<&str> {
        let definition = self.canonical_type_handle(handle).unwrap_or(handle);
        self.type_name_by_handle(definition | TYPE_PARAMETERS)
    }

    /// Records the exception TAG of a `catch` clause's declared type, keyed by the catch-type
    /// `token` in assembly `asm`. The loader supplies the tag computed from the token's
    /// metadata name, so the handler search can match a catch by type without the catch type
    /// having to resolve to a loaded [`TypeId`] (a referenced-but-undefined BCL exception type
    /// still gets a tag from its name).
    #[cfg(feature = "exceptions")]
    pub fn bind_catch_type_tag(&mut self, asm: u8, token: Token, tag: u32) {
        self.catch_type_tags.insert(asm_key(asm, token.0), tag);
    }

    /// The exception TAG recorded for a `catch` clause's declared type token in assembly `asm`,
    /// if one was bound. The handler search reports an unbound token as an error.
    #[cfg(feature = "exceptions")]
    #[must_use]
    pub fn catch_type_tag(&self, asm: u8, token: Token) -> Option<u32> {
        {
        let key = asm_key(asm, token.0);
        self.frozen.catch_type_tags.get(&self.arena, key).or_else(|| self.catch_type_tags.get(&key).copied())
    }
    }

    /// The simple name of a type token, keyed by its asm-folded value (the handle a
    /// `Type` intrinsic receives), if recorded.
    #[must_use]
    pub fn type_name_by_handle(&self, handle: u64) -> Option<&str> {
        self.frozen
            .type_names
            .get(&self.arena, handle)
            .and_then(|id| self.frozen.name_pool.str_at(&self.arena, id))
            .or_else(|| self.type_names.get(&handle).map(String::as_str))
    }

    /// Records one custom attribute (decoded + resolved at load) applied to the target whose
    /// asm-folded token is `target_handle` -- the `Type` / `MemberInfo` handle a
    /// `GetCustomAttributes` receiver carries. Attributes accumulate in application order.
    pub fn add_custom_attribute(&mut self, target_handle: u64, attribute: LoadedAttribute) {
        let key = target_handle | ATTRIBUTES_OF;
        let mut record = self.field_rva_by_handle(key).map_or_else(Vec::new, <[u8]>::to_vec);
        attribute.write(&mut record);
        self.field_rva_data.insert(key, record.into_boxed_slice());
    }

    /// The custom attributes recorded for the target whose asm-folded token is `target_handle`
    /// (a type or member), in application order. Empty if none.
    ///
    /// Resolves across assemblies through [`Self::canonical_type_handle`]: a program reading the
    /// attributes of a type ANOTHER assembly declares carries that type's `TypeRef` handle, and
    /// the attributes were recorded under the declaring assembly's `TypeDef` handle. A member
    /// handle (a `Field` / `MethodDef` / `Property` token) names no type, so it keeps its own
    /// identity -- which is the member identity the attribute store is already keyed by.
    #[must_use]
    pub(crate) fn custom_attributes_of(&self, target_handle: u64) -> impl Iterator<Item = AttributeRecord<'_>> {
        attributes_in(self.recorded_of(target_handle, ATTRIBUTES_OF).unwrap_or(&[]))
    }

    /// What the blob table has under a type's or a member's handle with the bit `kind`. A type of another assembly
    /// carries that assembly's name for it here, and its record stands under the handle of its declaration.
    fn recorded_of(&self, handle: u64, kind: u64) -> Option<&[u8]> {
        self.field_rva_by_handle(handle | kind)
            .or_else(|| self.field_rva_by_handle(self.canonical_type_handle(handle)? | kind))
    }

    /// Records the `[AttributeUsage]` the attribute class whose asm-folded `TypeDef` token is
    /// `class_handle` declares: whether its attributes are inherited and whether several may be
    /// applied to one target.
    pub fn bind_attribute_usage(&mut self, class_handle: u64, inherited: bool, allow_multiple: bool) {
        self.field_rva_data.insert(class_handle | USAGE_OF, Box::new([inherited.into(), allow_multiple.into()]));
    }

    /// Records the dispatch signature key (the loader's name-and-parameter-types key, the one a
    /// `callvirt` site and an implementing method are keyed by) of the abstract method whose
    /// asm-folded `MethodDef` token is `handle`.
    pub fn bind_abstract_method_sig(&mut self, handle: u64, key: &str) {
        let sig = self.intern_sig(key);
        self.field_rva_data.insert(handle | ABSTRACT_SIGNATURE_OF, Box::new(sig.to_le_bytes()));
    }

    /// The interned dispatch signature of the abstract method whose asm-folded `MethodDef` token is
    /// `handle`, if the loader recorded one ([`Self::bind_abstract_method_sig`]).
    #[must_use]
    pub fn abstract_method_sig(&self, handle: u64) -> Option<u32> {
        self.field_rva_by_handle(handle | ABSTRACT_SIGNATURE_OF)?.try_into().map(u32::from_le_bytes).ok()
    }

    /// `(inherited, allow_multiple)` for attributes of the class `attribute_type`: what the class's
    /// own `[AttributeUsage]` says, as .NET reads it (one a base attribute class
    /// declares is not consulted), or `AttributeUsageAttribute`'s defaults, `(true, false)`, for a
    /// class that declares none (ECMA-335 6th ed IV.5.3, System.AttributeUsageAttribute's
    /// constructor; ECMA-334 2nd ed 24.1.1).
    #[must_use]
    pub fn attribute_usage(&self, attribute_type: TypeId) -> (bool, bool) {
        match self.type_handle_of(attribute_type).and_then(|handle| self.recorded_of(handle, USAGE_OF)) {
            Some(&[inherited, allow_multiple]) => (inherited != 0, allow_multiple != 0),
            _ => (true, false),
        }
    }

    /// Records the managed wall clock's setter -- `Lamella.Runtime.Clock::SetTicks(long)`.
    ///
    /// # Why the runtime records a corlib method by name at all
    ///
    /// The wall clock's whole state is managed: the anchor, the source and
    /// the arithmetic live in that class, so an embedder seeding the time -- a host from
    /// `std::time`, a board from its RTC -- has to reach it rather than write a runtime field the
    /// managed code does not read. Invoking the setter keeps the anchoring rule in exactly one
    /// place; poking the statics directly would put a second copy of it here.
    ///
    /// UNGATED, unlike the reflection name tables beside it in the loader: the clock is not a
    /// reflection feature and must work on a build that carries no metadata inspection at all.
    ///
    pub fn bind_wall_clock_setter(&mut self, method: MethodId) {
        self.bind_runtime_method(RUNTIME_METHOD_WALL_CLOCK_SETTER, method);
    }

    /// The managed wall clock's setter, or `None` when no corlib declaring one is loaded.
    #[must_use]
    pub fn wall_clock_setter(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_WALL_CLOCK_SETTER)
    }

    /// Records the managed wall clock's source reader -- `Lamella.Runtime.Clock::SourceCode()`.
    pub fn bind_wall_clock_source(&mut self, method: MethodId) {
        self.bind_runtime_method(RUNTIME_METHOD_WALL_CLOCK_SOURCE, method);
    }

    /// The managed wall clock's source reader, or `None`.
    #[must_use]
    pub fn wall_clock_source(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_WALL_CLOCK_SOURCE)
    }

    /// Records the managed pin-change dispatcher -- `Lamella.Hardware.PinEvents::Dispatch(int, bool)`.
    ///
    /// # Why the runtime records this method by name
    ///
    /// A board's interrupt handler hands the runtime an opaque token and a pad level, and only
    /// managed code knows what the token means: the driver minted it and holds the delegate. So the
    /// runtime carries the pair up rather than resolving it, and this is the door it carries it
    /// through. Keeping the token undecoded here is what keeps every per-chip interrupt table out
    /// of the interpreter.
    ///
    /// UNGATED, like the wall clock's and for the same reason: it is not a reflection feature and
    /// must work on a build carrying no metadata inspection at all.
    pub fn bind_pin_event_dispatch(&mut self, method: MethodId) {
        self.bind_runtime_method(RUNTIME_METHOD_PIN_EVENT_DISPATCH, method);
    }

    /// The managed pin-change dispatcher, or `None` when no assembly declaring one is loaded --
    /// which is every program that references no GPIO assembly.
    #[must_use]
    pub fn pin_event_dispatch(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_PIN_EVENT_DISPATCH)
    }

    /// Records the managed pin-change overflow reporter -- `Lamella.Hardware.PinEvents::ReportLost()`.
    pub fn bind_pin_event_lost(&mut self, method: MethodId) {
        self.bind_runtime_method(RUNTIME_METHOD_PIN_EVENT_LOST, method);
    }

    /// The managed pin-change overflow reporter, or `None`.
    #[must_use]
    pub fn pin_event_lost(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_PIN_EVENT_LOST)
    }

    /// Records System.Threading.Thread.ResetFinalizerThread.
    pub fn bind_finalizer_reset(&mut self, method: MethodId) {
        self.bind_runtime_method(RUNTIME_METHOD_FINALIZER_RESET, method);
    }

    /// The settings reset, when supplied by the class library.
    pub(crate) fn finalizer_reset(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_FINALIZER_RESET)
    }

    /// Records the program entry point for a class library built for C# 1 or 2.
    #[cfg(feature = "csharp-1-and-2-rules")]
    #[doc(hidden)]
    pub fn set_csharp_1_and_2_rules(&mut self, entry: MethodId, csharp1: bool) {
        let key = if csharp1 { RUNTIME_METHOD_CSHARP1_ENTRY } else { RUNTIME_METHOD_CSHARP2_ENTRY };
        self.bind_runtime_method(key, entry);

        // ECMA-334, second and fourth editions, 18.3.10, Static constructors.
        // Move only these bindings out of the ordinary lookup. This includes a
        // reference from another assembly and a field on a closed generic struct.
        // The tag survives freezing. Creating a default value needs no trigger.
        for (handle, slot) in core::mem::take(&mut self.field_slots) {
            let triggers = self
                .field_types
                .get(&handle)
                .is_some_and(|&owner| self.cctor_types.contains_key(&owner) && self.type_is_value_type(owner));
            self.field_slots.insert(if triggers { handle | INITIALIZING_FIELD } else { handle }, slot);
        }
    }

    /// Whether the core library carries the C# 1 marker.
    #[cfg(feature = "csharp-1-and-2-rules")]
    #[inline(never)]
    pub(crate) fn uses_csharp_1_library(&self) -> bool {
        self.runtime_method(RUNTIME_METHOD_CSHARP1_ENTRY).is_some()
    }

    /// Only returning from the application can begin shutdown. The host can also
    /// run a single method, for example to set the wall clock before entry.
    #[cfg(all(feature = "csharp-1-and-2-rules", feature = "finalizers"))]
    pub(crate) fn csharp_1_and_2_entry(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_CSHARP1_ENTRY)
            .or_else(|| self.runtime_method(RUNTIME_METHOD_CSHARP2_ENTRY))
    }

    /// Records the class library's dispatcher for a deferred batch of task callbacks.
    pub fn bind_task_dispatch(&mut self, method: MethodId) {
        self.bind_runtime_method(RUNTIME_METHOD_TASK_DISPATCH, method);
    }

    #[cfg(any(feature = "bcl", feature = "code-in-place"))]
    pub(crate) fn task_dispatch(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_TASK_DISPATCH)
    }

    /// Records the method of the class library that runs the callbacks of a thread's list one after the other.
    pub fn bind_task_invoke(&mut self, method: MethodId) {
        self.bind_runtime_method(RUNTIME_METHOD_TASK_INVOKE, method);
    }

    #[cfg(feature = "bcl")]
    pub(crate) fn task_invoke(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_TASK_INVOKE)
    }

    /// Records the method of the class library that runs what a callback has put off before the callback waits.
    pub fn bind_task_run_put_off(&mut self, method: MethodId) {
        self.bind_runtime_method(RUNTIME_METHOD_TASK_RUN_PUT_OFF, method);
    }

    #[cfg(any(feature = "bcl", feature = "code-in-place"))]
    pub(crate) fn task_run_put_off(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_TASK_RUN_PUT_OFF)
    }

    /// Records the method of the class library that asks whether another thread runs the callbacks of a task behind its
    /// first.
    pub fn bind_task_taken_over(&mut self, method: MethodId) {
        self.bind_runtime_method(RUNTIME_METHOD_TASK_TAKEN_OVER, method);
    }

    #[cfg(any(feature = "bcl", feature = "code-in-place"))]
    pub(crate) fn task_taken_over(&self) -> Option<MethodId> {
        self.runtime_method(RUNTIME_METHOD_TASK_TAKEN_OVER)
    }

    /// Records one of the methods the RUNTIME calls, under its well-known id.
    fn bind_runtime_method(&mut self, which: u64, method: MethodId) {
        self.runtime_methods.insert(which, method);
    }

    /// One of the methods the RUNTIME calls, or `None` where no assembly declaring it was loaded --
    /// or where the image was baked before that door was carried, which reports the door absent
    /// rather than calling whatever method happens to hold that id today.
    ///
    /// The frozen table first and the live map second, like every other accessor over a table that
    /// can be either: a baked module has only the frozen one, and a module still being loaded has
    /// only the live one.
    fn runtime_method(&self, which: u64) -> Option<MethodId> {
        self.frozen
            .runtime_methods
            .get(&self.arena, which)
            .or_else(|| self.runtime_methods.get(&which).copied())
    }

    /// Every method the RUNTIME calls that this module has recorded -- the doors, as ROOTS.
    ///
    /// They are roots because nothing in the program names them: the loader binds each from the
    /// assemblies' own metadata and the interpreter invokes it on an embedder's behalf, so a
    /// reachability walk from the entry point reaches none of them. Without this the bake-time trim
    /// empties their bodies and the recorded id then names a body that traps instead of dispatching
    /// -- a failure quieter still than losing the id, because the door is present and answers.
    #[cfg(feature = "code-in-place")]
    fn runtime_method_roots(&self) -> impl Iterator<Item = MethodId> + '_ {
        // A task can defer a callback only inside an ordinary managed
        // call to Dispatch. Its caller already keeps the method alive,
        // and Dispatch keeps Invoke. A wait keeps RunPutOff, and what runs
        // the callbacks of a task keeps TakenOver.
        const CALLED: [u64; 4] = [
            RUNTIME_METHOD_TASK_DISPATCH,
            RUNTIME_METHOD_TASK_INVOKE,
            RUNTIME_METHOD_TASK_RUN_PUT_OFF,
            RUNTIME_METHOD_TASK_TAKEN_OVER,
        ];
        self.runtime_methods.iter().filter_map(|(key, &method)| (!CALLED.contains(key)).then_some(method))
    }

    /// Records the instance slot that holds a managed `System.Exception`'s message.
    ///
    /// The runtime keeps the message of an exception IT raised in storage of its own, because such
    /// an exception has no fields; an exception managed code constructed keeps its message in this
    /// field, where a constructor assigned it. Reporting an exception that escaped means reading
    /// both, so the slot is recorded at load, where the layout that decides it is known.
    ///
    /// The slot is the same for every exception type, not only for `System.Exception`: a type's
    /// layout places its base's fields first, so a derived exception's message sits where its base
    /// put it.
    ///
    pub fn bind_exception_message_slot(&mut self, slot: u32) {
        self.runtime_field_slots
            .insert(RUNTIME_SLOT_EXCEPTION_MESSAGE, slot);
    }

    /// The instance slot holding a managed exception's message, or `None` where no corlib defining
    /// one was loaded -- or where the image was baked before this was recorded, which reports the
    /// message absent rather than reading whatever sits at some other slot.
    #[must_use]
    pub fn exception_message_slot(&self) -> Option<u32> {
        self.runtime_field_slot(RUNTIME_SLOT_EXCEPTION_MESSAGE)
    }

    /// Records the instance slots of a `System.Threading.Thread`'s id and name, which a debugger
    /// reads to show a thread by the name its program gave it. Recorded at load, where the layout
    /// that decides them is known, for the reason [`Module::bind_exception_message_slot`] gives.
    pub fn bind_thread_id_slot(&mut self, slot: u32) {
        self.runtime_field_slots.insert(RUNTIME_SLOT_THREAD_ID, slot);
    }

    /// See [`Module::bind_thread_id_slot`].
    pub fn bind_thread_name_slot(&mut self, slot: u32) {
        self.runtime_field_slots.insert(RUNTIME_SLOT_THREAD_NAME, slot);
    }

    /// Records the instance slot that holds whether a `System.Threading.Thread` is a background thread, which the
    /// scheduler reads to find out whether the program goes on. See [`Module::bind_thread_id_slot`].
    pub fn bind_thread_background_slot(&mut self, slot: u32) {
        self.runtime_field_slots.insert(RUNTIME_SLOT_THREAD_BACKGROUND, slot);
    }

    /// The instance slot of [`Module::bind_thread_background_slot`], or `None` where no corlib defining it was loaded,
    /// or where the image was baked before it was recorded.
    pub(crate) fn thread_background_slot(&self) -> Option<u32> {
        self.runtime_field_slot(RUNTIME_SLOT_THREAD_BACKGROUND)
    }

    /// The instance slots of a `System.Threading.Thread`'s id and name, or `None` where no corlib
    /// defining them was loaded, or where the image was baked before they were recorded.
    #[must_use]
    pub fn thread_slots(&self) -> Option<(u32, u32)> {
        Some((
            self.runtime_field_slot(RUNTIME_SLOT_THREAD_ID)?,
            self.runtime_field_slot(RUNTIME_SLOT_THREAD_NAME)?,
        ))
    }

    /// The instance slot recorded under well-known id `id` in [`Module::runtime_field_slots`]: from
    /// the baked image where the module booted from one, else as the loader recorded it.
    fn runtime_field_slot(&self, id: u64) -> Option<u32> {
        self.frozen
            .runtime_field_slots
            .get(&self.arena, id)
            .or_else(|| self.runtime_field_slots.get(&id).copied())
    }

    /// Gives this module the bus table of the board a build names, so a later
    /// [`Module::write_baked`] carries it in the image and `Lamella.Hardware.BoardBuses` serves it
    /// to `System.Device`'s factories.
    ///
    /// `table` is the little-endian words a host writes from the board's `board.toml`: "LBUS",
    /// the layout version, the board's product model and the row count, then each row as its bus
    /// kind, its bus number, its word count and those words, in kind-then-bus order. A second
    /// call replaces the first.
    ///
    /// # Errors
    /// [`BakeError::BusTable`], naming the fault, for a table this runtime could not serve: no
    /// "LBUS" header, another layout version, a row past the end or of no words, rows out of
    /// order, or words after the last row.
    pub fn set_board_buses(&mut self, table: &[u32]) -> Result<(), BakeError> {
        lamella_board_buses::check(table).map_err(BakeError::BusTable)?;
        self.board_buses = Some(table.into());
        Ok(())
    }

    /// Word `index` of this module's bus table, the one a host set or else the image's; `None`
    /// past its end, and for every word when the module carries no table.
    fn bus_table_word(&self, index: usize) -> Option<u32> {
        match &self.board_buses {
            Some(table) => table.get(index).copied(),
            None => self.frozen.board_buses.word(&self.arena, index),
        }
    }

    /// How many descriptor words bus `bus` of `kind` has in the board's bus table: -1 when this
    /// module carries no table, as an image baked with no board named carries none, and 0 when the
    /// table has no such bus. What `Lamella.Hardware.BoardBuses.Length` answers.
    #[must_use]
    pub fn board_bus_length(&self, kind: i32, bus: i32) -> i32 {
        lamella_board_buses::length(|index| self.bus_table_word(index), kind, bus)
    }

    /// Word `index` of the descriptor of bus `bus` of `kind` in the board's bus table, and 0 for
    /// an index outside it or a bus the table does not have, as where no table exists. What
    /// `Lamella.Hardware.BoardBuses.Word` answers.
    #[must_use]
    pub fn board_bus_word(&self, kind: i32, bus: i32, index: i32) -> u32 {
        lamella_board_buses::word(|at| self.bus_table_word(at), kind, bus, index)
    }

    /// Records that the type whose handle is `type_handle` has a field named `name` whose
    /// asm-folded `Field` token is `field_handle` -- what `Type.GetField(name)` returns.
    pub fn bind_type_field_name(&mut self, type_handle: u64, name: &str, field_handle: u64) {
        self.type_fields_by_name
            .insert((type_handle, name.to_string()), field_handle);
    }

    /// Records a field's reflection flags: `is_literal` (`FieldAttributes.Literal` -- a
    /// `const`) and `is_static`, keyed by the field's asm-folded token.
    pub fn bind_field_meta(&mut self, field_handle: u64, is_literal: bool, is_static: bool) {
        self.field_meta.insert(field_handle, (is_literal, is_static));
    }

    /// The `(is_literal, is_static)` flags recorded for a field handle, if any: as
    /// [`Self::bind_field_meta`] recorded them, or from the field's entry in its type's field list,
    /// which a baked image carries.
    #[must_use]
    pub fn field_meta(&self, field_handle: u64) -> Option<(bool, bool)> {
        self.field_meta.get(&field_handle).copied().or_else(|| {
            let (_, field) = self.listed_member(field_handle)?;
            let field = ReflectField::from_flags(field_handle, field);
            Some((field.is_literal, field.is_static))
        })
    }

    /// The handle of the type whose field or method list ([`Self::bind_type_fields`],
    /// [`Self::bind_type_methods`]) holds the member whose asm-folded token is `member`: the type that
    /// declares it. `None` for a member no list holds, a constructor among them.
    #[must_use]
    pub fn member_list_owner(&self, member: u64) -> Option<u64> {
        if let Some((owner, _)) = self.listed_member(member) {
            return Some(owner);
        }
        let assembly = asm_key((member >> 32) as u8, 0)..=asm_key((member >> 32) as u8, u32::MAX);
        self.type_fields
            .range(assembly.clone())
            .find(|(_, fields)| fields.iter().any(|field| field.handle == member))
            .map(|(&owner, _)| owner)
            .or_else(|| {
                self.type_methods
                    .range(assembly)
                    .find(|(_, methods)| methods.iter().any(|method| method.handle == member))
                    .map(|(&owner, _)| owner)
            })
    }

    /// The frozen half of [`Self::member_list_owner`], with the flags beside the member's handle.
    fn listed_member(&self, member: u64) -> Option<(u64, u32)> {
        [self.frozen.type_fields, self.frozen.type_methods].into_iter().find_map(|table| {
            table.records(&self.arena).find_map(|(owner, offset, count)| {
                (0..count as usize)
                    .map(|index| offset as usize + index * 16)
                    .find(|&at| self.arena.read_u64(at) == Some(member))
                    .and_then(|at| Some((owner, self.arena.read_u32(at + 8)?)))
            })
        })
    }

    /// Records a `literal` field's decoded Constant-row value (see [`FieldConstant`]).
    pub fn bind_field_constant(&mut self, field_handle: u64, constant: FieldConstant) {
        self.field_constants.insert(field_handle, constant);
    }

    /// The Constant-row value recorded for a `literal` field handle, if any.
    #[must_use]
    pub fn field_constant(&self, field_handle: u64) -> Option<&FieldConstant> {
        self.field_constants.get(&field_handle)
    }

    /// Records that the type whose handle is `type_handle` has a method named `name` whose
    /// asm-folded `MethodDef` token is `method_handle` -- what `Type.GetMethod(name)` returns.
    pub fn bind_type_method_name(&mut self, type_handle: u64, name: &str, method_handle: u64) {
        self.type_methods_by_name
            .insert((type_handle, name.to_string()), method_handle);
    }

    /// Records that the type whose handle is `type_handle` has a property named `name` whose
    /// asm-folded `Property` token is `property_handle` -- what `Type.GetProperty(name)` returns.
    pub fn bind_type_property_name(&mut self, type_handle: u64, name: &str, property_handle: u64) {
        self.type_properties_by_name
            .insert((type_handle, name.to_string()), property_handle);
    }

    /// Records an event's asm-folded `Event` token under its declaring type and name.
    pub fn bind_type_event_name(&mut self, type_handle: u64, name: &str, event_handle: u64) {
        self.type_events_by_name.insert((type_handle, name.to_string()), event_handle);
    }

    /// The declaring type's handle and the name of the field, property or event whose asm-folded token
    /// is `row`, read back from what [`Self::bind_type_field_name`], [`Self::bind_type_property_name`]
    /// and [`Self::bind_type_event_name`] recorded -- from the frozen tables, where a frozen module
    /// keeps them, and from the builder maps; `None` for a row they did not record.
    #[must_use]
    pub fn member_row_owner(&self, row: u64) -> Option<(u64, &str)> {
        for table in [self.frozen.fields_by_name, self.frozen.properties_by_name, self.frozen.events_by_name] {
            for (key, high, low) in table.records(&self.arena) {
                if (u64::from(high) << 32) | u64::from(low) == row {
                    let name = self.frozen.name_pool.str_at(&self.arena, (key & 0xFF_FFFF) as u32)?;
                    return Some((key >> 24, name));
                }
            }
        }
        self.type_fields_by_name
            .iter()
            .chain(self.type_properties_by_name.iter())
            .chain(self.type_events_by_name.iter())
            .find(|&(_, &handle)| handle == row)
            .map(|((type_handle, name), _)| (*type_handle, name.as_str()))
    }

    /// The named event's asm-folded token, resolving type aliases across assemblies.
    /// Event and property names occupy distinct indexes.
    #[must_use]
    pub fn type_event_handle(&self, type_handle: u64, name: &str) -> Option<u64> {
        let find = |handle| {
            self.frozen_name_lookup(self.frozen.events_by_name, handle, name).or_else(|| {
                self.type_events_by_name.get(&(handle, name.to_string())).copied()
            })
        };
        find(type_handle).or_else(|| find(self.canonical_type_handle(type_handle)?))
    }

    /// The asm-folded `Field` token of the field named `name` on the type whose handle is
    /// `type_handle` (the `FieldInfo` handle `Type.GetField` returns), or `None`.
    /// Resolves across assemblies through [`Self::canonical_type_handle`].
    #[must_use]
    pub fn type_field_handle(&self, type_handle: u64, name: &str) -> Option<u64> {
        self.type_field_handle_direct(type_handle, name).or_else(|| {
            self.type_field_handle_direct(self.canonical_type_handle(type_handle)?, name)
        })
    }

    /// [`Self::type_field_handle`] keyed DIRECTLY by `type_handle`, without the cross-assembly fold.
    fn type_field_handle_direct(&self, type_handle: u64, name: &str) -> Option<u64> {
        self.frozen_name_lookup(self.frozen.fields_by_name, type_handle, name)
            .or_else(|| {
                self.type_fields_by_name
                    .get(&(type_handle, name.to_string()))
                    .copied()
            })
    }

    /// One by-name index lookup against the frozen tables: resolve the runtime string to its
    /// pool id, pack the key, binary-search.
    fn frozen_name_lookup(&self, table: SortedWideTable, handle: u64, name: &str) -> Option<u64> {
        let id = self.frozen.name_pool.id_of(&self.arena, name)?;
        let (high, low) = table.get(&self.arena, packed_name_key(handle, id)?)?;
        Some((u64::from(high) << 32) | u64::from(low))
    }

    /// The asm-folded `MethodDef` token of the method named `name` on the type whose handle is
    /// `type_handle` (the `MethodInfo` handle `Type.GetMethod` returns), or `None`.
    /// Resolves across assemblies through [`Self::canonical_type_handle`].
    #[must_use]
    pub fn type_method_handle(&self, type_handle: u64, name: &str) -> Option<u64> {
        self.type_method_handle_direct(type_handle, name).or_else(|| {
            self.type_method_handle_direct(self.canonical_type_handle(type_handle)?, name)
        })
    }

    /// [`Self::type_method_handle`] keyed DIRECTLY by `type_handle`, without the cross-assembly fold.
    fn type_method_handle_direct(&self, type_handle: u64, name: &str) -> Option<u64> {
        self.frozen_name_lookup(self.frozen.methods_by_name, type_handle, name)
            .or_else(|| {
                self.type_methods_by_name
                    .get(&(type_handle, name.to_string()))
                    .copied()
            })
    }

    /// The asm-folded `Property` token of the property named `name` on the type whose handle is
    /// `type_handle` (the `PropertyInfo` handle `Type.GetProperty` returns), or `None`.
    /// Resolves across assemblies through [`Self::canonical_type_handle`].
    #[must_use]
    pub fn type_property_handle(&self, type_handle: u64, name: &str) -> Option<u64> {
        self.type_property_handle_direct(type_handle, name).or_else(|| {
            self.type_property_handle_direct(self.canonical_type_handle(type_handle)?, name)
        })
    }

    /// [`Self::type_property_handle`] keyed DIRECTLY by `type_handle`, without the cross-assembly fold.
    fn type_property_handle_direct(&self, type_handle: u64, name: &str) -> Option<u64> {
        self.frozen_name_lookup(self.frozen.properties_by_name, type_handle, name)
            .or_else(|| {
                self.type_properties_by_name
                    .get(&(type_handle, name.to_string()))
                    .copied()
            })
    }

    /// Records the reflection introspection metadata for the type whose asm-folded handle is
    /// `handle` -- the `System.Type` `Namespace`/`FullName`/`Is*` surface.
    pub fn bind_reflect_type(&mut self, handle: u64, info: ReflectType) {
        if !info.full_name.is_empty() {
            self.name_to_handle
                .entry(info.full_name.clone())
                .or_insert(handle);
        }
        self.reflect_types.insert(handle, info);
    }

    /// The asm-folded handle of the type whose full name is `full_name` (`namespace.name`), if a
    /// type with that name was reflection-recorded -- how `FieldInfo.FieldType` / `MethodInfo
    /// .ReturnType` resolve a member's type (e.g. a primitive's `System.Int32`) from its signature.
    #[must_use]
    pub fn type_handle_by_name(&self, full_name: &str) -> Option<u64> {
        self.frozen
            .name_pool
            .id_of(&self.arena, full_name)
            .and_then(|id| self.frozen.name_to_handle.get(&self.arena, u64::from(id)))
            .map(|(high, low)| (u64::from(high) << 32) | u64::from(low))
            .or_else(|| self.name_to_handle.get(full_name).copied())
    }

    /// The reflection introspection metadata recorded for the type whose asm-folded handle is
    /// `handle`, or `None` if the handle names no recorded type.
    #[must_use]
    pub fn reflect_type(&self, handle: u64) -> Option<ReflectType> {
        if let Some(direct) = self.reflect_type_direct(handle) {
            return Some(direct);
        }
        self.reflect_type_direct(self.canonical_type_handle(handle)?)
    }

    /// The reflection record of `type_id`, reached through its canonical handle -- for a load-time
    /// consumer holding a `TypeId` rather than a token.
    ///
    /// [`Module::reflect_type`] takes the HANDLE, which is what an intrinsic has; a pass that is
    /// still building types has the id and would otherwise have to re-derive the handle at each
    /// site. `None` when the type has no handle bound yet or no record at that handle.
    #[must_use]
    pub fn reflect_type_of_type(&self, type_id: TypeId) -> Option<ReflectType> {
        self.reflect_type(self.type_handle_of(type_id)?)
    }

    /// The reflection record keyed DIRECTLY by `handle` (no cross-assembly folding): the frozen
    /// table first, then the mutable one. [`Self::reflect_type`] adds the shared-`TypeId` fallback.
    fn reflect_type_direct(&self, handle: u64) -> Option<ReflectType> {
        if let Some((namespace, full, flags, base)) = self.frozen.reflect_types.get(&self.arena, handle) {
            let pool_str = |id: u32| {
                self.frozen
                    .name_pool
                    .str_at(&self.arena, id)
                    .map(String::from)
                    .unwrap_or_default()
            };
            return Some(ReflectType {
                namespace: pool_str(namespace),
                full_name: pool_str(full),
                is_enum: flags & REFLECT_ENUM != 0,
                is_value_type: flags & REFLECT_VALUE_TYPE != 0,
                is_interface: flags & REFLECT_INTERFACE != 0,
                is_abstract: flags & REFLECT_ABSTRACT != 0,
                is_public: flags & REFLECT_PUBLIC != 0,
                base_handle: base,
                generic_definition: flags & REFLECT_GENERIC_DEFINITION != 0,
                constructed_generic: flags & REFLECT_CONSTRUCTED_GENERIC != 0,
            });
        }
        self.reflect_types.get(&handle).cloned()
    }

    /// Records the field list (for `Type.GetFields`) of the type whose asm-folded handle is
    /// `type_handle`, in declaration order.
    pub fn bind_type_fields(&mut self, type_handle: u64, fields: Vec<ReflectField>) {
        self.type_fields.insert(type_handle, fields);
    }

    /// The fields (declaration order) of the type whose asm-folded handle is `type_handle`, for
    /// `Type.GetFields` enumeration; empty if none recorded. Resolves across assemblies through
    /// [`Self::canonical_type_handle`].
    #[must_use]
    pub fn type_fields(&self, type_handle: u64) -> Vec<ReflectField> {
        let fields = self.type_fields_direct(type_handle);
        if !fields.is_empty() {
            return fields;
        }
        self.canonical_type_handle(type_handle)
            .map(|canonical| self.type_fields_direct(canonical))
            .unwrap_or_default()
    }

    /// [`Self::type_fields`] keyed DIRECTLY by `type_handle`, without the cross-assembly fold.
    fn type_fields_direct(&self, type_handle: u64) -> Vec<ReflectField> {
        if let Some((offset, count)) = self.frozen.type_fields.get(&self.arena, type_handle) {
            return (0..count as usize)
                .filter_map(|index| {
                    let at = offset as usize + index * 16;
                    Some(ReflectField::from_flags(self.arena.read_u64(at)?, self.arena.read_u32(at + 8)?))
                })
                .collect();
        }
        self.type_fields.get(&type_handle).cloned().unwrap_or_default()
    }

    /// Records the PUBLIC parameterless instance constructor of the type whose asm-folded handle is
    /// `type_handle` (what `Activator.CreateInstance(Type)` runs).
    pub fn bind_type_ctor(&mut self, type_handle: u64, ctor: MethodId) {
        self.type_ctors.insert(type_handle, ctor);
    }

    /// The public parameterless instance constructor recorded for the type whose asm-folded handle
    /// is `type_handle`, or `None`. Resolves across assemblies through
    /// [`Self::canonical_type_handle`].
    #[must_use]
    pub fn type_ctor(&self, type_handle: u64) -> Option<MethodId> {
        self.type_ctor_direct(type_handle)
            .or_else(|| self.type_ctor_direct(self.canonical_type_handle(type_handle)?))
    }

    /// [`Self::type_ctor`] keyed DIRECTLY by `type_handle`, without the cross-assembly fold.
    fn type_ctor_direct(&self, type_handle: u64) -> Option<MethodId> {
        self.frozen
            .type_ctors
            .get(&self.arena, type_handle)
            .or_else(|| self.type_ctors.get(&type_handle).copied())
    }

    /// Records one instance constructor (its handle + parameter count) of the type whose asm-folded
    /// handle is `type_handle`, for `Type.GetConstructor`.
    pub fn bind_type_ctor_overload(&mut self, type_handle: u64, ctor_handle: u64, param_count: usize) {
        self.type_ctors_list
            .entry(type_handle)
            .or_default()
            .push((ctor_handle, param_count));
    }

    /// The instance constructors `(handle, parameter count)` of the type whose asm-folded handle is
    /// `type_handle`, for `Type.GetConstructor` arity matching; empty if none recorded. Resolves
    /// across assemblies through [`Self::canonical_type_handle`].
    #[must_use]
    pub fn type_ctors_list(&self, type_handle: u64) -> Vec<(u64, usize)> {
        let ctors = self.type_ctors_list_direct(type_handle);
        if !ctors.is_empty() {
            return ctors;
        }
        self.canonical_type_handle(type_handle)
            .map(|canonical| self.type_ctors_list_direct(canonical))
            .unwrap_or_default()
    }

    /// [`Self::type_ctors_list`] keyed DIRECTLY by `type_handle`, without the cross-assembly fold.
    fn type_ctors_list_direct(&self, type_handle: u64) -> Vec<(u64, usize)> {
        if let Some((offset, count)) = self.frozen.type_ctors_list.get(&self.arena, type_handle) {
            return (0..count as usize)
                .filter_map(|index| {
                    let at = offset as usize + index * 16;
                    Some((
                        self.arena.read_u64(at)?,
                        self.arena.read_u32(at + 8)? as usize,
                    ))
                })
                .collect();
        }
        self.type_ctors_list
            .get(&type_handle)
            .cloned()
            .unwrap_or_default()
    }

    /// Takes back what [`Self::bind_type_ctor_overload`] recorded for the type whose asm-folded handle is
    /// `type_handle`, for a loader that records its constructors anew, with their parameters.
    pub fn forget_type_ctor_overloads(&mut self, type_handle: u64) {
        self.type_ctors_list.remove(&type_handle);
    }

    /// Whether the method list of the type whose asm-folded handle is `type_handle` was recorded
    /// ([`Self::bind_type_methods`]), an empty one included: whether reflection can read its members.
    #[must_use]
    pub fn has_type_methods(&self, type_handle: u64) -> bool {
        self.type_methods.contains_key(&type_handle)
            || self.frozen.type_methods.get(&self.arena, type_handle).is_some()
    }

    /// The lookups of members that the module holds.
    #[must_use]
    pub fn member_lookups(&self) -> MemberLookups {
        self.methods.iter().fold(MemberLookups::NONE, |found, method| match method {
            Method::Intrinsic { id, .. } => found.with(*id),
            Method::Managed { .. } => found,
        })
    }

    /// Notes that a `typeof` in assembly `asm` names the type `token`, and whether its use `asks`: whether it can look
    /// the type's members up. `type == typeof(string)` cannot.
    #[cfg(feature = "code-in-place")]
    pub fn note_typeof(&mut self, asm: u8, token: Token, asks: bool) {
        *self.typeofs.entry(asm_key(asm, token.0)).or_default() |= asks;
    }

    /// Notes that a type the field or method `member` names in its signature is a constructed one, which the
    /// loader makes only after it has recorded the member: [`Self::take_unresolved_member_types`] hands the
    /// members back once the constructed types exist.
    pub fn note_unresolved_member_type(&mut self, member: u64) {
        self.unresolved_member_types.push(member);
    }

    /// The members noted since this was last asked ([`Self::note_unresolved_member_type`]).
    pub fn take_unresolved_member_types(&mut self) -> Vec<u64> {
        core::mem::take(&mut self.unresolved_member_types)
    }

    /// Records the method list (for `Type.GetMethods`, constructors excluded) of the type whose
    /// asm-folded handle is `type_handle`, in declaration order.
    pub fn bind_type_methods(&mut self, type_handle: u64, methods: Vec<ReflectMethod>) {
        self.type_methods.insert(type_handle, methods);
    }

    /// The methods (declaration order, constructors excluded) of the type whose asm-folded handle
    /// is `type_handle`, for `Type.GetMethods` enumeration; empty if none recorded. Resolves
    /// across assemblies through [`Self::canonical_type_handle`].
    #[must_use]
    pub fn type_methods(&self, type_handle: u64) -> Vec<ReflectMethod> {
        let methods = self.type_methods_direct(type_handle);
        if !methods.is_empty() {
            return methods;
        }
        self.canonical_type_handle(type_handle)
            .map(|canonical| self.type_methods_direct(canonical))
            .unwrap_or_default()
    }

    /// [`Self::type_methods`] keyed DIRECTLY by `type_handle`, without the cross-assembly fold.
    fn type_methods_direct(&self, type_handle: u64) -> Vec<ReflectMethod> {
        if let Some((offset, count)) = self.frozen.type_methods.get(&self.arena, type_handle) {
            return (0..count as usize)
                .filter_map(|index| {
                    let at = offset as usize + index * 16;
                    let flags = self.arena.read_u32(at + 8)?;
                    Some(ReflectMethod {
                        handle: self.arena.read_u64(at)?,
                        is_static: flags & 1 != 0,
                        is_public: flags & 2 != 0,
                    })
                })
                .collect();
        }
        self.type_methods.get(&type_handle).cloned().unwrap_or_default()
    }

    /// Records a method's parameters (for `MethodBase.GetParameters`), keyed by its asm-folded handle.
    pub fn bind_method_params(&mut self, handle: u64, params: Vec<MethodParam>) {
        self.method_params.insert(handle, params);
    }

    /// The parameters of the method whose asm-folded handle is `handle` (empty if none recorded).
    #[must_use]
    pub fn method_params(&self, handle: u64) -> Vec<MethodParam> {
        if let Some((offset, count)) = self.frozen.method_params.get(&self.arena, handle) {
            return (0..count as usize)
                .filter_map(|index| {
                    let at = offset as usize + index * 16;
                    let type_handle = (u64::from(self.arena.read_u32(at)?) << 32)
                        | u64::from(self.arena.read_u32(at + 4)?);
                    let name = self
                        .frozen
                        .name_pool
                        .str_at(&self.arena, self.arena.read_u32(at + 8)?)
                        .map(String::from)
                        .unwrap_or_default();
                    Some(MethodParam { type_handle, name })
                })
                .collect();
        }
        self.method_params.get(&handle).cloned().unwrap_or_default()
    }

    /// Records assembly `asm`'s display name (for `Assembly.FullName`).
    pub fn bind_assembly_name(&mut self, asm: u8, name: String) {
        self.assembly_names.insert(asm, name);
    }

    /// Records that assembly `asm` carried the entry point (`AppDomain.FriendlyName`). The FIRST
    /// binding wins: a REPL's incremental deltas load after the program and must not rename the
    /// domain, and a library that happens to carry an entry token is not the program either.
    pub fn bind_entry_assembly(&mut self, asm: u8) {
        if self.entry_assembly.is_none() {
            self.entry_assembly = Some(asm);
        }
    }

    /// The assembly that carried the entry point, or `None` when nothing entered one (a library
    /// loaded for inspection, or a session driven at a method the caller chose).
    #[must_use]
    pub fn entry_assembly(&self) -> Option<u8> {
        self.entry_assembly
    }

    /// Records `method` as the entry point (`Assembly.EntryPoint`). The FIRST binding wins, as for
    /// [`Module::bind_entry_assembly`], and for the same reasons.
    pub fn bind_entry_method(&mut self, method: MethodId) {
        if self.entry_method.is_none() {
            self.entry_method = Some(method);
        }
    }

    /// The entry point method, or `None` when nothing entered an assembly.
    #[must_use]
    pub fn entry_method(&self) -> Option<MethodId> {
        self.entry_method
    }

    /// Every loaded assembly's id, ascending -- which IS load order: corlib is 0, each deployed
    /// library takes the next id in deployment order, and the program takes the last.
    /// (`AppDomain.GetAssemblies`.)
    #[must_use]
    pub fn assembly_ids(&self) -> Vec<u8> {
        let mut ids: Vec<u8> = self
            .frozen
            .assembly_names
            .entries_of(&self.arena)
            .into_iter()
            .map(|(key, _)| key as u8)
            .collect();
        for &asm in self.assembly_names.keys() {
            if !ids.contains(&asm) {
                ids.push(asm);
            }
        }
        ids.sort_unstable();
        ids
    }

    /// Assembly `asm`'s display name, if recorded.
    #[must_use]
    pub fn assembly_name(&self, asm: u8) -> Option<&str> {
        self.frozen
            .assembly_names
            .get(&self.arena, u64::from(asm))
            .and_then(|id| self.frozen.name_pool.str_at(&self.arena, id))
            .or_else(|| self.assembly_names.get(&asm).map(String::as_str))
    }

    /// Appends a declared type handle to assembly `asm`'s type list (for `Assembly.GetTypes`).
    pub fn add_assembly_type(&mut self, asm: u8, handle: u64) {
        self.assembly_types.entry(asm).or_default().push(handle);
    }

    /// Assembly `asm`'s declared type handles in declaration order (`Assembly.GetTypes`).
    #[must_use]
    pub fn assembly_types(&self, asm: u8) -> Vec<u64> {
        if let Some((offset, count)) = self.frozen.assembly_types.get(&self.arena, u64::from(asm)) {
            return (0..count as usize)
                .filter_map(|index| self.arena.read_u64(offset as usize + index * 8))
                .collect();
        }
        self.assembly_types.get(&asm).cloned().unwrap_or_default()
    }

    /// Records the type of the member whose asm-folded handle is `handle` -- a field's `FieldType`
    /// or a method's `ReturnType` (the type's own asm-folded handle).
    pub fn bind_member_type(&mut self, handle: u64, type_handle: u64) {
        self.member_type_handle.insert(handle, type_handle);
    }

    /// The type handle recorded for the member whose asm-folded handle is `handle`
    /// (`FieldInfo.FieldType` / `MethodInfo.ReturnType`), or `None` if its type was not resolvable.
    #[must_use]
    pub fn member_type(&self, handle: u64) -> Option<u64> {
        self.frozen
            .member_type_handle
            .get(&self.arena, handle)
            .map(|(high, low)| (u64::from(high) << 32) | u64::from(low))
            .or_else(|| self.member_type_handle.get(&handle).copied())
    }

    /// Records a method's `MethodAttributes` flags (for `MethodBase.Is*`), keyed by its handle.
    pub fn bind_method_attrs(&mut self, handle: u64, attrs: u32) {
        self.method_attrs.insert(handle, attrs);
    }

    /// The `MethodAttributes` flags of the method whose asm-folded handle is `handle`, or `None`.
    #[must_use]
    pub fn method_attrs(&self, handle: u64) -> Option<u32> {
        self.frozen
            .method_attrs
            .get(&self.arena, handle)
            .or_else(|| self.method_attrs.get(&handle).copied())
    }

    /// Records the full name used for exception matching. The enclosing
    /// classes of a nested type precede its name (ECMA-335 II.22.32).
    pub fn bind_type_full_name(&mut self, type_id: TypeId, full_name: String) {
        self.type_full_names.insert(type_id, full_name);
    }

    /// The full name recorded for `type_id`, including any enclosing classes.
    #[must_use]
    pub fn type_full_name(&self, type_id: TypeId) -> Option<&str> {
        self.frozen
            .type_full_names
            .get(&self.arena, type_id)
            .and_then(|id| self.frozen.name_pool.str_at(&self.arena, id))
            .or_else(|| self.type_full_names.get(&type_id).map(String::as_str))
    }

    /// For a failed initializer .NET reports the name and namespace on the
    /// TypeDef row (ECMA-335 II.22.37). A nested row has an empty namespace.
    /// Remove the arguments first because they can contain nested types too.
    #[cfg(feature = "exceptions")]
    pub(crate) fn initializer_type_name(&self, type_id: TypeId) -> Option<&str> {
        let definition = self.type_full_name(type_id)?.split('[').next()?;
        definition.rsplit('+').next()
    }

    /// The exception TAG of `type_id`: [`crate::exception::exception_tag`] of its full name. `None`
    /// if no full name was recorded (so `0`, the no-exception sentinel, is never produced from a
    /// missing name). Identical to `lamella_metadata::Assembly::exception_tag` for the same type,
    /// so a thrown exception is identified the same way in the interpreter, the AOT image, and the
    /// emitter -- the basis for crossing the AOT <-> interpreter boundary in mixed mode.
    #[cfg(feature = "exceptions")]
    #[must_use]
    pub fn exception_tag_of(&self, type_id: TypeId) -> Option<u32> {
        self.type_full_name(type_id)
            .map(crate::exception::exception_tag)
    }

    /// `type_id`'s base-chain tag VECTOR -- `[tag(type_id), tag(base), ..., tag(System.Exception)]`,
    /// leaf-first up the `extends` chain -- the membership vector a catch is tested against in mixed
    /// mode. Walks the same base chain [`Self::is_subtype`] does (bounded by the type count, so
    /// malformed cyclic metadata cannot loop forever); a type with no recorded full name contributes
    /// no entry but the walk continues to its base. This vector and a live `is_subtype` walk give the
    /// same catch verdict (`exception::tag_is_subtype(catch_tag, &chain)` == `is_subtype(thrown, catch)`),
    /// the equivalence the AOT contract relies on.
    #[cfg(feature = "exceptions")]
    #[must_use]
    pub fn exception_base_chain(&self, type_id: TypeId) -> Vec<u32> {
        let mut chain = Vec::new();
        let mut current = Some(type_id);
        for _ in 0..=self.type_count() {
            match current {
                Some(id) => {
                    if let Some(tag) = self.exception_tag_of(id) {
                        chain.push(tag);
                    }
                    current = self.type_base(id);
                }
                None => break,
            }
        }
        chain
    }

    /// Records the byte `size` of the type a `sizeof` operand token names in assembly `asm`
    /// (a value type's computed layout size, or a primitive's fixed width).
    pub fn set_type_size(&mut self, asm: u8, token: Token, size: u32) {
        self.type_sizes.insert(asm_key(asm, token.0), size);
    }

    /// The byte size of the type a `sizeof` operand token names in assembly `asm`, if
    /// recorded -- what `sizeof` (III.4.25) pushes.
    #[must_use]
    pub fn type_size(&self, asm: u8, token: Token) -> Option<u32> {
        {
        let key = asm_key(asm, token.0);
        self.frozen.type_sizes.get(&self.arena, key).or_else(|| self.type_sizes.get(&key).copied())
    }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "reflection")]
    #[test]
    fn event_attributes_keep_member_and_assembly_identity_across_freezes() {
        let mut module = Module::new();
        let first_type = module.add_type(Vec::new());
        let second_type = module.add_type(Vec::new());
        let attr_type = module.add_type(alloc::vec![Value::Int32(0)]);
        let ctor = module.add_method(0, one_ret_raw(), 1);
        module.bind_type_token(0, Token(0x0200_0001), first_type);
        module.bind_type_token(1, Token(0x0100_0001), first_type);
        module.bind_type_token(1, Token(0x0200_0001), second_type);
        let first = asm_key(0, 0x0200_0001);
        let alias = asm_key(1, 0x0100_0001);
        let second = asm_key(1, 0x0200_0001);
        let property = asm_key(0, 0x1700_0001);
        let event = asm_key(0, 0x1400_0001);
        let other_event = asm_key(1, 0x1400_0001);
        module.bind_type_property_name(first, "Signal", property);
        module.bind_type_event_name(first, "Signal", event);
        module.bind_type_event_name(second, "Signal", other_event);
        for (target, code) in [(property, 11), (event, 17), (other_event, 23)] {
            module.add_custom_attribute(target, LoadedAttribute {
                ctor, type_id: attr_type, positional: Vec::new(),
                named: alloc::vec![(NamedMember::Field(0), AttrValue::Int { value: code, wide: false })],
            });
        }
        let check = |module: &Module, phase| {
            assert_eq!(module.type_property_handle(alias, "Signal"), Some(property), "{phase}");
            assert_eq!(module.type_event_handle(alias, "Signal"), Some(event), "{phase}");
            assert_eq!(module.type_event_handle(second, "Signal"), Some(other_event), "{phase}");
            assert_eq!(module.type_event_handle(first, "Missing"), None, "{phase}");
            for (handle, code) in [(first, 17), (alias, 17), (second, 23)] {
                for inherit in [0, 1] {
                    let mut vm = crate::Vm::new();
                    let name = vm.heap_mut().alloc_string(&"Signal".encode_utf16().collect::<Vec<_>>()).unwrap();
                    let result = crate::intrinsics::type_event_custom_attributes(&mut vm, module, &[
                        Value::NativeInt(handle as i64), Value::Object(name), Value::Int32(inherit),
                    ]).expect("event attributes");
                    let Some(Value::Object(array)) = result else { panic!("attribute array") };
                    assert_eq!(vm.heap().array_len(array), Some(1), "{phase}");
                    let Some(Value::Object(attribute)) = vm.heap().array_get(array, 0) else { panic!("attribute instance") };
                    assert_eq!(vm.heap().instance_field(attribute, 0), Some(Value::Int32(code)), "{phase}");
                }
            }
        };
        check(&module, "live");
        module.freeze();
        assert!(module.type_events_by_name.is_empty());
        check(&module, "frozen");
        // A name sorting before existing names shifts the shared pool's ranks.
        module.bind_type_event_name(first, "Earlier", asm_key(0, 0x1400_0002));
        module.freeze();
        check(&module, "refrozen");
        assert_eq!(module.type_event_handle(first, "Earlier"), Some(asm_key(0, 0x1400_0002)));
    }

    /// The trim keeps an abstract method's dispatch signature with the type that declares it and drops it
    /// with that type, as it does the method's other reflection records, and the heap report counts it.
    /// Where no lookup that finds methods is kept, nothing reads the signature and it is dropped as well.
    #[cfg(all(feature = "code-in-place", feature = "reflection"))]
    #[test]
    fn a_trim_keeps_an_abstract_methods_signature_only_with_its_type() {
        for lookup in ["type_get_methods", "type_get_fields"] {
            let mut module = Module::new();
            let id = crate::intrinsic_registry::intrinsic_id(lookup);
            let func = crate::intrinsic_registry::intrinsic_by_id(id).expect("a registered lookup");
            module.add_intrinsic(0, func, id, 2);
            let kept = module.add_type(Vec::new());
            let dropped = module.add_type(Vec::new());
            module.bind_type_token(0, Token(0x0200_0001), kept);
            module.bind_type_token(0, Token(0x0200_0002), dropped);
            let keep_method = asm_key(0, 0x0600_0001);
            let drop_method = asm_key(0, 0x0600_0002);
            let method = |handle| ReflectMethod { handle, is_static: false, is_public: true };
            module.bind_type_methods(asm_key(0, 0x0200_0001), alloc::vec![method(keep_method)]);
            module.bind_type_methods(asm_key(0, 0x0200_0002), alloc::vec![method(drop_method)]);
            module.bind_abstract_method_sig(keep_method, "R|SzArray(Class(N.Left.Item)),");
            module.bind_abstract_method_sig(drop_method, "R|SzArray(Class(N.Right.Item)),");
            module.retain_reachable(&[true], &[true, false], &BTreeSet::new());
            assert_eq!(module.abstract_method_sig(keep_method).is_some(), lookup == "type_get_methods", "{lookup}");
            assert_eq!(module.abstract_method_sig(drop_method), None, "{lookup}");
        }
    }

    #[cfg(all(feature = "code-in-place", feature = "reflection"))]
    #[test]
    fn generic_parameter_names_follow_their_definitions_through_trimming() {
        let mut module = Module::new();
        let kept = asm_key(1, 0x0200_0001);
        let dropped = asm_key(1, 0x0200_0002);
        for handle in [kept, dropped] {
            let id = module.add_type(Vec::new());
            module.bind_type_token(1, Token(handle as u32), id);
            module.bind_type_parameters(handle, "Key,Value".into());
        }
        module.retain_reachable(&[], &[true, false], &BTreeSet::new());
        let image = module.write_baked(None).unwrap();
        let (baked, _) = Module::from_baked(Box::leak(image.into_boxed_slice())).unwrap();
        assert_eq!(baked.type_parameters(kept), Some("Key,Value"));
        assert_eq!(baked.type_parameters(dropped), None);
    }

    /// Where no lookup that finds events is kept, the trim drops their names, and the attributes on them.
    #[cfg(all(feature = "code-in-place", feature = "reflection"))]
    #[test]
    fn a_trim_without_a_lookup_of_events_drops_their_names_and_attributes() {
        let mut module = Module::new();
        let declaring = module.add_type(Vec::new());
        module.bind_type_token(0, Token(0x0200_0001), declaring);
        let (handle, event) = (asm_key(0, 0x0200_0001), asm_key(0, 0x1400_0001));
        module.bind_type_event_name(handle, "Signal", event);
        let ctor = module.add_method(0, one_ret_raw(), 1);
        let attribute = LoadedAttribute { ctor, type_id: declaring, positional: Vec::new(), named: Vec::new() };
        module.add_custom_attribute(event, attribute);
        module.retain_reachable(&[true], &[true], &BTreeSet::new());
        assert_eq!(module.type_event_handle(handle, "Signal"), None);
        assert_eq!(module.custom_attributes_of(event).count(), 0);
    }

    #[cfg(all(feature = "code-in-place", feature = "reflection"))]
    #[test]
    fn event_attributes_keep_their_event_index_through_trimming_and_baking() {
        let mut module = Module::new();
        let kept = module.add_type(Vec::new());
        let dropped = module.add_type(Vec::new());
        module.bind_type_token(0, Token(0x0200_0001), kept);
        module.bind_type_token(0, Token(0x0200_0002), dropped);
        let keep_handle = asm_key(0, 0x0200_0001);
        let drop_handle = asm_key(0, 0x0200_0002);
        let keep_event = asm_key(0, 0x1400_0001);
        let drop_event = asm_key(0, 0x1400_0002);
        module.bind_type_event_name(keep_handle, "Signal", keep_event);
        module.bind_type_event_name(drop_handle, "Signal", drop_event);
        module.bind_type_property_name(keep_handle, "Signal", asm_key(0, 0x1700_0001));
        let ctor = module.add_method(0, one_ret_raw(), 1);
        for target in [keep_event, drop_event] {
            module.add_custom_attribute(target, LoadedAttribute {
                ctor, type_id: kept, positional: Vec::new(),
                named: Vec::new(),
            });
        }
        for reader in ["type_get_event_row", "get_custom_attributes"] {
            let id = crate::intrinsic_registry::intrinsic_id(reader);
            let func = crate::intrinsic_registry::intrinsic_by_id(id).expect("a registered reader");
            module.add_intrinsic(0, func, id, 2);
        }
        module.retain_reachable(&[true, true, true], &[true, false], &BTreeSet::new());
        assert_eq!(module.custom_attributes_of(keep_event).count(), 1);
        assert_eq!(module.custom_attributes_of(drop_event).count(), 0);
        assert_eq!(module.type_event_handle(drop_handle, "Signal"), None);
        let image = module.write_baked(None).expect("bake event index");
        let older = image_without_trailing_tables(&image, 2);
        let (baked, _) = Module::from_baked(Box::leak(image.into_boxed_slice())).expect("read event index");
        assert_eq!(baked.type_event_handle(keep_handle, "Signal"), Some(keep_event));
        assert_eq!(baked.custom_attributes_of(keep_event).count(), 1);
        assert_eq!(baked.type_event_handle(drop_handle, "Signal"), None);
        assert_eq!(baked.type_property_handle(keep_handle, "Signal"), Some(asm_key(0, 0x1700_0001)));
        assert_eq!(Module::from_baked(Box::leak(older.into_boxed_slice())).err(), Some(BakeError::NotAnImage));
    }

    /// The entry assembly is FIRST-WINS, and the case that needs it is the REPL: an incremental
    /// delta loads AFTER the program and carries an entry token of its own, so a last-wins rule
    /// would rename the domain to whichever fragment the user typed most recently. Nothing else
    /// exercises a second binding, so without this the rule is a comment on an untaken branch.
    #[test]
    fn the_entry_assembly_is_the_first_one_bound_not_the_last() {
        let mut module = Module::new();
        assert_eq!(module.entry_assembly(), None, "nothing has entered an assembly");
        module.bind_entry_assembly(1);
        module.bind_entry_assembly(2);
        assert_eq!(module.entry_assembly(), Some(1), "a later delta must not take the domain");
    }

    /// The loaded-assembly ids are ascending, which IS load order, and a name bound twice for one
    /// assembly does not list it twice.
    #[test]
    fn assembly_ids_are_ascending_and_unique() {
        let mut module = Module::new();
        assert!(module.assembly_ids().is_empty());
        module.bind_assembly_name(2, String::from("program, Version=0.0.0.0"));
        module.bind_assembly_name(0, String::from("corlib, Version=0.0.0.0"));
        module.bind_assembly_name(1, String::from("library, Version=0.0.0.0"));
        module.bind_assembly_name(1, String::from("library, Version=0.0.0.0"));
        assert_eq!(module.assembly_ids(), alloc::vec![0, 1, 2]);
    }

    #[test]
    fn method_debug_names_round_trip() {
        let mut module = Module::new();
        module.set_method_debug(
            0,
            String::from("Program.Twice"),
            Vec::from([String::from("this"), String::new(), String::from("count")]),
        );
        assert_eq!(module.method_name(0), Some("Program.Twice"));
        assert_eq!(module.arg_name(0, 0), Some("this"));
        assert_eq!(module.arg_name(0, 1), None);
        assert_eq!(module.arg_name(0, 2), Some("count"));
        assert_eq!(module.arg_name(0, 3), None);
        assert_eq!(module.method_name(1), None);
        assert_eq!(module.arg_name(1, 0), None);
    }

    /// The raw-body bytes of a one-`ret` method, in the shape [`Module::add_method`] takes under
    /// the active feature set: owned by default, and a RAM-resident value under `flash-image`,
    /// which gets its lifetime without leaking a stand-in for a flash slice.
    fn one_ret_raw() -> RawCil {
        use lamella_cil::{Instruction, Opcode, write_method_body};
        let body = MethodBodyImage {
            max_stack: 1,
            init_locals: false,
            local_var_sig: None,
            code: Vec::from([Instruction::simple(Opcode::Ret)]).into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let bytes = write_method_body(&body).expect("encode").into_boxed_slice();
        #[cfg(not(feature = "flash-image"))]
        {
            bytes
        }
        #[cfg(feature = "flash-image")]
        {
            RawCil::Ram(bytes)
        }
    }

    #[test]
    fn field_offsets_survive_the_freeze() {
        let mut module = Module::new();
        let pair = module.add_type(alloc::vec![Value::Int32(0), Value::Int32(0)]);
        module.set_type_field_offsets(pair, 8, 4, &[0, 4]);
        module.freeze();
        let census: BTreeMap<&str, usize> = module.table_census().into_iter().collect();
        assert_eq!(census["field_offsets"], 0, "freeze drains the builder map");
        assert_eq!(census["field offset runs (frozen)"], 1);
        let layout = module.type_field_offsets(pair).expect("the frozen run reads back");
        assert_eq!((layout.end(), layout.alignment(), layout.slot_count()), (8, 4, 2));
        assert_eq!(
            [0, 1, 2, 3].map(|slot| layout.offset_of(slot)),
            [Some(0), Some(4), Some(8), None]
        );
        assert_eq!([0, 4, 8, 2].map(|byte| layout.slot_at(byte)), [Some(0), Some(1), Some(2), None]);
        assert!(module.type_field_offsets(pair + 1).is_none(), "no other type has a run");
    }

    #[test]
    fn array_prim_kinds_survive_the_freeze() {
        let mut module = Module::new();
        let byte_elem = Token(0x0100_0009);
        let long_elem = Token(0x0100_000A);
        module.bind_array_prim_kind(0, byte_elem, PrimKind::U1);
        module.bind_array_prim_kind(0, long_elem, PrimKind::I8);
        assert_eq!(module.array_prim_kind(0, byte_elem), Some(PrimKind::U1));

        module.freeze();

        let census: BTreeMap<&str, usize> = module.table_census().into_iter().collect();
        assert_eq!(census["array_prim_kinds"], 0, "freeze drains the builder map");
        assert_eq!(module.array_prim_kind(0, byte_elem), Some(PrimKind::U1));
        assert_eq!(module.array_prim_kind(0, long_elem), Some(PrimKind::I8));
        assert_eq!(module.array_prim_kind(0, Token(0x0100_0001)), None);
        assert_eq!(module.array_prim_kind(1, byte_elem), None, "unknown assembly");
    }

    #[test]
    fn stack_struct_storage_descriptors_preserve_kinds_and_reject_bad_records() {
        let mut module = Module::new();
        let owner = module.add_type(Vec::new());
        let mut kinds: Vec<_> = (1..=8).map(|code| FieldStorage::Primitive(PrimKind::from_code(code).unwrap())).collect();
        kinds.extend([FieldStorage::Native, FieldStorage::Reference, FieldStorage::ValueType(73)]);
        module.set_type_field_storage(owner, &kinds);
        let check = |module: &Module| {
            for (slot, kind) in kinds.iter().enumerate() {
                assert_eq!(module.type_field_storage(owner, slot), Some(*kind));
            }
            assert_eq!(module.type_field_storage(owner, kinds.len()), None);
            assert_eq!(module.type_field_storage(owner, usize::MAX), None);
            assert_eq!(module.type_field_storage(owner + 1, 0), None);
        };
        check(&module);
        module.freeze();
        check(&module);
        assert!(module.field_storage.is_empty());
        module.set_type_field_storage(owner, &[FieldStorage::Native]);
        assert_eq!(module.type_field_storage(owner, 0), Some(FieldStorage::Native));
        module.freeze();
        assert_eq!(module.type_field_storage(owner, 0), Some(FieldStorage::Native));
        assert_eq!(module.type_field_storage(owner, 1), None);
        let (offset, _) = module.frozen.field_storage_runs.get(&module.arena, owner as u64).unwrap();
        module.arena.write_u32(offset as usize, 99);
        assert_eq!(module.type_field_storage(owner, 0), None);
        module.arena.write_u32(offset as usize, 1);
        module.arena.write_u32(offset as usize + 4, 257);
        assert_eq!(module.type_field_storage(owner, 0), None);
        module.arena.bytes.to_mut().truncate(offset as usize + 4);
        assert_eq!(module.type_field_storage(owner, 0), None);
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn stack_struct_storage_table_is_required_in_a_baked_image() {
        let mut module = Module::new();
        let owner = module.add_type(alloc::vec![Value::Int32(0)]);
        module.set_type_field_offsets(owner, 4, 4, &[0]);
        module.set_type_field_storage(owner, &[FieldStorage::Primitive(PrimKind::I4)]);
        module.freeze();
        let image = module.write_baked(None).unwrap();
        let older = image_without_trailing_tables(&image, 1);
        let (baked, _) = Module::from_baked(Box::leak(image.into_boxed_slice())).unwrap();
        assert_eq!(baked.type_field_storage(owner, 0), Some(FieldStorage::Primitive(PrimKind::I4)));
        assert_eq!(baked.type_field_offsets(owner).unwrap().end(), 4);
        assert_eq!(Module::from_baked(Box::leak(older.into_boxed_slice())).err(), Some(BakeError::NotAnImage));
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn trimming_a_body_also_removes_its_argument_and_local_layout() {
        let bake = |record_unused: bool| {
            let mut module = Module::new();
            let owner = module.add_type(alloc::vec![Value::Int32(0)]);
            let unused = module.add_method(0, one_ret_raw(), 1);
            let entry = module.add_method(0, one_ret_raw(), 0);
            if record_unused {
                module.set_method_slot_kinds(unused, &[SlotKind::Struct], &[SlotKind::Native]);
                module.set_method_slot_struct_type(unused, true, 0, owner);
            }
            module.set_method_slot_kinds(entry, &[], &[SlotKind::Struct]);
            module.set_method_slot_struct_type(entry, false, 0, owner);
            module.retain_reachable(&[false, true], &[true], &BTreeSet::new());
            let image = module.write_baked(Some(entry)).unwrap();
            let size = image.len();
            let (baked, _) = Module::from_baked(Box::leak(image.into_boxed_slice())).unwrap();
            assert_eq!(baked.method_local_struct_type(entry, 0), Some(owner));
            assert_eq!(baked.method_slot_kinds(unused), None);
            assert_eq!(baked.method_arg_struct_type(unused, 0), None);
            size
        };
        assert_eq!(bake(true), bake(false));
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn slot_kinds_and_static_storage_survive_the_bake() {
        let mut module = Module::new();
        let owner = module.add_type(alloc::vec![Value::Int32(0)]);
        let method = module.add_method(0, one_ret_raw(), 2);
        let args = [SlotKind::Primitive(PrimKind::I4), SlotKind::Struct];
        let locals = [SlotKind::Native, SlotKind::Struct, SlotKind::Reference];
        module.set_method_slot_kinds(method, &args, &locals);
        module.set_method_slot_struct_type(method, true, 1, owner);
        module.set_method_slot_struct_type(method, false, 1, owner);
        let unrecorded = module.reserve_static_slot(Value::Int32(0));
        let slot = module.reserve_static_slot(Value::Int32(0));
        module.set_static_storage(slot, FieldStorage::ValueType(owner));
        module.freeze();
        let image = module.write_baked(None).unwrap();
        let older = image_without_trailing_tables(&image, 3);
        let (baked, _) = Module::from_baked(Box::leak(image.into_boxed_slice())).unwrap();
        let codes = |kinds: &[SlotKind]| kinds.iter().map(|kind| kind.code()).collect::<Vec<u8>>();
        let (arg_codes, local_codes) = baked.method_slot_kinds(method).expect("the slot kinds are baked");
        assert_eq!((arg_codes, local_codes), (&codes(&args)[..], &codes(&locals)[..]));
        assert_eq!(baked.method_local_kind(method, 2), Some(SlotKind::Reference));
        assert_eq!(baked.method_arg_struct_type(method, 1), Some(owner));
        assert_eq!(baked.method_local_struct_type(method, 1), Some(owner));
        assert_eq!(baked.method_local_struct_type(method, 0), None, "a slot of another kind has no type");
        assert_eq!(baked.method_arg_struct_type(method, 2), None, "past the arguments");
        assert_eq!(baked.static_storage(slot), Some(FieldStorage::ValueType(owner)));
        assert_eq!(baked.static_storage(unrecorded), None);
        assert_eq!(Module::from_baked(Box::leak(older.into_boxed_slice())).err(), Some(BakeError::NotAnImage));
    }

    #[test]
    fn frozen_token_lookups_use_the_dense_column_and_spill() {
        let mut module = Module::new();
        let first = module.add_method(0, one_ret_raw(), 0);
        let second = module.add_method(0, one_ret_raw(), 0);
        let external = module.add_method(1, one_ret_raw(), 0);
        let outlier = module.add_method(1, one_ret_raw(), 0);
        module.bind_token(0, Token::new(0x06, 1), first);
        module.bind_token(0, Token::new(0x06, 5), second);
        module.bind_token(0, Token::new(0x0A, 3), external);
        module.bind_token(0, Token::new(0x0B, 1_000_000), outlier);

        module.freeze();

        let census: BTreeMap<&str, usize> = module.table_census().into_iter().collect();
        assert_eq!(census["by_token"], 0, "freeze drains the builder map");
        assert_eq!(census["token spill entries (frozen)"], 1, "the sparse outlier spills");
        assert_eq!(module.resolve(0, Token::new(0x06, 1)), Some(first));
        assert_eq!(module.resolve(0, Token::new(0x06, 5)), Some(second));
        assert_eq!(
            module.resolve(0, Token::new(0x0A, 3)),
            Some(external),
            "a MemberRef row resolves via its own dense column"
        );
        assert_eq!(module.resolve(0, Token::new(0x0B, 1_000_000)), Some(outlier));
        assert_eq!(module.resolve(0, Token::new(0x06, 3)), None, "unbound row in range");
        assert_eq!(module.resolve(0, Token::new(0x06, 9)), None, "row past the column");
        assert_eq!(module.resolve(2, Token::new(0x06, 1)), None, "unknown assembly");

        let late = module.add_method(0, one_ret_raw(), 0);
        module.bind_token(0, Token::new(0x06, 3), late);
        assert_eq!(
            module.resolve(0, Token::new(0x06, 3)),
            Some(late),
            "a post-freeze bind (a REPL delta) resolves through the overlay map"
        );

        module.freeze();
        assert_eq!(
            module.resolve(0, Token::new(0x06, 3)),
            Some(late),
            "a second freeze folds the overlay into the frozen tables"
        );
        assert_eq!(module.resolve(0, Token::new(0x0A, 3)), Some(external), "spill carried over");
    }

    #[cfg(not(feature = "code-in-place"))]
    #[test]
    fn raw_bodies_decode_lazily_and_under_preload() {
        use lamella_cil::Opcode;
        let mut module = Module::new();
        let id = module.add_method(0, one_ret_raw(), 0);

        assert_eq!(module.preload_bodies(), 1, "one managed body decoded");
        let decoded = module.method_body(id).expect("a managed body");
        assert_eq!(decoded.code.len(), 1);
        assert_eq!(decoded.code[0].opcode, Opcode::Ret);
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn a_baked_image_boots_and_resolves_like_the_module_it_came_from() {
        use lamella_cil::{Instruction, Opcode, Operand, write_method_body};
        let mut module = Module::new();
        let add_body = MethodBodyImage {
            max_stack: 2,
            init_locals: false,
            local_var_sig: None,
            code: Vec::from([
                Instruction::new(Opcode::Ldarg0, Operand::None),
                Instruction::new(Opcode::Ldarg1, Operand::None),
                Instruction::simple(Opcode::Add),
                Instruction::simple(Opcode::Ret),
            ])
            .into_boxed_slice(),
            handlers: Vec::new().into_boxed_slice(),
        };
        let raw: RawCil = RawCil::Ram(write_method_body(&add_body).expect("encode").into_boxed_slice());
        let add = module.add_method(0, raw, 2);
        module.bind_token(0, Token::new(0x06, 1), add);
        let write_line = module.add_intrinsic(
            0,
            crate::intrinsics::console_write_line_empty,
            crate::intrinsic_registry::intrinsic_id("console_write_line_empty"),
            0,
        );
        module.bind_token(0, Token::new(0x0A, 1), write_line);
        module.bind_string(0, Token::new(0x70, 1), &[104, 105]);

        let image = module.write_baked(Some(add)).expect("bake");
        let leaked: &'static [u8] = Box::leak(image.into_boxed_slice());
        let (booted, entry) = Module::from_baked(leaked).expect("boot");

        assert_eq!(entry, Some(add));
        assert_eq!(booted.resolve(0, Token::new(0x06, 1)), Some(add));
        assert_eq!(booted.resolve(0, Token::new(0x0A, 1)), Some(write_line));
        assert_eq!(
            booted.resolve_string_le(0, Token::new(0x70, 1)),
            Some(&[104u8, 0, 105, 0][..]),
            "the ldstr pool survives the round trip"
        );
        assert_eq!(booted.arena.resident_len(), 0, "the arena is borrowed, zero RAM");
        let mut vm = Vm::new();
        let result = crate::interp::run(
            &booted,
            &mut vm,
            add,
            Vec::from([Value::Int32(40), Value::Int32(2)]),
        )
        .expect("run from the baked image");
        assert_eq!(result, Some(Value::Int32(42)));
    }

    /// What every method-record accessor answers for one method: its kind (managed or not), argument
    /// count, code bytes, exception clauses, clause count and intrinsic id.
    #[cfg(feature = "code-in-place")]
    type RecordAnswers = (
        Option<bool>,
        Option<u16>,
        Option<Vec<u8>>,
        Vec<Option<EhClause>>,
        Option<u32>,
    );

    #[cfg(feature = "code-in-place")]
    fn record_answers(module: &Module, id: MethodId) -> RecordAnswers {
        (
            module.method_kind(id).map(|kind| matches!(kind, MethodKind::Managed)),
            module.method_arg_count(id),
            module.method_code_bytes(id).map(<[u8]>::to_vec),
            (0..=module.method_eh_count(id)).map(|index| module.method_eh_clause(id, index)).collect(),
            module.intrinsic_id(id),
        )
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn each_method_record_accessor_reads_the_same_answer_from_a_baked_image() {
        use lamella_cil::{EhKind, Instruction, InstructionRange, Opcode, Operand};
        let mut module = Module::new();
        let guarded = module.add_method_image(
            0,
            MethodBodyImage {
                max_stack: 1,
                init_locals: false,
                local_var_sig: None,
                code: Vec::from([
                    Instruction::simple(Opcode::LdcI41),
                    Instruction::simple(Opcode::Pop),
                    Instruction::new(Opcode::Leave, Operand::Target(4)),
                    Instruction::simple(Opcode::Endfinally),
                    Instruction::simple(Opcode::Ret),
                ])
                .into_boxed_slice(),
                handlers: Vec::from([EhClause {
                    try_range: InstructionRange { start: 0, end: 3 },
                    handler_range: InstructionRange { start: 3, end: 4 },
                    kind: EhKind::Finally,
                }])
                .into_boxed_slice(),
            },
            3,
        );
        let plain = module.add_method_image(
            0,
            MethodBodyImage {
                max_stack: 1,
                init_locals: false,
                local_var_sig: None,
                code: Vec::from([Instruction::simple(Opcode::LdcI40), Instruction::simple(Opcode::Ret)])
                    .into_boxed_slice(),
                handlers: Vec::new().into_boxed_slice(),
            },
            0,
        );
        let native = module.add_intrinsic(
            0,
            crate::intrinsics::console_write_line_empty,
            crate::intrinsic_registry::intrinsic_id("console_write_line_empty"),
            1,
        );
        let ids = [guarded, plain, native];
        let before: Vec<RecordAnswers> = ids.iter().map(|&id| record_answers(&module, id)).collect();
        assert!(matches!(before[0].3[..], [Some(_), None]), "the guarded body carries its finally clause");
        assert_ne!(before[0].2, before[1].2, "the two bodies differ, so a crossed record would show");

        let image = module.write_baked(Some(plain)).expect("bake");
        let (booted, _) = Module::from_baked(Box::leak(image.into_boxed_slice())).expect("boot");
        for (id, expected) in ids.iter().zip(&before) {
            assert_eq!(&record_answers(&booted, *id), expected, "method {id}");
        }
        assert_eq!(
            record_answers(&booted, native + 1),
            (None, None, None, Vec::from([None]), None),
            "an id past the table has no record"
        );
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn a_corrupt_baked_image_fails_the_checksum() {
        let mut module = Module::new();
        let id = module.add_method(0, one_ret_raw(), 0);
        let image = module.write_baked(Some(id)).expect("bake");

        assert!(baked_image_checksum(&image).is_some(), "a v2 image records a checksum");
        assert_eq!(
            verified_image_checksum(&image),
            baked_image_checksum(&image),
            "on an INTACT image the verified and header-only readers agree"
        );

        {
            let mut damaged = image.clone();
            let last = damaged.len() - 1;
            damaged[last] ^= 0xFF;
            assert_eq!(
                baked_image_checksum(&damaged),
                baked_image_checksum(&image),
                "the header survives content damage -- which is exactly why it cannot be the answer"
            );
            assert_eq!(
                verified_image_checksum(&damaged),
                None,
                "the verified reader refuses it, so the host re-deploys instead of skipping"
            );
        }

        let clean: &'static [u8] = Box::leak(image.clone().into_boxed_slice());
        assert!(Module::from_baked(clean).is_ok(), "the clean image boots");

        let mut bytes = image;
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let corrupt: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        assert!(
            matches!(Module::from_baked(corrupt), Err(BakeError::ChecksumMismatch { .. })),
            "a corrupted image is rejected by the checksum, not run"
        );
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn trim_demotes_an_unreachable_intrinsic_to_an_empty_body() {
        let mut module = Module::new();
        let reached = module.add_intrinsic(
            0,
            crate::intrinsics::console_write_line_empty,
            crate::intrinsic_registry::intrinsic_id("console_write_line_empty"),
            0,
        );
        let unreached = module.add_intrinsic(
            0,
            crate::intrinsics::array_clone,
            crate::intrinsic_registry::intrinsic_id("array_clone"),
            1,
        );

        let (methods, types, strings) = module.reachable_set(Some(reached));
        assert!(methods[reached as usize], "the entry intrinsic is reached");
        assert!(!methods[unreached as usize], "nothing reaches the other intrinsic");
        module.retain_reachable(&methods, &types, &strings);

        assert!(
            matches!(module.methods[reached as usize], Method::Intrinsic { .. }),
            "a reached intrinsic keeps its binding"
        );
        assert!(
            matches!(module.methods[unreached as usize], Method::Managed { .. }),
            "an unreached intrinsic demotes to an empty managed body (no baked demand)"
        );

        let image = module.write_baked(None).expect("bake");
        let leaked: &'static [u8] = Box::leak(image.into_boxed_slice());
        let (_booted, entry) = Module::from_baked(leaked).expect("boot the trimmed bake");
        assert_eq!(entry, None);
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn in_place_bodies_stay_raw_in_flash() {
        use lamella_cil::{Opcode, decode_at};
        let mut module = Module::new();
        let id = module.add_method(0, one_ret_raw(), 0);

        assert_eq!(module.preload_bodies(), 0, "nothing decodes under in_place");
        let code = module.method_code_bytes(id).expect("flash code bytes");
        let (instruction, next) = decode_at(code, 0).expect("decode the first instruction");
        assert_eq!(instruction.opcode, Opcode::Ret);
        assert_eq!(next, code.len());
        assert_eq!((module.method_eh_count(id), module.method_eh_clause(id, 0)), (0, None));
    }

    #[test]
    fn implements_interface_walks_the_interface_extends_chain() {
        let mut module = Module::new();
        let ienumerable = module.add_type(Vec::new());
        let icollection = module.add_type(Vec::new());
        let ilist = module.add_type(Vec::new());
        let idictionary = module.add_type(Vec::new());
        let icomparer = module.add_type(Vec::new());
        let array_list = module.add_type(Vec::new());
        let hashtable = module.add_type(Vec::new());

        module.set_type_interfaces(icollection, Vec::from([ienumerable]));
        module.set_type_interfaces(ilist, Vec::from([icollection]));
        module.set_type_interfaces(idictionary, Vec::from([icollection]));
        module.set_type_interfaces(array_list, Vec::from([ilist]));
        module.set_type_interfaces(hashtable, Vec::from([idictionary]));

        assert!(module.implements_interface(array_list, ilist));
        assert!(module.implements_interface(array_list, icollection));
        assert!(module.implements_interface(array_list, ienumerable));
        assert!(!module.implements_interface(array_list, icomparer));
        assert!(!module.implements_interface(array_list, idictionary));

        assert!(module.implements_interface(hashtable, idictionary));
        assert!(module.implements_interface(hashtable, icollection));
        assert!(module.implements_interface(hashtable, ienumerable));
        assert!(!module.implements_interface(hashtable, ilist));

        let derived = module.add_type(Vec::new());
        module.set_type_base(derived, Some(array_list));
        assert!(module.implements_interface(derived, ilist));
        assert!(module.implements_interface(derived, ienumerable));
        assert!(!module.implements_interface(derived, icomparer));
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn a_baked_image_carries_every_recorded_type_id_and_delegate_type() {
        const METHOD_DEF: u8 = 0x06;

        let mut module = Module::new();
        let string_type = module.add_type(Vec::new());
        assert_eq!(string_type, 0, "the first added type is id 0, which is what makes this a test");
        let array_type = module.add_type(Vec::new());
        let delegate_type = module.add_type(Vec::new());
        let runtime_type = module.add_type(Vec::new());
        let exception_type = module.add_type(Vec::new());

        module.set_intrinsic_type_id(IntrinsicType::String, string_type);
        module.set_intrinsic_type_id(IntrinsicType::Array, array_type);
        module.set_intrinsic_type_id(IntrinsicType::RuntimeType, runtime_type);
        module.set_intrinsic_type_id(IntrinsicType::Exception, exception_type);
        module.mark_delegate_ctor(0, Token::new(METHOD_DEF, 7), Some(delegate_type));
        module.mark_delegate_ctor(0, Token::new(METHOD_DEF, 9), None);

        for which in IntrinsicType::ALL {
            assert!(
                module.intrinsic_type_id(which).is_some(),
                "{which:?} was recorded on the live module"
            );
        }

        let image = module.write_baked(None).expect("bake");
        let leaked: &'static [u8] = Box::leak(image.into_boxed_slice());
        let (baked, _entry) = Module::from_baked(leaked).expect("the image reads back");

        assert_eq!(baked.intrinsic_type_id(IntrinsicType::String), Some(string_type));
        assert_eq!(baked.intrinsic_type_id(IntrinsicType::Array), Some(array_type));
        assert_eq!(baked.intrinsic_type_id(IntrinsicType::RuntimeType), Some(runtime_type));
        assert_eq!(baked.intrinsic_type_id(IntrinsicType::Exception), Some(exception_type));
        assert_eq!(
            baked.delegate_ctor_type(0, Token::new(METHOD_DEF, 7)),
            Some(delegate_type),
            "a delegate's type must survive the bake, or a device answers GetType differently"
        );
        assert!(baked.is_delegate_ctor(0, Token::new(METHOD_DEF, 9)));
        assert_eq!(
            baked.delegate_ctor_type(0, Token::new(METHOD_DEF, 9)),
            None,
            "a ctor marked without a type stays typeless rather than acquiring id 0"
        );
        assert!(!baked.is_delegate_ctor(0, Token::new(METHOD_DEF, 11)));
        assert_eq!(baked.delegate_ctor_type(0, Token::new(METHOD_DEF, 11)), None);
    }

    /// A host knows an image holds a program as the board's boot does ([`checked_image`]): one this
    /// build bakes with an entry point does, and it boots; its header alone, the image without its
    /// entry, and the image cut short do not. The shortest directory the format writes is the one
    /// [`BAKED_IMAGE_MIN_LEN`] counts.
    #[cfg(feature = "code-in-place")]
    #[test]
    fn a_host_knows_an_image_holds_a_program_as_its_boot_does() {
        let mut directory = Vec::new();
        FrozenTables::default().write_directory(&mut directory);
        assert_eq!(directory.len(), DIRECTORY_MIN_LEN, "the shortest directory this format writes");

        let mut module = Module::new();
        let entry = module.add_method(0, one_ret_raw(), 0);
        let image = module.write_baked(Some(entry)).expect("bake");
        assert!(image.len() >= BAKED_IMAGE_MIN_LEN);
        assert!(baked_image_holds_a_program(&image), "an image this build bakes with an entry");
        let leaked: &'static [u8] = Box::leak(image.clone().into_boxed_slice());
        assert!(matches!(Module::from_baked(leaked), Ok((_, Some(_)))), "and it boots");

        let mut header_alone = image[..DIRECTORY_START].to_vec();
        header_alone[8 + HEADER_DIRECTORY_LEN_INDEX * 8..8 + HEADER_ARENA_LEN_INDEX * 8 + 8].fill(0);
        let mut no_entry = image.clone();
        no_entry[8..16].fill(0);
        for (name, bytes) in [
            ("its header alone, recording no directory and no arena", header_alone),
            ("the image without its entry point", no_entry),
            ("the image cut short", image[..image.len() - 1].to_vec()),
        ] {
            assert!(!baked_image_holds_a_program(&bytes), "{name}");
        }
    }

    /// **THE HOST, THE BOARD'S DEPLOY STATUS AND ITS BOOT REFUSE ONE IMAGE ALIKE** ([`checked_image`]),
    /// changed from one this build bakes in the header's words, which its checksum does not cover, or
    /// in the content, which it does: the directory 16 bytes longer and the arena 16 bytes shorter,
    /// which leaves the checksum over the two as it was; a byte of the arena changed, the header's
    /// checksum kept; an entry that names none of the image's methods; a method table or a static
    /// constructor list past the arena; and a directory or an arena length at `u64::MAX`, whose sum
    /// overflowed at boot.
    #[cfg(feature = "code-in-place")]
    #[test]
    fn the_host_the_deploy_status_and_the_boot_refuse_one_image_alike() {
        let mut module = Module::new();
        let entry = module.add_method(0, one_ret_raw(), 0);
        let image = module.write_baked(Some(entry)).expect("bake");
        let read = |index: usize| image_word(&image[8..], index).expect("a header word");
        let with = |changes: &[(usize, u64)]| {
            let mut changed = image.clone();
            for &(index, value) in changes {
                changed[8 + index * 8..16 + index * 8].copy_from_slice(&value.to_le_bytes());
            }
            changed
        };
        let (directory, arena) = (read(HEADER_DIRECTORY_LEN_INDEX), read(HEADER_ARENA_LEN_INDEX));
        let with_record_word = |word: usize, value: u32| {
            let mut changed = image.clone();
            let arena_start = DIRECTORY_START + directory as usize;
            let entry = read(HEADER_ENTRY_INDEX) as usize - 1;
            let at = arena_start + read(HEADER_METHOD_TABLE_INDEX) as usize + entry * 24 + word * 4;
            changed[at..at + 4].copy_from_slice(&value.to_le_bytes());
            let checksum = image_checksum(&changed[DIRECTORY_START..arena_start], &changed[arena_start..]);
            changed[8 + HEADER_CHECKSUM_INDEX * 8..16 + HEADER_CHECKSUM_INDEX * 8].copy_from_slice(&checksum.to_le_bytes());
            changed
        };
        let mut corrupt = image.clone();
        *corrupt.last_mut().expect("an arena") ^= 1;
        let leaked: &'static [u8] = Box::leak(image.clone().into_boxed_slice());
        assert!(baked_image_holds_a_program(&image), "the host takes the image as baked");
        assert!(verified_image_checksum(&image).is_some(), "the deploy status names it");
        assert!(Module::from_baked(leaked).is_ok(), "and it boots");
        for (name, bytes) in [
            ("the boundary between directory and arena moved",
                with(&[(HEADER_DIRECTORY_LEN_INDEX, directory + 16), (HEADER_ARENA_LEN_INDEX, arena - 16)])),
            ("a byte of the arena changed", corrupt),
            ("an entry past the methods", with(&[(HEADER_ENTRY_INDEX, read(HEADER_METHOD_COUNT_INDEX) + 1)])),
            ("a method table past the arena", with(&[(HEADER_METHOD_TABLE_INDEX, arena)])),
            ("a static constructor past the arena", with(&[(HEADER_STATIC_CTOR_COUNT_INDEX, 1), (HEADER_STATIC_CTORS_INDEX, arena)])),
            ("a directory length at u64::MAX", with(&[(HEADER_DIRECTORY_LEN_INDEX, u64::MAX)])),
            ("an arena length at u64::MAX", with(&[(HEADER_ARENA_LEN_INDEX, u64::MAX)])),
            ("an entry whose record is an intrinsic's", with_record_word(0, 1)),
            ("an entry with no instruction", with_record_word(3, 0)),
            ("an entry whose body lies past the arena", with_record_word(2, arena as u32)),
            ("a static constructor naming no method",
                with(&[(HEADER_STATIC_CTOR_COUNT_INDEX, 1), (HEADER_STATIC_CTORS_INDEX, read(HEADER_METHOD_TABLE_INDEX) + 12)])),
            ("a method-to-assembly column past the arena", with(&[(HEADER_METHOD_ASM_INDEX, arena)])),
        ] {
            assert!(!baked_image_holds_a_program(&bytes), "the host: {name}");
            assert_eq!(verified_image_checksum(&bytes), None, "the deploy status: {name}");
            assert!(Module::from_baked(Box::leak(bytes.into_boxed_slice())).is_err(), "the boot: {name}");
        }
    }

    /// An enum's SIGN survives a bake, at every unsigned width. `unbox.any` normalizes an enum's box
    /// to the enum's underlying primitive, so a module that read every enum as signed unboxed a
    /// `byte`-backed enum as `sbyte` and refused it as `byte` -- at every width.
    #[cfg(feature = "code-in-place")]
    #[test]
    fn a_baked_image_keeps_an_unsigned_enum_unsigned() {
        const TYPE_DEF: u8 = 0x02;
        let cases: [(u32, u8, bool, CastPrim); 5] = [
            (1, 1, true, CastPrim::U1),
            (2, 2, true, CastPrim::U2),
            (3, 4, true, CastPrim::U4),
            (4, 8, true, CastPrim::U8),
            (5, 4, false, CastPrim::I4),
        ];
        let mut module = Module::new();
        for &(row, width, unsigned, _) in &cases {
            let token = Token::new(TYPE_DEF, row).0;
            module.set_enum_constant(0, token, 1, String::from("A"));
            module.set_enum_width(0, token, width);
            if unsigned {
                module.set_enum_unsigned(0, token);
            }
        }
        for &(row, _, _, want) in &cases {
            let handle = asm_key(0, Token::new(TYPE_DEF, row).0);
            assert_eq!(
                module.enum_underlying_prim_by_handle(handle),
                Some(want),
                "the live module, row {row}"
            );
        }

        let image = module.write_baked(None).expect("bake");
        let leaked: &'static [u8] = Box::leak(image.into_boxed_slice());
        let (baked, _entry) = Module::from_baked(leaked).expect("the image reads back");
        for &(row, _, _, want) in &cases {
            let handle = asm_key(0, Token::new(TYPE_DEF, row).0);
            assert_eq!(
                baked.enum_underlying_prim_by_handle(handle),
                Some(want),
                "the baked module, row {row}: an enum's sign must survive the bake, or unbox.any \
                 of its box accepts the wrong primitive"
            );
        }
    }

    /// Every cast-test shape survives a bake. A module that dropped them matched each cast leniently:
    /// on a baked image any class instance `is string[]` and `int[] is object[]` answered true.
    #[cfg(feature = "code-in-place")]
    #[test]
    fn a_baked_image_keeps_every_cast_shape() {
        const TYPE_SPEC: u8 = 0x1B;
        let named = asm_key(3, Token::new(0x02, 9).0);
        let prims = [
            CastPrim::Bool,
            CastPrim::Char,
            CastPrim::I1,
            CastPrim::U1,
            CastPrim::I2,
            CastPrim::U2,
            CastPrim::I4,
            CastPrim::U4,
            CastPrim::I8,
            CastPrim::U8,
            CastPrim::F4,
            CastPrim::F8,
            CastPrim::I,
            CastPrim::U,
        ];
        let mut shapes: Vec<CastElem> = prims.iter().map(|&prim| CastElem::Prim(prim)).collect();
        shapes.extend([
            CastElem::String,
            CastElem::Object,
            CastElem::Void,
            CastElem::Pointer(Box::new(CastElem::Void)),
            CastElem::Pointer(Box::new(CastElem::Prim(CastPrim::I4))),
            CastElem::Pointer(Box::new(CastElem::Pointer(Box::new(CastElem::Named(named))))),
            CastElem::Array(Box::new(CastElem::Pointer(Box::new(CastElem::Named(named))))),
            CastElem::Named(named),
            CastElem::Lenient,
            CastElem::GenericValueType,
            CastElem::Array(Box::new(CastElem::GenericValueType)),
            CastElem::VectorInterface(Box::new(CastElem::Prim(CastPrim::I4))),
            CastElem::VectorInterface(Box::new(CastElem::Object)),
            CastElem::VectorInterface(Box::new(CastElem::Named(named))),
            CastElem::VectorInterface(Box::new(CastElem::Array(Box::new(CastElem::String)))),
            CastElem::VectorInterface(Box::new(CastElem::GenericValueType)),
            CastElem::Array(Box::new(CastElem::Prim(CastPrim::I4))),
            CastElem::Array(Box::new(CastElem::Array(Box::new(CastElem::Named(named))))),
            CastElem::Array(Box::new(CastElem::Lenient)),
            CastElem::Array(Box::new(CastElem::Object)),
            CastElem::MdArray { element: Box::new(CastElem::Prim(CastPrim::I4)), rank: 1 },
            CastElem::MdArray { element: Box::new(CastElem::Prim(CastPrim::I4)), rank: 2 },
            CastElem::Array(Box::new(CastElem::MdArray {
                element: Box::new(CastElem::Named(named)), rank: 3,
            })),
            CastElem::MdArray {
                element: Box::new(CastElem::Array(Box::new(CastElem::MdArray {
                    element: Box::new(CastElem::String), rank: 2,
                }))), rank: 3,
            },
            CastElem::VectorInterface(Box::new(CastElem::MdArray {
                element: Box::new(CastElem::Object), rank: 2,
            })),
        ]);

        let mut module = Module::new();
        for (row, shape) in shapes.iter().enumerate() {
            module.bind_cast_elem(1, Token::new(TYPE_SPEC, row as u32 + 1), shape.clone());
        }
        let image = module.write_baked(None).expect("bake");
        let leaked: &'static [u8] = Box::leak(image.into_boxed_slice());
        let (baked, _entry) = Module::from_baked(leaked).expect("the image reads back");
        for (row, shape) in shapes.iter().enumerate() {
            let handle = asm_key(1, Token::new(TYPE_SPEC, row as u32 + 1).0);
            assert_eq!(
                baked.cast_elem(handle).as_ref(),
                Some(shape),
                "a cast shape must survive the bake, or its cast is matched leniently on a device"
            );
        }
        assert_eq!(baked.cast_elem(asm_key(1, Token::new(TYPE_SPEC, 99).0)), None);

        assert_eq!(CastElem::from_frozen_record(0x63 << 8, 0), None);
        assert_eq!(CastElem::from_frozen_record((CAST_LEAF_PRIM << 8) | (99 << 16), 0), None);
        let (vector, token) = CastElem::VectorInterface(Box::new(CastElem::Prim(CastPrim::I4)))
            .frozen_record()
            .expect("a vector interface freezes");
        assert_eq!((vector >> 8) & 0xFF, CAST_LEAF_VECTOR_INTERFACE);
        assert!(((vector >> 8) & 0xFF) > CAST_LEAF_GENERIC_VALUE_TYPE, "a kind no older runtime knows");
        assert_eq!(
            CastElem::from_frozen_record(vector, token),
            Some(CastElem::VectorInterface(Box::new(CastElem::Prim(CastPrim::I4))))
        );
    }

    #[test]
    fn extended_cast_shapes_validate_their_arena_records() {
        let shape = CastElem::Array(Box::new(CastElem::MdArray {
            element: Box::new(CastElem::Prim(CastPrim::I4)), rank: 2,
        }));
        let mut arena = TableArena::default();
        let (code, offset) = shape.write_frozen_record(&mut arena).unwrap();
        assert_eq!(CastElem::read_frozen_record(&arena, code, offset), Some(shape));
        assert_eq!(CastElem::from_frozen_record(code, offset), None, "compact readers reject extended shapes");
        assert_eq!(CastElem::read_frozen_record(&arena, code, u32::MAX), None);
        let original = arena.clone();
        arena.bytes.to_mut().pop();
        assert_eq!(CastElem::read_frozen_record(&arena, code, offset), None, "truncated record");
        arena = original.clone();
        arena.write_u32(offset as usize, u32::MAX);
        assert_eq!(CastElem::read_frozen_record(&arena, code, offset), None, "oversized count");
        arena = original;
        arena.write_u32(offset as usize + 12, 99);
        assert_eq!(CastElem::read_frozen_record(&arena, code, offset), None, "unknown wrapper kind");
    }

    /// Which named cast targets an array is an instance of survives a bake, and every other
    /// reader still sees those tokens as plain `Named`. Without it a baked image with no corlib
    /// could not tell `(IEnumerable)array`, which holds, from `(IComparable)array`, which throws.
    #[cfg(feature = "code-in-place")]
    #[test]
    fn a_baked_image_keeps_which_names_an_array_is_an_instance_of() {
        const TYPE_REF: u8 = 0x01;
        let base = Token::new(TYPE_REF, 4);
        let other = Token::new(TYPE_REF, 5);
        let mut module = Module::new();
        module.bind_cast_elem(2, base, CastElem::Named(asm_key(2, base.0)));
        module.bind_cast_elem(2, other, CastElem::Named(asm_key(2, other.0)));
        module.mark_array_base_name(2, base);
        assert!(module.cast_names_array_base(asm_key(2, base.0)), "live, before any freeze");
        assert!(!module.cast_names_array_base(asm_key(2, other.0)));

        let image = module.write_baked(None).expect("bake");
        let leaked: &'static [u8] = Box::leak(image.into_boxed_slice());
        let (baked, _entry) = Module::from_baked(leaked).expect("the image reads back");
        for token in [base, other] {
            let handle = asm_key(2, token.0);
            assert_eq!(baked.cast_elem(handle), Some(CastElem::Named(handle)));
        }
        assert!(baked.cast_names_array_base(asm_key(2, base.0)));
        assert!(!baked.cast_names_array_base(asm_key(2, other.0)));

        assert!(CAST_LEAF_NAMED_ARRAY_BASE > CAST_LEAF_VECTOR_INTERFACE, "a kind no older runtime knows");
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn an_image_carries_the_one_format_tag_this_build_writes() {
        let image = Module::new().write_baked(None).expect("bake an empty module");
        assert_eq!(&image[..4], b"LML1");
        let tag = u32::from_le_bytes(image[4..8].try_into().expect("a format word"));
        assert_eq!(tag, u32::from(lamella_wire::image_format::PRE_RELEASE | 1));
    }

    #[cfg(feature = "code-in-place")]
    #[test]
    fn an_image_whose_directory_holds_more_than_its_format_defines_is_refused() {
        let image = Module::new().write_baked(None).expect("bake an empty module");
        let leaked: &'static [u8] = Box::leak(image.clone().into_boxed_slice());
        assert!(Module::from_baked(leaked).is_ok(), "the image as baked boots");
        let longer = image_with_extra_directory_words(&image, &[0xBDE, 2, 0xDEAD_BEEF, 7]);
        let leaked: &'static [u8] = Box::leak(longer.into_boxed_slice());
        assert_eq!(Module::from_baked(leaked).err(), Some(BakeError::NotAnImage));
    }

    /// A board's bus table with two rows: I2C bus 0 of three words and SPI bus 1 of two.
    fn two_bus_table() -> Vec<u32> {
        alloc::vec![
            lamella_board_buses::MAGIC, 1, 2, 2,
            2, 0, 3, 0x4009_0000, 0x250, 150_000_000,
            3, 1, 2, 0x4008_0000, 17,
        ]
    }

    /// What `BoardBuses.Length` and `Word` answer over `module`, for the table above.
    fn assert_serves_two_bus_table(module: &Module, carrier: &str) {
        assert_eq!(module.board_bus_length(2, 0), 3, "{carrier}: I2C bus 0");
        assert_eq!(module.board_bus_length(3, 1), 2, "{carrier}: SPI bus 1");
        let i2c: Vec<u32> = (0..3).map(|index| module.board_bus_word(2, 0, index)).collect();
        assert_eq!(i2c, [0x4009_0000, 0x250, 150_000_000], "{carrier}: I2C bus 0's words");
        let spi: Vec<u32> = (0..2).map(|index| module.board_bus_word(3, 1, index)).collect();
        assert_eq!(spi, [0x4008_0000, 17], "{carrier}: SPI bus 1's words");
        for (kind, bus) in [(1, 0), (2, 1), (3, 0), (4, 0), (-1, 0), (2, -1)] {
            assert_eq!(module.board_bus_length(kind, bus), 0, "{carrier}: kind {kind}, bus {bus}");
            assert_eq!(module.board_bus_word(kind, bus, 0), 0, "{carrier}: kind {kind}, bus {bus}");
        }
        assert_eq!(module.board_bus_word(2, 0, 3), 0, "{carrier}: past I2C bus 0's last word");
        assert_eq!(module.board_bus_word(2, 0, -1), 0, "{carrier}: a negative index");
    }

    /// A table the runtime would misread is refused by name, as the bus table crate names it, and a
    /// refused table leaves the module serving the one it had.
    #[test]
    fn a_bus_table_is_checked_before_it_is_served() {
        use lamella_board_buses::Fault;
        let good = two_bus_table();
        let mut module = Module::new();
        assert_eq!(module.set_board_buses(&good), Ok(()));
        let with = |edit: &dyn Fn(&mut Vec<u32>)| {
            let mut table = good.clone();
            edit(&mut table);
            table
        };
        let cases: [(&str, Vec<u32>, Fault); 3] = [
            ("another magic", with(&|table| table[0] = 0x4C42_5553), Fault::NotABusTable),
            ("version 2", with(&|table| table[1] = 2), Fault::UnsupportedVersion(2)),
            ("a repeated row", with(&|table| table[10..12].copy_from_slice(&[2, 0])),
                Fault::OutOfOrder { kind: 2, bus: 0 }),
        ];
        for (what, table, fault) in cases {
            assert_eq!(
                module.set_board_buses(&table),
                Err(BakeError::BusTable(fault)),
                "{what}: {table:x?}"
            );
            assert_serves_two_bus_table(&module, what);
        }
    }

    /// A module carrying no table answers -1 for every bus -- the board with no buses an image
    /// baked with no board named is -- and its words are 0.
    #[test]
    fn a_module_without_a_bus_table_answers_minus_one_for_every_bus() {
        let module = Module::new();
        for (kind, bus) in [(1, 0), (2, 0), (3, 0), (6, 9), (-1, -1)] {
            assert_eq!(module.board_bus_length(kind, bus), -1, "kind {kind}, bus {bus}");
            assert_eq!(module.board_bus_word(kind, bus, 0), 0, "kind {kind}, bus {bus}");
        }
    }

    /// A board that has no buses has a table of no rows, and every bus of it answers 0 -- so an
    /// image built for such a board stays distinguishable from one built for no board, which
    /// answers -1.
    #[test]
    fn a_table_of_no_rows_answers_zero_for_every_bus() {
        let mut module = Module::new();
        module
            .set_board_buses(&[lamella_board_buses::MAGIC, 1, 2, 0])
            .expect("a header with no rows is a table");
        for (kind, bus) in [(1, 0), (2, 0), (3, 0), (6, 9), (-1, -1)] {
            assert_eq!(module.board_bus_length(kind, bus), 0, "kind {kind}, bus {bus}");
            assert_eq!(module.board_bus_word(kind, bus, 0), 0, "kind {kind}, bus {bus}");
        }
    }

    /// The table a host sets is served as set, and again from the image it is baked into, where the
    /// module borrows it from the image's arena as a board borrows it from flash.
    #[cfg(feature = "code-in-place")]
    #[test]
    fn the_bus_table_survives_the_bake_and_is_served_from_the_image() {
        let mut module = Module::new();
        module.set_board_buses(&two_bus_table()).expect("a well-formed table");
        assert_serves_two_bus_table(&module, "as set");
        let image = module.write_baked(None).expect("bake");
        assert_serves_two_bus_table(&module, "after its own bake");
        let leaked: &'static [u8] = Box::leak(image.into_boxed_slice());
        let (baked, _) = Module::from_baked(leaked).expect("the image boots");
        assert!(baked.is_baked());
        assert_serves_two_bus_table(&baked, "baked");
        assert_eq!(
            baked.table_census().iter().find(|(name, _)| *name == "board bus table words (frozen)"),
            Some(&("board bus table words (frozen)", two_bus_table().len())),
            "the census counts the image's table"
        );

        let mut none = Module::new();
        let image = none.write_baked(None).expect("bake");
        let leaked: &'static [u8] = Box::leak(image.into_boxed_slice());
        let (baked, _) = Module::from_baked(leaked).expect("the image boots");
        assert_eq!(baked.board_bus_length(2, 0), -1, "an image baked without a table has none");
    }

    /// A table this runtime cannot read refuses the image at boot, by name, even with its checksum
    /// intact -- a later layout version, here -- and a table the directory places outside the
    /// arena refuses it as no image at all.
    #[cfg(all(feature = "code-in-place", feature = "board-buses"))]
    #[test]
    fn an_image_whose_bus_table_this_runtime_cannot_read_is_refused_at_boot() {
        let mut module = Module::new();
        module.set_board_buses(&two_bus_table()).expect("a well-formed table");
        let image = module.write_baked(None).expect("bake");
        let word_at = |image: &[u8], index: usize| image_word(&image[8..], index).expect("header word");
        let directory_start = DIRECTORY_START;
        let directory_len = word_at(&image, HEADER_DIRECTORY_LEN_INDEX) as usize;
        let arena_start = directory_start + directory_len;
        // The bus table's pair is the sixth from the directory's end: the event index, the field
        // storage table and the three slot tables follow it.
        let pair_at = arena_start - 6 * 16;
        let table_offset = u64::from_le_bytes(image[pair_at..pair_at + 8].try_into().expect("8 bytes"));
        let resealed = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut image = image.clone();
            edit(&mut image);
            let checksum = image_checksum(&image[directory_start..arena_start], &image[arena_start..]);
            let at = 8 + HEADER_CHECKSUM_INDEX * 8;
            image[at..at + 8].copy_from_slice(&checksum.to_le_bytes());
            let leaked: &'static [u8] = Box::leak(image.into_boxed_slice());
            Module::from_baked(leaked).map(|_| ())
        };

        let version_at = arena_start + table_offset as usize + 4;
        assert_eq!(
            resealed(&|image| image[version_at..version_at + 4].copy_from_slice(&2u32.to_le_bytes())),
            Err(BakeError::BusTable(lamella_board_buses::Fault::UnsupportedVersion(2)))
        );
        assert_eq!(
            resealed(&|image| image[pair_at..pair_at + 8].copy_from_slice(&u64::MAX.to_le_bytes())),
            Err(BakeError::NotAnImage),
            "a table placed past the arena's end"
        );
        assert_eq!(resealed(&|_| {}), Ok(()), "the image itself boots");
    }
}
