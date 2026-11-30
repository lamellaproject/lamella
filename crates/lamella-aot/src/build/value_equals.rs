//! Field equality for boxed value types.

use super::*;
use crate::resolver::{EqualityField, TypeMeta, VtableEntry};
use alloc::collections::BTreeMap;
use alloc::string::String;

// A direct call to ValueType.Equals must compare fields even when the receiver overrides Equals,
// since `call` invokes the method it names (ECMA-335 6th ed III.3.19).
// This entry selects the field comparison by exact type. Interface keys use one of the upper bits.
const FIELDS_EQUAL: u32 = 0x3fff_fffe;

pub(super) fn dispatch() -> Function {
    let (mut mb, args) = MirBuilder::new(&[MirType::ObjectRef, MirType::ObjectRef]);
    let compare_types = mb.block();
    let compare_fields = mb.block();
    let different = mb.block();
    mb.branch(args[1], compare_types, different);
    mb.at(compare_types);
    let left = mb.emit(MirType::I32, Inst::LoadTypeDesc { object: args[0] });
    let right = mb.emit(MirType::I32, Inst::LoadTypeDesc { object: args[1] });
    let same = mb.emit(
        MirType::I32,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: left,
            rhs: right,
        },
    );
    mb.branch(same, compare_fields, different);
    mb.at(compare_fields);
    let result = mb.emit(
        MirType::I32,
        Inst::CallInterface {
            tag: FIELDS_EQUAL,
            args,
            returns_value: true,
        },
    );
    mb.ret(result);
    mb.at(different);
    let no = mb.emit(MirType::I32, cil::zero_inst(MirType::I32));
    mb.ret(no);
    mb.finish(Some(MirType::I32))
}

fn symbol(prefix: &str, handle: TypeHandle) -> String {
    alloc::format!("{prefix}__lamella_value_equals_{:08x}", handle.0)
}

pub(super) fn append(
    resolver: &MetadataResolver,
    funcs: &mut Vec<Function>,
    descriptors: &mut [TypeMeta],
    prefix: &str,
) -> Vec<String> {
    let mut names = Vec::new();
    let Some(slot) = resolver.object_equals_slot() else {
        return names;
    };
    let indices: BTreeMap<_, _> = descriptors
        .iter()
        .enumerate()
        .map(|(i, meta)| (meta.handle, i))
        .collect();
    for ty in resolver.equality_types() {
        let Some(&index) = indices.get(&ty.handle) else {
            continue;
        };
        let fields = ty.fields.as_deref().filter(|fields| {
            fields
                .iter()
                .filter_map(|(_, field)| field.box_handle())
                .all(|handle| {
                    indices.contains_key(&handle)
                        || crate::resolver::reference_handle_parts(handle).is_some()
                })
        });
        descriptors[index]
            .itable
            .push((FIELDS_EQUAL, VtableEntry::Func(funcs.len() as u32)));
        funcs.push(field_body(fields, slot));
        names.push(symbol(prefix, ty.handle));
    }
    names
}

#[cfg(any(feature = "arm32", feature = "riscv32"))]
pub(super) fn point_references(
    resolver: &MetadataResolver,
    images: &[&[u8]],
    descriptors: &mut [TypeMeta],
) {
    let mut owners = BTreeMap::new();
    for meta in descriptors {
        let Some((ordinal, token)) = crate::resolver::reference_handle_parts(meta.handle) else {
            continue;
        };
        let Some(owner) = resolver.references().get(ordinal) else {
            continue;
        };
        let Some(def) = owner.type_def(Token(token).row()) else {
            continue;
        };
        if !def.is_value_type() {
            continue;
        }
        let Some(image) = images.get(ordinal) else {
            continue;
        };
        let (prefix, generic_defs) = owners
            .entry(ordinal)
            .or_insert_with(|| (library_prefix(image), owner.type_parameter_names()));
        if !generic_defs.contains_key(&def.token().row()) {
            let name = symbol(prefix, TypeHandle(def.token().0));
            meta.itable.push((FIELDS_EQUAL, VtableEntry::Extern(name)));
        }
    }
}

