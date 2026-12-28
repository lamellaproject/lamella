//! The conversions that `System.Array` makes between two element types: a number that is widened, and a box that is taken
//! apart.
//!
//! Most programs copy between arrays of one type, so none of this is in `CopyCore` and `SetFlatValue`, which every one of
//! them reaches. `Array.Copy` and `Array.SetValue` ask the two functions here first, and a call that has nothing to convert
//! goes past them ([`crate::as_stored`]).

use super::*;
use MirType::{I32, ObjectRef};
use crate::resolver::{ARRAY_CAST_CLASS_OFFSET, ELEMENT_KIND_NULLABLE, ELEMENT_KIND_OPAQUE, ELEMENT_KIND_REFERENCE};
use lamella_metadata::signature::element::{BOOLEAN, CHAR, I1, I2, I4, I8, R4, R8, U1, U2, U4, U8};

/// The types that `Array.Copy` and `Array.SetValue` widen a primitive type to, itself among them, as a set of type codes
/// (ECMA-335 II.23.1.16).
pub(super) fn destinations(from: u8) -> u16 {
    let floating = (1 << R4) | (1 << R8);
    let signed = (1 << I4) | (1 << I8) | floating;
    let wide = signed | (1 << U4) | (1 << U8);
    let widening = match from {
        BOOLEAN | R8 => 0,
        CHAR | U2 => (1 << CHAR) | (1 << U2) | wide,
        I1 => (1 << I2) | signed,
        U1 => (1 << CHAR) | (1 << I2) | (1 << U2) | wide,
        I2 => signed,
        I4 => (1 << I8) | floating,
        U4 => (1 << I8) | (1 << U8) | floating,
        I8 | U8 => floating,
        R4 => 1 << R8,
        _ => return 0,
    };
    widening | (1 << from)
}

/// The body that a compiled class library has for `method` of its type `owner`, in the place of the one that the source has:
/// for the two methods here, whose C# bodies answer false. That is right in the interpreter, which converts in `CopyCore`
/// and `SetFlatValue`, and nowhere else.
pub(super) fn body_in_place_of_its_own(owner: &lamella_metadata::TypeName<'_>, method: Option<&str>) -> Option<Function> {
    match (owner.namespace, owner.name, method?) {
        ("System", "Array", "CopyConverted") => Some(copy()),
        ("Lamella.Runtime", "ArrayAccess", "StoreConverted") => Some(store()),
        _ => None,
    }
}

fn number(mb: &mut MirBuilder, n: u32) -> ValueId {
    mb.emit(I32, Inst::ConstInt { ty: I32, value: i64::from(n) })
}

fn binary(mb: &mut MirBuilder, op: BinOp, lhs: ValueId, rhs: ValueId) -> ValueId {
    mb.emit(I32, Inst::Binary { op, lhs, rhs })
}

fn compare(mb: &mut MirBuilder, op: CmpOp, lhs: ValueId, rhs: ValueId) -> ValueId {
    mb.emit(I32, Inst::Compare { op, lhs, rhs })
}

fn check(mb: &mut MirBuilder, op: CmpOp, lhs: ValueId, rhs: ValueId, failed: usize) {
    let condition = compare(mb, op, lhs, rhs);
    let next = mb.block();
    mb.branch(condition, next, failed);
    mb.at(next);
}

fn word(mb: &mut MirBuilder, descriptor: ValueId, offset: u32) -> ValueId {
    mb.emit(I32, Inst::DescriptorWord { descriptor, offset })
}

/// The size of a value of the type, which its box holds and an array of it strides by.
fn payload(mb: &mut MirBuilder, descriptor: ValueId) -> ValueId {
    word(mb, descriptor, 0)
}

fn address_of(mb: &mut MirBuilder, object: ValueId) -> ValueId {
    mb.emit(I32, Inst::Convert { value: object, kind: ConvKind::RefToInt })
}

/// How far the type code at `descriptor` is from the first primitive one: the code that `unbox.any` reads from the
/// descriptor's Type object (ECMA-335 III.4.33). For an enum it is the code of the integer type under it. Reading it
/// allocates nothing.
fn primitive(mb: &mut MirBuilder, descriptor: ValueId, other: usize) -> ValueId {
    let base = mb.emit(ObjectRef, Inst::TypeObject { descriptor });
    let code = mb.emit(I32, Inst::FieldLoad { base, offset: crate::resolver::TYPE_KIND_OFFSET });
    let first = number(mb, u32::from(BOOLEAN));
    let past = binary(mb, BinOp::Sub, code, first);
    let last = number(mb, u32::from(R8 - BOOLEAN));
    check(mb, CmpOp::UnsignedLe, past, last, other);
    past
}

