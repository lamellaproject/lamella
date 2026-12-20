//! Value-type layout: the one shared computation of a struct's (or enum's) size,
//! alignment, per-field byte offsets, and reference-offset map.

use crate::signature::SigType;
use alloc::vec::Vec;
use lamella_token::Token;

/// The target's data-layout parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetLayout {
    /// The size and alignment of a managed reference or native pointer: 4 on ARMv6-M
    /// and wasm32, 8 on a 64-bit target.
    pub pointer_size: u32,
    /// An optional cap on field alignment, for a packed or C-interop layout; `None`
    /// uses natural alignment (the default).
    pub max_alignment: Option<u32>,
}

impl TargetLayout {
    /// A 32-bit target with natural alignment (ARMv6-M, wasm32).
    #[must_use]
    pub const fn ilp32() -> TargetLayout {
        TargetLayout {
            pointer_size: 4,
            max_alignment: None,
        }
    }

    /// A 64-bit target with natural alignment.
    #[must_use]
    pub const fn lp64() -> TargetLayout {
        TargetLayout {
            pointer_size: 8,
            max_alignment: None,
        }
    }
}

/// What a type's metadata declares about its layout beside its fields: its `ClassLayout` row (ECMA-335
/// 6th ed II.22.8), which `[StructLayout(LayoutKind.Sequential, Pack = n, Size = m)]` writes, and which a
/// compiler writes for the struct it makes for a fixed-size buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeclaredLayout {
    /// The packing size: no field is aligned to more bytes than this. 0 declares none.
    pub packing: u32,
    /// The size of the whole type in bytes. 0 declares none.
    pub size: u32,
}

/// The computed layout of a value type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeLayout {
    /// Total size in bytes: a multiple of `alignment`, unless the type declares a size of its own.
    pub size: u32,
    /// Alignment in bytes (the largest field alignment, capped by the target).
    pub alignment: u32,
    /// The alignment the values in the type need by themselves: what [`Self::alignment`] would be had neither the
    /// type nor a type inside it declared a packing.
    pub natural_alignment: u32,
    /// Whether a declared packing or size leaves a value in the type at an address that its width does not divide,
    /// taking a word of the target as the widest access: a field of the type, or the same field of the next one in
    /// an array. A layout with no declaration in it never does.
    pub unaligned: bool,
    /// The byte offset of each field, in declaration order.
    pub field_offsets: Vec<u32>,
    /// The byte offsets of the managed-reference slots within the type -- the GC map.
    /// Empty for a blittable value type. Ascending, by construction.
    pub reference_offsets: Vec<u32>,
}

/// Why a value type could not be laid out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    /// A field's type is not one a field may have (`void`, a by-ref, a typed
    /// reference, or a function pointer).
    NotAFieldType(SigType),
    /// A nested value-type field's token could not be resolved to its layout.
    UnresolvedValueType(Token),
    /// A field's type is an instantiation of a value type (`int?`, `KeyValuePair<int, string>`)
    /// that the resolver could not lay out.
    ///
    /// Such a field's size and trace map are its definition's fields with the type arguments
    /// substituted, which takes the definition's assembly and a substitution this crate does not
    /// perform; the resolver passed to [`layout_value_type`] answers it, or this is the refusal.
    UnresolvedInstantiation(SigType),
    /// A field's type still mentions a type parameter, so it has no layout yet.
    ///
    /// **A REFUSAL, NOT A GAP.** `T` has no size until an instantiation supplies one, so there is
    /// no correct number to return and any guess would be a size the collector later walks. Under
    /// bake-time lowering nothing generic should reach layout at all: the baker substitutes first.
    /// Reaching this means the lowering did not run, and saying so loudly is the whole point.
    GenericNotInstantiated(SigType),
}

/// Rounds `offset` up to the next multiple of `align` (a power of two >= 1).
const fn align_up(offset: u32, align: u32) -> u32 {
    (offset + align - 1) & !(align - 1)
}

/// Lays out a value type whose fields have the given signature types, in declaration
/// order.
///
/// `resolve` supplies the layout of a nested value type, so the caller drives recursion with
/// its own assembly or model. It is called with the field's signature, which is one of two
/// shapes: a `ValueType` token, or a `GenericInst` whose definition is a `ValueType` (an
/// instantiation such as `int?`). An instantiation whose definition is a `Class` is a managed
/// reference whatever its arguments are, so it takes a pointer and one reference offset and is
/// never passed to `resolve`.
pub fn layout_value_type(
    fields: &[SigType],
    target: &TargetLayout,
    resolve: &impl Fn(&SigType) -> Option<TypeLayout>,
) -> Result<TypeLayout, LayoutError> {
    layout_declared_value_type(fields, DeclaredLayout::default(), target, resolve)
}