fn field_body(fields: Option<&[(u32, EqualityField)]>, slot: (TypeHandle, u32)) -> Function {
    let (mut mb, args) = MirBuilder::new(&[MirType::ObjectRef, MirType::ObjectRef]);
    let Some(fields) = fields else {
        mb.unreachable();
        return mb.finish(Some(MirType::I32));
    };
    let different = mb.block();
    for (offset, field) in fields {
        let next = mb.block();
        if let EqualityField::Scalar(ty, width) = *field {
            let left = load_scalar(&mut mb, args[0], *offset, ty, width);
            let right = load_scalar(&mut mb, args[1], *offset, ty, width);
            let mut equal = mb.emit(
                MirType::I32,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: left,
                    rhs: right,
                },
            );
            if matches!(ty, MirType::F32 | MirType::F64) {
                // Floating-point Equals treats two NaNs as equal, including distinct NaN payloads
                // (ECMA-335 6th ed IV.5.7, System.Single.Equals and System.Double.Equals).
                let a_nan = mb.emit(
                    MirType::I32,
                    Inst::Compare {
                        op: CmpOp::Ne,
                        lhs: left,
                        rhs: left,
                    },
                );
                let b_nan = mb.emit(
                    MirType::I32,
                    Inst::Compare {
                        op: CmpOp::Ne,
                        lhs: right,
                        rhs: right,
                    },
                );
                let both_nan = mb.emit(
                    MirType::I32,
                    Inst::Binary {
                        op: BinOp::And,
                        lhs: a_nan,
                        rhs: b_nan,
                    },
                );
                equal = mb.emit(
                    MirType::I32,
                    Inst::Binary {
                        op: BinOp::Or,
                        lhs: equal,
                        rhs: both_nan,
                    },
                );
            }
            mb.branch(equal, next, different);
        } else {
            let left = field_object(&mut mb, args[0], *offset, field);
            let right = field_object(&mut mb, args[1], *offset, field);
            if !matches!(field, EqualityField::Boxed(_)) {
                let call = mb.block();
                let null = mb.block();
                mb.branch(left, call, null);
                mb.at(null);
                mb.branch(right, different, next);
                mb.at(call);
            }
            let equal = mb.call_preserving_exception(
                Inst::CallVirtual {
                    declaring_type: Some(slot.0),
                    slot: slot.1,
                    args: vec![left, right],
                    returns_value: true,
                },
                different,
            );
            mb.branch(equal, next, different);
        }
        mb.at(next);
    }
    let yes = mb.emit(
        MirType::I32,
        Inst::ConstInt {
            ty: MirType::I32,
            value: 1,
        },
    );
    mb.ret(yes);
    mb.at(different);
    let no = mb.emit(MirType::I32, cil::zero_inst(MirType::I32));
    mb.ret(no);
    mb.finish(Some(MirType::I32))
}

fn load_scalar(mb: &mut MirBuilder, base: ValueId, offset: u32, ty: MirType, width: u8) -> ValueId {
    if width < 4 {
        mb.emit(
            ty,
            Inst::FieldLoadNarrow {
                base,
                offset,
                size: width,
                signed: false,
            },
        )
    } else {
        mb.emit(ty, Inst::FieldLoad { base, offset })
    }
}

fn field_object(mb: &mut MirBuilder, base: ValueId, offset: u32, field: &EqualityField) -> ValueId {
    let obj = MirType::ObjectRef;
    match field {
        EqualityField::Reference => mb.emit(obj, Inst::FieldLoad { base, offset }),
        EqualityField::Boxed(layout) => box_field(mb, base, offset, layout),
        EqualityField::Nullable { flag, value, boxed } => {
            let present = load_scalar(mb, base, offset + flag, MirType::I32, 1);
            let some = mb.block();
            let none = mb.block();
            let done = mb.block();
            mb.branch(present, some, none);
            mb.at(some);
            let copy = box_field(mb, base, offset + value, boxed);
            mb.jump(done, vec![copy]);
            mb.at(none);
            let null = mb.emit(obj, cil::zero_inst(obj));
            mb.jump(done, vec![null]);
            mb.enter(done, &[obj])[0]
        }
        EqualityField::Scalar(..) => unreachable!(),
    }
}

fn box_field(
    mb: &mut MirBuilder,
    base: ValueId,
    offset: u32,
    layout: &cil::ReferenceLayout,
) -> ValueId {
    let copy = mb.emit(
        MirType::ObjectRef,
        Inst::Alloc {
            handle: layout.handle,
            payload_size: layout.size,
            ref_offsets: layout.reference_offsets.clone().into_boxed_slice(),
        },
    );
    if layout.size != 0 {
        // Allocation can move the containing object. Take the field's address after the safepoint.
        let src = mb.emit(MirType::ManagedPtr, Inst::FieldAddr { base, offset });
        let dst = mb.emit(
            MirType::I32,
            Inst::Convert {
                value: copy,
                kind: ConvKind::RefToInt,
            },
        );
        let size = mb.emit(
            MirType::I32,
            Inst::ConstInt {
                ty: MirType::I32,
                value: i64::from(layout.size),
            },
        );
        mb.side(Inst::CopyBlock { dst, src, size });
    }
    copy
}
