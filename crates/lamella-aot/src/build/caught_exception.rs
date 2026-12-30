//! Native catch handlers share the program's exception factory. An explicit
//! throw supplies the object itself. An instruction can supply just a tag
//! until a handler needs the object.

use super::*;
use crate::cil::{CallResolver, ImplicitFault};
use crate::stackmaps::AssemblyStatics;

mod initializer;
mod filters;

fn word(mb: &mut MirBuilder, n: u32) -> ValueId {
    mb.emit(MirType::I32, Inst::ConstInt { ty: MirType::I32, value: i64::from(n) })
}

fn matches_tag(mb: &mut MirBuilder, tag: ValueId, expected: u32) -> ValueId {
    let rhs = word(mb, expected);
    mb.emit(MirType::I32, Inst::Compare { op: CmpOp::Eq, lhs: tag, rhs })
}

fn literal(mb: &mut MirBuilder, text: &str) -> ValueId {
    mb.emit(MirType::ObjectRef, Inst::StringLiteral { utf16: text.encode_utf16().collect() })
}

fn region(
    statics: &mut AssemblyStatics,
    name: &str,
    region_bytes: u32,
    roots: Vec<u16>,
) -> Result<StaticOwner, BuildError> {
    let place = u16::try_from(statics.constructed.len()).map_err(|_| BuildError::LowerCil {
        rid: 0,
        method: name.into(),
        error: cil::CilError::BadOperand,
    })?;
    statics.constructed.push(crate::stackmaps::ConstructedRegion {
        name: name.into(), declared_in: 0, region_bytes, roots,
    });
    Ok(StaticOwner::Constructed(place))
}

pub(super) fn requests_helpers(inst: &Inst) -> bool {
    matches!(inst, Inst::PInvoke { import, .. }
        if matches!(&**import, FAILED_INITIALIZER | cil::CAUGHT_EXCEPTION | cil::filters::SEARCH | cil::filters::STATE))
}

#[cfg(feature = "riscv32")]
pub(super) fn local_wrapper(resolver: &MetadataResolver<'_>) -> Option<u32> {
    let (rid, _, _) = initializer::wrapper_constructor(resolver.assembly())?;
    let layout = resolver.fault_layout("System", "TypeInitializationException")?;
    crate::resolver::reference_handle_parts(layout.handle).is_none().then_some(rid)
}

/// Only the program defines these functions. Their regions follow the
/// same link rule as a constructed type's static fields. A link that
/// drops the factory also drops the space for both memory exceptions.
pub(super) fn append(
    resolver: &MetadataResolver<'_>,
    statics: &mut AssemblyStatics,
    funcs: &mut Vec<Function>,
    names: &mut Vec<alloc::string::String>,
) -> Result<(), BuildError> {
    // A library can call either helper. With no referenced assemblies,
    // all callers are visible here. Omit unused helpers so they do not
    // add a reference to the allocator or storage for the list head.
    if resolver.references().is_empty()
        && !funcs.iter().flat_map(|f| &f.blocks).flat_map(|b| &b.insts)
            .any(|(_, inst)| requests_helpers(inst))
    {
        return Ok(());
    }
    let root = crate::stackmaps::STACKMAP_KIND_OBJECT_REF << 14;
    let head = region(statics, "__lamella_initializer_failures", 4, vec![root])?;
    funcs.push(initializer::unfinished(head));
    names.push(FAILED_INITIALIZER.into());
    let index = funcs.len() as u32;
    funcs.push(factory(resolver, statics, head, index)?);
    names.push(cil::CAUGHT_EXCEPTION.into());
    // The program owns the chain, including entries published by libraries.
    // Only a retained method with exception handlers can keep these helpers.
    let filtered = resolver.has_exception_filters();
    if filtered || !resolver.references().is_empty() {
        filters::append(statics, funcs, names, filtered)?;
    }
    let (mut mb, _) = MirBuilder::new(&[MirType::ManagedPtr]);
    mb.ret_void();
    funcs.push(mb.finish(None));
    names.push(RUNNING_INITIALIZER.into());
    Ok(())
}

fn allocate(mb: &mut MirBuilder, ty: cil::ReferenceLayout, exhausted: usize) -> ValueId {
    let instance = mb.emit(MirType::ObjectRef, Inst::Alloc {
        handle: ty.handle,
        payload_size: ty.size,
        ref_offsets: ty.reference_offsets.into_boxed_slice(),
    });
    let success = mb.block();
    mb.blocks[mb.cur].terminator = Some(Terminator::Allocation {
        object: instance,
        success: BlockId(success as u32),
        exhausted: BlockId(exhausted as u32),
    });
    mb.at(success);
    instance
}