/// Goes on where a value of the type `src` can be widened to one of the type `dst`, before any byte is written. It leaves
/// for `other` where one of the two is no primitive, for `invalid` where .NET does not widen the one to the other, and for
/// `floating` where the destination is a floating-point type, for which there is no code here. Answers what [`extend`]
/// needs of the source.
fn conversion(
    mb: &mut MirBuilder,
    src: ValueId,
    dst: ValueId,
    other: usize,
    invalid: usize,
    floating: usize,
) -> ValueId {
    let from = primitive(mb, src, other);
    let to = primitive(mb, dst, other);
    let bytes = (BOOLEAN..=R8).flat_map(|code| (destinations(code) >> BOOLEAN).to_le_bytes()).collect();
    let table = mb.emit(I32, Inst::DataAddr { bytes });
    let offset = binary(mb, BinOp::Add, from, from);
    let address = binary(mb, BinOp::Add, table, offset);
    let row = mb.emit(I32, Inst::Load { address, width: 2, signed: false });
    let one = number(mb, 1);
    let bit = binary(mb, BinOp::Shl, one, to);
    let allowed = binary(mb, BinOp::And, row, bit);
    let valid = mb.block();
    mb.branch(allowed, valid, invalid);
    mb.at(valid);
    let integer = number(mb, u32::from(U8 - BOOLEAN));
    check(mb, CmpOp::UnsignedLe, to, integer, floating);
    from
}

/// Writes the `size` bytes at `src` to `dst` and fills the element up to `width` bytes: with the sign bit for a signed type,
/// with zeros for an unsigned one (ECMA-335 I.12.1.2). Both native targets are little endian. `from` is the distance of the
/// source's type code from [`BOOLEAN`], and the code of a signed type is even.
fn extend(mb: &mut MirBuilder, src: ValueId, dst: ValueId, size: ValueId, width: ValueId, from: ValueId) {
    let one = number(mb, 1);
    let seven = number(mb, 7);
    let last = binary(mb, BinOp::Sub, size, one);
    let address = binary(mb, BinOp::Add, src, last);
    let high = mb.emit(I32, Inst::Load { address, width: 1, signed: true });
    let sign = binary(mb, BinOp::ShrSigned, high, seven);
    let unsigned = binary(mb, BinOp::And, from, one);
    let mask = binary(mb, BinOp::Sub, unsigned, one);
    let value = binary(mb, BinOp::And, sign, mask);
    mb.side(Inst::CopyBlock { dst, src, size });
    let tail = binary(mb, BinOp::Add, dst, size);
    let extra = binary(mb, BinOp::Sub, width, size);
    mb.side(Inst::FillBlock { dst: tail, value, size: extra });
}

/// `ArrayAccess.StoreConverted(array, value, index)`: true when it widened the box `value` into the element. It answers
/// false where nothing is to be widened, for `SetFlatValue` to store the value or to refuse it: for a null, for a box of the
/// element's own type, and where one of the two is no primitive type. .NET converts a box of an enum to the integer type
/// under it, but no integer to an enum.
pub(super) fn store() -> Function {
    let (mut mb, params) = MirBuilder::new(&[ObjectRef, ObjectRef, I32]);
    let (array, value, index) = (params[0], params[1], params[2]);
    let [decline, narrow, stop] = [mb.block(), mb.block(), mb.block()];

    mb.at(0);
    let given = address_of(&mut mb, value);
    let zero = number(&mut mb, 0);
    check(&mut mb, CmpOp::Ne, given, zero, decline);
    let array_desc = mb.emit(I32, Inst::LoadTypeDesc { object: array });
    let kind = word(&mut mb, array_desc, 4);
    let opaque = number(&mut mb, ELEMENT_KIND_OPAQUE);
    check(&mut mb, CmpOp::Ne, kind, opaque, decline);
    let target = array_element_descriptor(&mut mb, array_desc, decline);
    let source = mb.emit(I32, Inst::LoadTypeDesc { object: value });
    check(&mut mb, CmpOp::Ne, source, target, decline);
    let from = conversion(&mut mb, source, target, decline, narrow, stop);
    let size = payload(&mut mb, source);
    let width = payload(&mut mb, target);
    check(&mut mb, CmpOp::UnsignedLe, size, width, stop);
    // The caller has checked the index, and that the array has one dimension.
    let base = address_of(&mut mb, array);
    let header = array_header_bytes(&mut mb, None);
    let element = array_element_address_by_width(&mut mb, base, index, width, header);
    extend(&mut mb, given, element, size, width, from);
    let one = number(&mut mb, 1);
    mb.ret(one);

    mb.at(decline);
    mb.ret(zero);

    mb.at(narrow);
    raise_from_array_accessor(
        &mut mb,
        "ArgumentException",
        "Cannot widen from source type to target type either because the source type is a not a primitive type or the conversion cannot be accomplished.",
        Some(I32),
    );

    mb.at(stop);
    mb.unreachable();
    mb.finish(Some(I32))
}