/// [`layout_value_type`] for a type that declares a packing or a size.
///
/// A packing caps the alignment of every field, and so the alignment of the type. A declared size is the
/// type's size when the fields end before it, and the fields' end is the size when they do not. Neither of
/// the two is rounded up to the alignment: `Size = 1` over an `int` and a `byte` makes a type of 5 bytes,
/// and `Size = 6` over an `int` one of 6, as on .NET.
///
/// A type that holds a reference, in a field of its own or inside one, is laid out as if it declared neither,
/// as .NET lays it out. So a reference never lies at an address that a collector could not read it from.
pub fn layout_declared_value_type(
    fields: &[SigType],
    declared: DeclaredLayout,
    target: &TargetLayout,
    resolve: &impl Fn(&SigType) -> Option<TypeLayout>,
) -> Result<TypeLayout, LayoutError> {
    let shapes = fields.iter().map(|field| field_shape(field, target, resolve)).collect::<Result<Vec<_>, _>>()?;
    let declared = if shapes.iter().all(|shape| shape.references.is_empty()) { declared } else { DeclaredLayout::default() };
    let max_alignment = match (target.max_alignment, declared.packing) {
        (cap, 0) => cap,
        (None, packing) => Some(packing),
        (Some(cap), packing) => Some(cap.min(packing)),
    };
    let capped = |alignment: u32, cap: Option<u32>| cap.map_or(alignment, |cap| alignment.min(cap));
    let word = |alignment: u32| alignment.min(target.pointer_size);
    let mut offset = 0u32;
    let mut alignment = 1u32;
    let mut natural_alignment = 1u32;
    let mut unaligned = false;
    let mut field_offsets = Vec::with_capacity(fields.len());
    let mut reference_offsets = Vec::new();

    for shape in shapes {
        let align = capped(shape.alignment, max_alignment);
        let natural = capped(shape.natural_alignment, target.max_alignment);
        offset = align_up(offset, align);
        field_offsets.push(offset);
        for reference in shape.references {
            reference_offsets.push(offset + reference);
        }
        unaligned |= shape.unaligned || !offset.is_multiple_of(word(natural));
        offset += shape.size;
        alignment = alignment.max(align);
        natural_alignment = natural_alignment.max(natural);
    }

    let size = if declared.size == 0 { align_up(offset, alignment) } else { offset.max(declared.size) };
    Ok(TypeLayout {
        size,
        alignment,
        natural_alignment,
        unaligned: unaligned || !size.is_multiple_of(word(natural_alignment)),
        field_offsets,
        reference_offsets,
    })
}

/// What one field takes in its type: its size and alignment, and what [`TypeLayout`] says of the values inside it.
struct FieldShape {
    size: u32,
    alignment: u32,
    natural_alignment: u32,
    unaligned: bool,
    /// The reference offsets within the field, relative to its own start: empty for a primitive, `[0]` for a
    /// reference, and a nested value type's own map.
    references: Vec<u32>,
}