/// The caller has already selected a handler and cleared the pending tag.
/// The third argument says whether the handler also catches OutOfMemoryException.
/// Only a handler that cannot take the replacement can get a null result.
fn factory(
    resolver: &MetadataResolver<'_>,
    statics: &mut AssemblyStatics,
    head: StaticOwner,
    index: u32,
) -> Result<Function, BuildError> {
    let object = MirType::ObjectRef;
    let (mut mb, args) = MirBuilder::new(&[MirType::I32, object, MirType::I32]);
    let tag = args[0];
    let supplied = mb.block();
    let implicit = mb.block();
    let exhausted = mb.block();
    mb.branch(args[1], supplied, implicit);
    mb.at(supplied);
    initializer::supplied(&mut mb, resolver, &args, head, index, exhausted);

    mb.at(implicit);
    let message = resolver.exception_message_offset();
    let layout = |fault: ImplicitFault| {
        let offset = message?;
        let ty = resolver.fault_layout(fault.namespace, fault.name)?;
        ty.reference_offsets.contains(&offset).then_some((ty, offset))
    };
    let Some((oom, offset)) = layout(ImplicitFault::HEAP) else {
        mb.unreachable();
        mb.at(exhausted);
        mb.unreachable();
        return Ok(mb.finish(Some(object)));
    };
    let stride = 4 + oom.size;
    // Both objects live outside the heap. A program can store a heap
    // reference in either one, so trace the fields after each descriptor.
    let mut roots = Vec::new();
    for header in [0, stride] {
        for &field in &oom.reference_offsets {
            let at = header + 4 + field;
            if at >= crate::stackmaps::STATICS_RECORD_REACH {
                return Err(BuildError::StaticReferenceUnrecorded { at });
            }
            roots.push((at / 4) as u16 | (crate::stackmaps::STACKMAP_KIND_OBJECT_REF << 14));
        }
    }
    let owner = region(statics, "__lamella_memory_exceptions", 2 * stride, roots)?;
    let dimension = mb.block();
    for &fault in ImplicitFault::ALL {
        let Some((ty, _)) = layout(fault) else { continue };
        let same = matches_tag(&mut mb, tag, fault.tag());
        let make = mb.block();
        let next = mb.block();
        mb.branch(same, make, next);
        mb.at(make);
        let fallback = if fault.tag() == cil::ARRAY_DIMENSION_TAG { dimension } else { exhausted };
        let instance = allocate(&mut mb, ty, fallback);
        let value = literal(&mut mb, fault.message);
        mb.side(Inst::FieldStore { base: instance, offset, value });
        mb.ret(instance);
        mb.at(next);
    }
    // Neither an unknown tag nor a missing descriptor can stand for a base class.
    mb.unreachable();

    mb.at(exhausted);
    // Any instruction may run out of memory for an implementation-specific
    // reason (ECMA-335 1st ed III.1, Scope). If the exception itself cannot
    // be allocated, raise the preallocated OutOfMemoryException. Its header
    // and fields occupy static storage and its message lives in the image.
    let reserve = |mb: &mut MirBuilder, header: u32, fault: ImplicitFault| {
        let payload = header + 4;
        let descriptor = mb.emit(MirType::I32, Inst::TypeDescAddr { handle: oom.handle });
        mb.side(Inst::StaticStore { owner, offset: header, value: descriptor });
        let message = literal(mb, fault.message);
        mb.side(Inst::StaticStore { owner, offset: payload + offset, value: message });
        let address = mb.emit(MirType::ManagedPtr, Inst::StaticAddr { owner, offset: payload });
        mb.emit(object, Inst::Convert { kind: ConvKind::IntToRef, value: address })
    };
    let heap = reserve(&mut mb, 0, ImplicitFault::HEAP);
    let caught = mb.block();
    let replacement = mb.block();
    mb.branch(args[2], caught, replacement);
    mb.at(caught);
    // A nested factory or the wrapper constructor can leave the allocation
    // failure in flight. This handler has accepted the replacement.
    let clear = word(&mut mb, 0);
    mb.store_own_static(cil::G_EXCEPTION_TAG_OFFSET, clear);
    mb.ret(heap);
    mb.at(replacement);
    let fault = word(&mut mb, ImplicitFault::HEAP.tag());
    mb.publish_exception(fault, Some(heap));
    let null = mb.emit(object, cil::zero_inst(object));
    mb.ret(null);

    // The handler already matched OutOfMemoryException. Its message must
    // remain intact even if the handler keeps both reserved objects.
    mb.at(dimension);
    let oversized = reserve(&mut mb, stride, ImplicitFault::DIMENSION);
    mb.ret(oversized);
    Ok(mb.finish(Some(object)))
}