/// `Array.CopyConverted(source, sourceIndex, destination, destinationIndex, length)`: true when it made the copy, by widening
/// each element or by taking each box apart. It raises .NET's exception for a pair of arrays that .NET refuses, even where
/// the range is empty, and for a box of another type than the destination's, with the elements before it copied.
///
/// It answers false for every other pair, which `CopyCore` and the loop behind it copy as stored, and for arguments that
/// `CopyAsStored` has an exception for.
pub(super) fn copy() -> Function {
    let (mut mb, params) = MirBuilder::new(&[ObjectRef, I32, ObjectRef, I32, I32]);
    let (src, src_index, dst, dst_index, length) = (params[0], params[1], params[2], params[3], params[4]);
    let [decline, refuse, bad] = [mb.block(), mb.block(), mb.block()];

    mb.at(0);
    let zero = number(&mut mb, ELEMENT_KIND_REFERENCE);
    let src_base = address_of(&mut mb, src);
    let dst_base = address_of(&mut mb, dst);
    check(&mut mb, CmpOp::Ne, src_base, zero, decline);
    check(&mut mb, CmpOp::Ne, dst_base, zero, decline);
    let src_desc = mb.emit(I32, Inst::LoadTypeDesc { object: src });
    let dst_desc = mb.emit(I32, Inst::LoadTypeDesc { object: dst });
    check(&mut mb, CmpOp::Ne, src_desc, dst_desc, decline);
    // An array of references takes a box of any value, which the loop behind `CopyCore` makes, but no pointer has a box.
    let (src_kind, dst_kind) = (word(&mut mb, src_desc, 4), word(&mut mb, dst_desc, 4));
    let from_pointers = is_pointer_element(&mut mb, src_kind);
    let ruled = binary(&mut mb, BinOp::Or, dst_kind, from_pointers);
    check(&mut mb, CmpOp::Ne, ruled, zero, decline);

    // The rest converts or refuses, which comes after .NET's checks of the ranks and the ranges.
    let (src_mark, dst_mark) = (word(&mut mb, src_desc, 0), word(&mut mb, dst_desc, 0));
    check(&mut mb, CmpOp::Eq, src_mark, dst_mark, decline);
    let rank = marked_array_rank(&mut mb, src_mark, decline);
    for (base, index) in [(src_base, src_index), (dst_base, dst_index)] {
        let first = mb.emit(I32, Inst::Load { address: base, width: 4, signed: false });
        let count = array_dimension_product(&mut mb, base, rank, first);
        check(&mut mb, CmpOp::UnsignedLe, length, count, decline);
        let last = binary(&mut mb, BinOp::Sub, count, length);
        check(&mut mb, CmpOp::UnsignedLe, index, last, decline);
    }

    let nullable = number(&mut mb, ELEMENT_KIND_NULLABLE);
    let start = mb.block();
    let [values, references] = [mb.block(), mb.block()];
    mb.branch(src_kind, values, references);

    // A box of the destination's element type has to fit in the source array (ECMA-335 I.8.7.1). A Nullable<T> takes a null
    // as well, which the loop behind `CopyCore` stores.
    mb.at(references);
    check(&mut mb, CmpOp::Ne, dst_kind, nullable, decline);
    let pointer = is_pointer_element(&mut mb, dst_kind);
    let boxed = mb.block();
    mb.branch(pointer, refuse, boxed);
    mb.at(boxed);
    let source = array_element_descriptor(&mut mb, src_desc, decline);
    let target = array_element_descriptor(&mut mb, dst_desc, decline);
    let assignable = mb.emit(I32, Inst::CastClassScan { args: vec![target, source] });
    let [fits, interface] = [mb.block(), mb.block()];
    mb.branch(assignable, fits, interface);
    mb.at(interface);
    let implements =
        mb.emit(I32, Inst::InterfaceHasArrayElementTag { descriptor: target, array_descriptor: src_desc });
    mb.branch(implements, fits, refuse);
    mb.at(fits);
    let width = payload(&mut mb, target);
    let reference = number(&mut mb, 4);
    mb.jump(start, vec![target, width, reference, zero]);

    // Two arrays of values. `CopyCore` copies those of one class, and the loop behind it a structure from an array that has
    // another descriptor for the same type.
    mb.at(values);
    let src_class = word(&mut mb, src_desc, ARRAY_CAST_CLASS_OFFSET);
    let dst_class = word(&mut mb, dst_desc, ARRAY_CAST_CLASS_OFFSET);
    let known = compare(&mut mb, CmpOp::Ne, src_class, zero);
    let equal = compare(&mut mb, CmpOp::Eq, src_class, dst_class);
    let one_class = binary(&mut mb, BinOp::And, known, equal);
    let two_classes = mb.block();
    mb.branch(one_class, decline, two_classes);
    mb.at(two_classes);
    let pointers = either_pointer_element(&mut mb, src_kind, dst_kind);
    let described = mb.block();
    mb.branch(pointers, refuse, described);
    mb.at(described);
    let source = array_element_descriptor(&mut mb, src_desc, decline);
    let target = array_element_descriptor(&mut mb, dst_desc, decline);
    check(&mut mb, CmpOp::Ne, source, target, decline);
    let floating = mb.block();
    let from = conversion(&mut mb, source, target, refuse, refuse, floating);
    let size = payload(&mut mb, source);
    let width = payload(&mut mb, target);
    check(&mut mb, CmpOp::UnsignedLe, size, width, refuse);
    mb.jump(start, vec![target, width, size, from]);

    let [target, width, stride, from] = mb.enter(start, &[I32; 4])[..] else { unreachable!() };
    let header = array_header_bytes(&mut mb, Some(rank));
    let input = array_element_address_by_width(&mut mb, src_base, src_index, stride, header);
    let output = array_element_address_by_width(&mut mb, dst_base, dst_index, width, header);
    let [head, step, advance, done] = [mb.block(), mb.block(), mb.block(), mb.block()];
    mb.jump(head, vec![length, input, output]);
    let [left, input, output] = mb.enter(head, &[I32; 3])[..] else { unreachable!() };
    mb.branch(left, step, done);

    mb.at(step);
    let [widen, unbox] = [mb.block(), mb.block()];
    mb.branch(src_kind, widen, unbox);
    mb.at(widen);
    extend(&mut mb, input, output, stride, width, from);
    mb.jump(advance, vec![]);

    mb.at(unbox);
    let given = mb.emit(I32, Inst::Load { address: input, width: 4, signed: false });
    check(&mut mb, CmpOp::Ne, given, zero, bad);
    let object = mb.emit(ObjectRef, Inst::Convert { value: given, kind: ConvKind::IntToRef });
    let actual = mb.emit(I32, Inst::LoadTypeDesc { object });
    check(&mut mb, CmpOp::Eq, actual, target, bad);
    mb.side(Inst::CopyBlock { dst: output, src: given, size: width });
    mb.jump(advance, vec![]);

    mb.at(advance);
    let one = number(&mut mb, 1);
    let left = binary(&mut mb, BinOp::Sub, left, one);
    let input = binary(&mut mb, BinOp::Add, input, stride);
    let output = binary(&mut mb, BinOp::Add, output, width);
    mb.jump(head, vec![left, input, output]);

    // An empty range is copied to an array of a floating-point type too.
    mb.at(floating);
    let stop = mb.block();
    mb.branch(length, stop, done);
    mb.at(stop);
    mb.unreachable();

    mb.at(done);
    let made = number(&mut mb, 1);
    mb.ret(made);

    mb.at(decline);
    mb.ret(zero);

    mb.at(refuse);
    raise_from_array_accessor(&mut mb, "ArrayTypeMismatchException", ARRAY_PAIR_REFUSAL, Some(I32));

    mb.at(bad);
    raise_from_array_accessor(
        &mut mb,
        "InvalidCastException",
        "At least one element in the source array could not be cast down to the destination array type.",
        Some(I32),
    );
    mb.finish(Some(I32))
}