/// One field's [`FieldShape`].
fn field_shape(
    field: &SigType,
    target: &TargetLayout,
    resolve: &impl Fn(&SigType) -> Option<TypeLayout>,
) -> Result<FieldShape, LayoutError> {
    let primitive = |size: u32| {
        Ok(FieldShape { size, alignment: size, natural_alignment: size, unaligned: false, references: Vec::new() })
    };
    let pointer = |is_reference: bool| {
        let references = if is_reference {
            alloc::vec![0]
        } else {
            Vec::new()
        };
        Ok(FieldShape { references, ..primitive(target.pointer_size)? })
    };
    let nested = |layout: TypeLayout| FieldShape {
        size: layout.size,
        alignment: layout.alignment,
        natural_alignment: layout.natural_alignment,
        unaligned: layout.unaligned,
        references: layout.reference_offsets,
    };
    match field {
        SigType::Boolean | SigType::I1 | SigType::U1 => primitive(1),
        SigType::Char | SigType::I2 | SigType::U2 => primitive(2),
        SigType::I4 | SigType::U4 | SigType::R4 => primitive(4),
        SigType::I8 | SigType::U8 | SigType::R8 => primitive(8),
        SigType::IntPtr | SigType::UIntPtr | SigType::Pointer(_) => pointer(false),
        SigType::String
        | SigType::Object
        | SigType::Class(_)
        | SigType::SzArray(_)
        | SigType::Array { .. } => pointer(true),
        SigType::ValueType(token) => {
            Ok(nested(resolve(field).ok_or(LayoutError::UnresolvedValueType(*token))?))
        }
        // An instantiation of a class (`List<int>`, `IEqualityComparer<TKey>`, `Func<T>`) is a
        // managed reference whatever its arguments are, open ones included: one pointer, one
        // reference offset, and no lookup.
        SigType::GenericInst { definition, .. } if matches!(**definition, SigType::Class(_)) => {
            pointer(true)
        }
        // An instantiation of a value type composes like a nested value type, from the layout
        // the resolver substitutes for it.
        SigType::GenericInst { definition, .. }
            if matches!(**definition, SigType::ValueType(_)) =>
        {
            Ok(nested(resolve(field).ok_or_else(|| LayoutError::UnresolvedInstantiation(field.clone()))?))
        }
        SigType::Var(_) | SigType::MVar(_) | SigType::GenericInst { .. } => {
            Err(LayoutError::GenericNotInstantiated(field.clone()))
        }
        SigType::Void | SigType::ByRef(_) | SigType::TypedByRef => {
            Err(LayoutError::NotAFieldType(field.clone()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(fields: &[SigType]) -> TypeLayout {
        layout_value_type(fields, &TargetLayout::ilp32(), &|_| None).expect("lays out")
    }

    #[test]
    fn two_int_struct_is_eight_bytes() {
        let layout = layout(&[SigType::I4, SigType::I4]);
        assert_eq!(layout.field_offsets, [0, 4]);
        assert_eq!(layout.size, 8);
        assert_eq!(layout.alignment, 4);
    }

    #[test]
    fn byte_then_int_pads_to_eight_bytes() {
        let layout = layout(&[SigType::U1, SigType::I4]);
        assert_eq!(layout.field_offsets, [0, 4]);
        assert_eq!(layout.size, 8);
        assert_eq!(layout.alignment, 4);
    }

    #[test]
    fn packs_primitives_with_natural_alignment_and_padding() {
        let layout = layout(&[SigType::I1, SigType::I4, SigType::I8]);
        assert_eq!(layout.field_offsets, [0, 4, 8]);
        assert_eq!(layout.size, 16);
        assert_eq!(layout.alignment, 8);
        assert!(layout.reference_offsets.is_empty());
    }

    #[test]
    fn a_blittable_struct_has_an_empty_reference_map() {
        let layout = layout(&[SigType::I4, SigType::R8, SigType::Char]);
        assert!(layout.reference_offsets.is_empty());
    }

    #[test]
    fn references_are_pointer_sized_and_listed_in_the_map() {
        let layout = layout(&[SigType::I4, SigType::Object, SigType::I4]);
        assert_eq!(layout.field_offsets, [0, 4, 8]);
        assert_eq!(layout.size, 12);
        assert_eq!(layout.alignment, 4);
        assert_eq!(layout.reference_offsets, [4]);
    }

    #[test]
    fn unmanaged_pointers_and_native_ints_are_not_references() {
        let layout = layout(&[
            SigType::IntPtr,
            SigType::Pointer(alloc::boxed::Box::new(SigType::I4)),
        ]);
        assert!(layout.reference_offsets.is_empty());
    }

    #[test]
    fn a_declared_size_holds_where_the_fields_end_before_it_and_neither_is_rounded() {
        let declared = |fields: &[SigType], size: u32| {
            let layout = layout_declared_value_type(fields, DeclaredLayout { packing: 0, size }, &TargetLayout::lp64(), &|_| None).expect("lays out");
            (layout.size, layout.alignment, layout.field_offsets)
        };
        assert_eq!(declared(&[SigType::I4], 32), (32, 4, alloc::vec![0]));
        assert_eq!(declared(&[SigType::I4], 6), (6, 4, alloc::vec![0]));
        assert_eq!(declared(&[SigType::I2, SigType::U1], 7), (7, 2, alloc::vec![0, 2]));
        assert_eq!(declared(&[SigType::I4, SigType::U1], 1), (5, 4, alloc::vec![0, 4]), "a size the fields do not fit in");
        assert_eq!(declared(&[], 5), (5, 1, alloc::vec![]));
    }

    #[test]
    fn a_declared_packing_caps_each_fields_alignment() {
        let packed = |packing: u32, size: u32| {
            let fields = [SigType::U1, SigType::I4, SigType::U1];
            let layout = layout_declared_value_type(&fields, DeclaredLayout { packing, size }, &TargetLayout::lp64(), &|_| None).expect("lays out");
            (layout.size, layout.alignment, layout.field_offsets)
        };
        assert_eq!(packed(0, 0), (12, 4, alloc::vec![0, 4, 8]));
        assert_eq!(packed(1, 0), (6, 1, alloc::vec![0, 1, 5]));
        assert_eq!(packed(2, 0), (8, 2, alloc::vec![0, 2, 6]));
        assert_eq!(packed(1, 9), (9, 1, alloc::vec![0, 1, 5]));
        assert_eq!(packed(8, 0), packed(0, 0), "a packing above every alignment changes nothing");
    }

    #[test]
    fn a_type_that_holds_a_reference_is_laid_out_without_its_declaration() {
        let declared = DeclaredLayout { packing: 1, size: 64 };
        let named = [SigType::U1, SigType::String, SigType::I4];
        let layout = layout_declared_value_type(&named, declared, &TargetLayout::ilp32(), &|_| None).expect("lays out");
        assert_eq!((layout.size, layout.field_offsets, layout.reference_offsets), (12, alloc::vec![0, 4, 8], alloc::vec![4]));
        let inner = layout_value_type(&[SigType::String, SigType::I4], &TargetLayout::ilp32(), &|_| None).expect("lays out");
        let holds = [SigType::U1, SigType::ValueType(Token::new(2, 5)), SigType::I4];
        let layout = layout_declared_value_type(&holds, declared, &TargetLayout::ilp32(), &|_| Some(inner.clone())).expect("lays out");
        assert_eq!((layout.size, layout.field_offsets, layout.reference_offsets), (16, alloc::vec![0, 4, 12], alloc::vec![4]));
    }

    #[test]
    fn a_layout_says_when_a_declaration_leaves_a_value_off_its_alignment() {
        let target = TargetLayout::ilp32();
        let declared = |fields: &[SigType], packing: u32, size: u32| {
            let layout = layout_declared_value_type(fields, DeclaredLayout { packing, size }, &target, &|_| None).expect("lays out");
            (layout.unaligned, layout.alignment, layout.natural_alignment)
        };
        assert_eq!(declared(&[SigType::U1, SigType::I4], 1, 0), (true, 1, 4), "the int lies at byte 1");
        assert_eq!(declared(&[SigType::I4, SigType::I4], 1, 0), (false, 1, 4), "both ints lie at multiples of four");
        assert_eq!(declared(&[SigType::U1, SigType::U1], 1, 5), (false, 1, 1), "a byte lies anywhere");
        assert_eq!(declared(&[SigType::I4], 0, 6), (true, 4, 4), "the int of the next one in an array lies at byte 6");
        assert_eq!(declared(&[SigType::I4], 0, 32), (false, 4, 4));
        assert_eq!(declared(&[SigType::I4, SigType::I8], 4, 0), (false, 4, 8), "a long is two words on a 32-bit target");
        let pair = layout_declared_value_type(&[SigType::I4, SigType::I4], DeclaredLayout { packing: 1, size: 0 }, &target, &|_| None).expect("lays out");
        let holds = |first: SigType| {
            layout_value_type(&[first, SigType::ValueType(Token::new(2, 5))], &target, &|_| Some(pair.clone())).expect("lays out").unaligned
        };
        assert!(holds(SigType::U1), "the pair lies at byte 1");
        assert!(!holds(SigType::I4), "the pair lies at byte 4");
    }

    #[test]
    fn a_struct_of_a_declared_size_takes_that_size_inside_another() {
        let six = layout_declared_value_type(&[SigType::I4], DeclaredLayout { packing: 0, size: 6 }, &TargetLayout::lp64(), &|_| None).expect("lays out");
        let fields = [SigType::U1, SigType::ValueType(Token::new(2, 5)), SigType::U1];
        let layout = layout_value_type(&fields, &TargetLayout::lp64(), &|_| Some(six.clone())).expect("lays out");
        assert_eq!((layout.size, layout.field_offsets), (12, alloc::vec![0, 4, 10]));
    }

    #[test]
    fn the_max_alignment_cap_packs_wider_fields() {
        let target = TargetLayout {
            pointer_size: 4,
            max_alignment: Some(4),
        };
        let layout = layout_value_type(&[SigType::I4, SigType::I8], &target, &|_| None).unwrap();
        assert_eq!(layout.field_offsets, [0, 4]);
        assert_eq!(layout.alignment, 4);
        assert_eq!(layout.size, 12);
    }

    #[test]
    fn a_nested_value_type_composes_its_map_shifted_by_its_offset() {
        let inner = TypeLayout {
            size: 8,
            alignment: 4,
            natural_alignment: 4,
            unaligned: false,
            field_offsets: alloc::vec![0, 4],
            reference_offsets: alloc::vec![0],
        };
        let nested_token = Token::new(crate::tables::table::TYPE_DEF, 2);
        let resolve =
            |field: &SigType| (*field == SigType::ValueType(nested_token)).then(|| inner.clone());
        let layout = layout_value_type(
            &[SigType::I4, SigType::ValueType(nested_token)],
            &TargetLayout::ilp32(),
            &resolve,
        )
        .unwrap();
        assert_eq!(layout.field_offsets, [0, 4]);
        assert_eq!(layout.size, 12);
        assert_eq!(layout.reference_offsets, [4]);
    }

    #[test]
    fn an_unresolved_nested_value_type_is_an_error() {
        let token = Token::new(crate::tables::table::TYPE_DEF, 9);
        let result = layout_value_type(
            &[SigType::ValueType(token)],
            &TargetLayout::ilp32(),
            &|_| None,
        );
        assert_eq!(result, Err(LayoutError::UnresolvedValueType(token)));
    }

    fn instantiation(definition: SigType, arguments: alloc::vec::Vec<SigType>) -> SigType {
        SigType::GenericInst {
            definition: alloc::boxed::Box::new(definition),
            arguments,
        }
    }

    #[test]
    fn a_class_instantiation_is_one_traced_pointer_without_a_lookup() {
        let list = Token::new(crate::tables::table::TYPE_REF, 4);
        let readings = instantiation(SigType::Class(list), alloc::vec![SigType::I4]);
        let layout = layout_value_type(&[SigType::I4, readings], &TargetLayout::ilp32(), &|_| {
            panic!("a class instantiation needs no resolver")
        })
        .unwrap();
        assert_eq!(layout.field_offsets, [0, 4]);
        assert_eq!(layout.size, 8);
        assert_eq!(layout.reference_offsets, [4]);
    }

    #[test]
    fn an_open_class_instantiation_is_a_reference_too() {
        let cell = Token::new(crate::tables::table::TYPE_DEF, 3);
        let field = instantiation(SigType::Class(cell), alloc::vec![SigType::Var(0)]);
        let layout = layout_value_type(&[field], &TargetLayout::ilp32(), &|_| None).unwrap();
        assert_eq!(layout.reference_offsets, [0]);
        assert_eq!(layout.size, 4);
    }

    #[test]
    fn a_value_type_instantiation_composes_the_layout_the_resolver_substitutes() {
        let nullable = Token::new(crate::tables::table::TYPE_REF, 7);
        let limit = instantiation(SigType::ValueType(nullable), alloc::vec![SigType::I4]);
        let wanted = limit.clone();
        let resolve = |field: &SigType| {
            (*field == wanted).then(|| TypeLayout {
                size: 8,
                alignment: 4,
                natural_alignment: 4,
                unaligned: false,
                field_offsets: alloc::vec![0, 4],
                reference_offsets: alloc::vec![],
            })
        };
        let layout =
            layout_value_type(&[SigType::U1, limit], &TargetLayout::ilp32(), &resolve).unwrap();
        assert_eq!(layout.field_offsets, [0, 4]);
        assert_eq!(layout.size, 12);
        assert!(layout.reference_offsets.is_empty());
    }

    #[test]
    fn a_value_type_instantiation_the_resolver_cannot_lay_out_is_named() {
        let pair = Token::new(crate::tables::table::TYPE_DEF, 5);
        let field = instantiation(SigType::ValueType(pair), alloc::vec![SigType::String]);
        let result = layout_value_type(
            core::slice::from_ref(&field),
            &TargetLayout::ilp32(),
            &|_| None,
        );
        assert_eq!(result, Err(LayoutError::UnresolvedInstantiation(field)));
    }

    #[test]
    fn a_type_parameter_still_has_no_layout() {
        let result = layout_value_type(&[SigType::Var(0)], &TargetLayout::ilp32(), &|_| None);
        assert_eq!(
            result,
            Err(LayoutError::GenericNotInstantiated(SigType::Var(0)))
        );
    }

    #[test]
    fn void_is_not_a_field_type() {
        let result = layout_value_type(&[SigType::Void], &TargetLayout::ilp32(), &|_| None);
        assert_eq!(result, Err(LayoutError::NotAFieldType(SigType::Void)));
    }
}
