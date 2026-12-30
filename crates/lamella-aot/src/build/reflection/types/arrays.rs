//! Construct vector type objects without allocating arrays. The program
//! supplies the identities, including parameters owned by other images.
use super::*;
use cil::CallResolver;
use lamella_cil::{Opcode, Operand};
use methods::{binary, compare, plus, require, word};

/// Resolve the leaf in the image that supplied the array literal. A
/// library's reference list can be shorter than the program's list.
fn leaf(
    images: &Images<'_>,
    view: &MetadataResolver<'_>,
    image: usize,
    handle: TypeHandle,
) -> Option<TypeHandle> {
    if image == 0 || resolver::assembly_independent_handle(handle) {
        return Some(handle);
    }
    if let Some((ordinal, token)) = resolver::reference_handle_parts(handle) {
        let owner = *view.references().get(ordinal)?;
        let image = images
            .images
            .iter()
            .position(|a| core::ptr::eq(*a, owner))?;
        return Definition {
            image,
            token: Token(token),
        }
        .handle();
    }
    resolver::rebased_handle(handle, u8::try_from(image - 1).ok()?)
}

pub(super) fn inputs<'a>(
    resolver: &MetadataResolver<'a>,
    images: &Images<'a>,
    records: &mut Records,
    elements: &mut BTreeSet<TypeHandle>,
) -> Option<()> {
    for (image, &source) in images.images.iter().enumerate() {
        if image == images.core {
            continue;
        }
        let library = (image != 0).then(|| resolver.library_view(source));
        let view = library.as_ref().unwrap_or(resolver);
        for row in 1..=source.tables().row_count(table::METHOD_DEF) {
            let Some(body) = source.method(row)?.body() else {
                continue;
            };
            for inst in body.code.iter() {
                let Operand::Token(token) = inst.operand else {
                    continue;
                };
                if inst.opcode != Opcode::Ldtoken {
                    continue;
                }
                if let Some(def) = images.resolve(image, token) {
                    elements.insert(def.handle()?);
                } else if let Some(array) = view.runtime_array_type(&inst.operand) {
                    let mut layer = Some(array.as_ref());
                    while let Some((rank, layout)) = layer {
                        let inner = leaf(images, view, image, layout.element?)?;
                        records.array(layout.handle, *rank, inner, Some(layout))?;
                        elements.insert(inner);
                        elements.insert(layout.handle);
                        layer = layout.component.as_deref();
                    }
                } else if let Some(handle) = view.runtime_type_handle(&inst.operand) {
                    elements.insert(leaf(images, view, image, handle)?);
                }
            }
        }
    }
    Some(())
}

/// Openness follows the element through every layer, including layers
/// first built at run time. String storage also carries an array mark.
pub(super) fn innermost(mb: &mut MirBuilder, descriptor: ValueId, trap: usize) -> ValueId {
    let check = mb.block();
    let element = mb.block();
    let done = mb.block();
    mb.jump(check, vec![descriptor]);
    let current = mb.enter(check, &[MirType::I32])[0];
    let ty = mb.emit(
        MirType::ObjectRef,
        Inst::TypeObject {
            descriptor: current,
        },
    );
    let kind = mb.emit(
        MirType::I32,
        Inst::FieldLoad {
            base: ty,
            offset: resolver::TYPE_KIND_OFFSET,
        },
    );
    let array = integer(mb, u32::from(resolver::ARRAY_TYPE_KIND));
    let nested = compare(mb, CmpOp::Eq, kind, array);
    mb.branch(nested, element, done);
    mb.at(element);
    let delta = word(mb, current, 16);
    require(mb, delta, trap);
    let inner = binary(mb, BinOp::Add, current, delta);
    mb.jump(check, vec![inner]);
    mb.at(done);
    current
}

// An array descriptor, an empty interface table, no name, the RuntimeType
// header and its two payload words. These are metadata only. They are never
// passed to the allocator. Bound the RAM cost separately from flash.
const TYPE: u32 = resolver::ARRAY_ITABLE_OFFSET + 12;
pub(super) const STRIDE: u32 = TYPE + 8;
const BYTES: u32 = STRIDE * 32;

/// A helper or a loop may build more types than the number of call sites.
/// Keep their addresses stable for the lifetime of the linked program.
fn intern(
    mb: &mut MirBuilder,
    offset: u32,
    class: TypeHandle,
    base: TypeHandle,
    element: ValueId,
    exhausted: usize,
    shared: Option<RuntimeTypes>,
) {
    let first = static_address(mb, offset);
    let end = plus(
        mb,
        first,
        shared.map_or(BYTES, |_| constructed::BYTES - STRIDE + 1),
    );
    let check = mb.block();
    let add = mb.block();
    let compare_element = mb.block();
    let found = mb.block();
    let advance = mb.block();
    mb.jump(check, vec![first]);
    let current = mb.enter(check, &[MirType::I32])[0];
    let fits = compare(mb, CmpOp::UnsignedLt, current, end);
    require(mb, fits, exhausted);
    let occupied = word(mb, current, 0);
    if shared.is_some() {
        let other = mb.block();
        mb.branch(occupied, compare_element, other);
        mb.at(other);
        constructed::skip_or_add(mb, current, check, add);
    } else {
        mb.branch(occupied, compare_element, add);
    }
    mb.at(compare_element);
    let delta = word(mb, current, 16);
    let previous = binary(mb, BinOp::Add, current, delta);
    let same = compare(mb, CmpOp::Eq, previous, element);
    mb.branch(same, found, advance);
    mb.at(advance);
    let next = plus(mb, current, STRIDE);
    mb.jump(check, vec![next]);

    mb.at(add);
    let parent = mb.emit(MirType::I32, Inst::TypeDescAddr { handle: base });
    let parent_link = binary(mb, BinOp::Sub, parent, current);
    let element_link = binary(mb, BinOp::Sub, element, current);
    store(mb, current, 12, parent_link);
    store(mb, current, 16, element_link);
    let kind = integer(mb, resolver::ELEMENT_KIND_OPAQUE);
    store(mb, current, 4, kind);
    type_header(mb, current, TYPE, class, resolver::ARRAY_TYPE_KIND);
    let mark = integer(mb, resolver::ARRAY_DESC_MARK | 1);
    store(mb, current, 0, mark);
    mb.jump(found, vec![]);

    mb.at(found);
    let result = mb.emit(
        MirType::ObjectRef,
        Inst::TypeObject {
            descriptor: current,
        },
    );
    mb.ret(result);
}

/// Check the Type before reading a relative element link. String storage
/// also carries the rank-one array mark.
pub(super) fn vector_element(
    mb: &mut MirBuilder,
    receiver: ValueId,
    descriptor: ValueId,
    other: usize,
) -> ValueId {
    let kind = mb.emit(
        MirType::I32,
        Inst::FieldLoad {
            base: receiver,
            offset: resolver::TYPE_KIND_OFFSET,
        },
    );
    let array = integer(mb, u32::from(resolver::ARRAY_TYPE_KIND));
    let matches = compare(mb, CmpOp::Eq, kind, array);
    require(mb, matches, other);
    let mark = word(mb, descriptor, 0);
    let vector = integer(mb, resolver::ARRAY_DESC_MARK | 1);
    let matches = compare(mb, CmpOp::Eq, mark, vector);
    require(mb, matches, other);
    let delta = word(mb, descriptor, 16);
    require(mb, delta, other);
    let descriptor = binary(mb, BinOp::Add, descriptor, delta);
    mb.emit(MirType::ObjectRef, Inst::TypeObject { descriptor })
}

/// MakeArrayType must use the same descriptor as a literal or signature.
pub(super) fn vectors(
    resolver: &MetadataResolver<'_>,
    records: &mut Records,
    mut elements: BTreeSet<TypeHandle>,
) -> Option<BTreeMap<TypeHandle, TypeHandle>> {
    elements.extend(
        records
            .arrays
            .values()
            .filter(|a| a.rank == 1)
            .map(|a| a.element),
    );
    let mut vectors = BTreeMap::new();
    for element in elements {
        let vector = resolver.reflected_array_handle(element, 1)?;
        records.array(vector, 1, element, None)?;
        vectors.insert(element, vector);
    }
    Some(vectors)
}

pub(super) fn constructor<'a>(
    resolver: &MetadataResolver<'a>,
    images: &Images<'a>,
    class: TypeHandle,
    vectors: &BTreeMap<TypeHandle, TypeHandle>,
    readers: &mut Readers,
    shared: Option<RuntimeTypes>,
) -> Option<Function> {
    let (mut mb, args) = MirBuilder::new(&[MirType::ObjectRef]);
    let trap = mb.block();
    let exhausted = mb.block();
    let actual = subject(&mut mb, args[0], class, trap);
    for (&element, &vector) in vectors {
        let found = mb.block();
        let next = mb.block();
        any_of(&mut mb, actual, &BTreeSet::from([element]), found, next);
        mb.at(found);
        let result = type_object(&mut mb, vector);
        mb.ret(result);
        mb.at(next);
    }
    let offset = match shared {
        Some(pool) => pool.offset,
        None => readers.storage(resolver, BYTES)?,
    };
    let base = images.system("Array")?.handle()?;
    intern(&mut mb, offset, class, base, actual, exhausted, shared);
    Some(finish(mb, exhausted))
}
