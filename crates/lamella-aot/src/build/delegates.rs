//! Delegate equality, hashing and invocation list access over the native object layout.

use super::{BinOp, CmpOp, Function, Inst, MirBuilder, MirType, ValueId};
use crate::cil::{
    DELEGATE_INVOCATION_LIST_OFFSET, DELEGATE_METHODPTR_OFFSET, DELEGATE_SIZE,
    DELEGATE_TARGET_OFFSET,
};
use MirType::{I32, ObjectRef};
use alloc::vec;

impl MirBuilder {
    fn int32(&mut self, value: i32) -> ValueId {
        self.emit(
            I32,
            Inst::ConstInt {
                ty: I32,
                value: i64::from(value),
            },
        )
    }

    fn is_null(&mut self, reference: ValueId) -> ValueId {
        let null = self.emit(
            ObjectRef,
            Inst::ConstInt {
                ty: ObjectRef,
                value: 0,
            },
        );
        self.equal(reference, null)
    }

    fn equal(&mut self, lhs: ValueId, rhs: ValueId) -> ValueId {
        self.emit(
            I32,
            Inst::Compare {
                op: CmpOp::Eq,
                lhs,
                rhs,
            },
        )
    }

    fn binary_i32(&mut self, op: BinOp, lhs: ValueId, rhs: ValueId) -> ValueId {
        self.emit(I32, Inst::Binary { op, lhs, rhs })
    }

    fn field(&mut self, base: ValueId, offset: u32, ty: MirType) -> ValueId {
        self.emit(ty, Inst::FieldLoad { base, offset })
    }

    fn entry(&mut self, array: ValueId, index: ValueId) -> ValueId {
        self.emit(
            ObjectRef,
            Inst::ArrayLoad {
                array,
                index,
                element_size: 4,
                signed: false,
            },
        )
    }

    fn equal_entries(&mut self, a: ValueId, b: ValueId) -> ValueId {
        let target_a = self.field(a, DELEGATE_TARGET_OFFSET, ObjectRef);
        let target_b = self.field(b, DELEGATE_TARGET_OFFSET, ObjectRef);
        let method_a = self.field(a, DELEGATE_METHODPTR_OFFSET, I32);
        let method_b = self.field(b, DELEGATE_METHODPTR_OFFSET, I32);
        let same_target = self.equal(target_a, target_b);
        let same_method = self.equal(method_a, method_b);
        self.binary_i32(BinOp::And, same_target, same_method)
    }
}

/// ECMA-335 1st ed IV.5.2, System.Delegate.Equals, compares the concrete type and then
/// each method and target in invocation order. A multicast list contains at least two entries.
pub(super) fn equality(negate: bool) -> Function {
    let (mut mb, args) = MirBuilder::new(&[ObjectRef, ObjectRef]);
    let (a, b) = (args[0], args[1]);
    let distinct = mb.block();
    let types = mb.block();
    let lists = mb.block();
    let same_shape = mb.block();
    let single = mb.block();
    let counts = mb.block();
    let start = mb.block();
    let head = mb.block();
    let next = mb.block();
    let yes = mb.block();
    let no = mb.block();

    let identical = mb.equal(a, b);
    mb.branch(identical, yes, distinct);

    mb.at(distinct);
    let a_null = mb.is_null(a);
    let b_null = mb.is_null(b);
    let either_null = mb.binary_i32(BinOp::Or, a_null, b_null);
    mb.branch(either_null, no, types);

    mb.at(types);
    let type_a = mb.emit(I32, Inst::LoadTypeDesc { object: a });
    let type_b = mb.emit(I32, Inst::LoadTypeDesc { object: b });
    let same_type = mb.equal(type_a, type_b);
    mb.branch(same_type, lists, no);

    mb.at(lists);
    let list_a = mb.field(a, DELEGATE_INVOCATION_LIST_OFFSET, ObjectRef);
    let list_b = mb.field(b, DELEGATE_INVOCATION_LIST_OFFSET, ObjectRef);
    let single_a = mb.is_null(list_a);
    let single_b = mb.is_null(list_b);
    let same_kind = mb.equal(single_a, single_b);
    mb.branch(same_kind, same_shape, no);
    mb.at(same_shape);
    mb.branch(single_a, single, counts);

    mb.at(single);
    let matches = mb.equal_entries(a, b);
    mb.branch(matches, yes, no);

    mb.at(counts);
    let length = mb.field(list_a, 0, I32);
    let length_b = mb.field(list_b, 0, I32);
    let same_length = mb.equal(length, length_b);
    mb.branch(same_length, start, no);
    mb.at(start);
    let zero = mb.int32(0);
    mb.jump(head, vec![zero]);
    let index = mb.enter(head, &[I32])[0];
    let entry_a = mb.entry(list_a, index);
    let entry_b = mb.entry(list_b, index);
    let matches = mb.equal_entries(entry_a, entry_b);
    mb.branch(matches, next, no);
    mb.at(next);
    let one = mb.int32(1);
    let following = mb.binary_i32(BinOp::Add, index, one);
    let done = mb.equal(following, length);
    let more = mb.block();
    mb.branch(done, yes, more);
    mb.at(more);
    mb.jump(head, vec![following]);

    mb.at(yes);
    let result = mb.int32(i32::from(!negate));
    mb.ret(result);
    mb.at(no);
    let result = mb.int32(i32::from(negate));
    mb.ret(result);
    mb.finish(Some(I32))
}

/// Equal lists have the same method addresses in the same order. Using only those
/// addresses keeps the hash stable when a receiver moves.
pub(super) fn hash_code() -> Function {
    let (mut mb, args) = MirBuilder::new(&[ObjectRef]);
    let receiver = args[0];
    let single = mb.block();
    let start = mb.block();
    let head = mb.block();
    let more = mb.block();
    let done = mb.block();
    let list = mb.field(receiver, DELEGATE_INVOCATION_LIST_OFFSET, ObjectRef);
    let is_single = mb.is_null(list);
    mb.branch(is_single, single, start);
    mb.at(single);
    let method = mb.field(receiver, DELEGATE_METHODPTR_OFFSET, I32);
    mb.ret(method);

    mb.at(start);
    let length = mb.field(list, 0, I32);
    let zero = mb.int32(0);
    mb.jump(head, vec![zero, zero]);
    let state = mb.enter(head, &[I32, I32]);
    let (index, hash) = (state[0], state[1]);
    let entry = mb.entry(list, index);
    let method = mb.field(entry, DELEGATE_METHODPTR_OFFSET, I32);
    let factor = mb.int32(33);
    let scaled = mb.binary_i32(BinOp::Mul, hash, factor);
    let result = mb.binary_i32(BinOp::Add, scaled, method);
    let one = mb.int32(1);
    let following = mb.binary_i32(BinOp::Add, index, one);
    let at_end = mb.equal(following, length);
    mb.branch(at_end, done, more);
    mb.at(more);
    mb.jump(head, vec![following, result]);
    mb.at(done);
    mb.ret(result);
    mb.finish(Some(I32))
}

/// The clone has the receiver's concrete type and shares its immutable invocation list
/// (ECMA-335 6th ed IV.5.3, `Delegate.Clone`).
pub(super) fn clone_delegate() -> Function {
    let (mut mb, args) = MirBuilder::new(&[ObjectRef]);
    let source = args[0];
    let clone = mb.emit(
        ObjectRef,
        Inst::AllocLike {
            proto: source,
            payload_size: DELEGATE_SIZE,
        },
    );
    let src = mb.emit(
        MirType::ManagedPtr,
        Inst::FieldAddr {
            base: source,
            offset: 0,
        },
    );
    let dst = mb.emit(
        MirType::ManagedPtr,
        Inst::FieldAddr {
            base: clone,
            offset: 0,
        },
    );
    let size = mb.int32(DELEGATE_SIZE as i32);
    mb.side(Inst::CopyBlock { dst, src, size });
    mb.ret(clone);
    mb.finish(Some(ObjectRef))
}

/// C# 1 through 4 delegate construction from a compatible delegate value. The
/// compiler passes a prototype of the requested type bound to source.Invoke.
/// Transfer the binding of each entry, including a null target's thunk, so
/// equality, removal and GetInvocationList see the same entries as a list
/// constructed directly with the destination type.
pub(super) fn copy_entries() -> Function {
    let (mut mb, args) = MirBuilder::new(&[ObjectRef]);
    let prototype = args[0];
    let source = mb.field(prototype, DELEGATE_TARGET_OFFSET, ObjectRef);
    let list = mb.field(source, DELEGATE_INVOCATION_LIST_OFFSET, ObjectRef);
    let single = mb.block();
    let multiple = mb.block();
    let head = mb.block();
    let more = mb.block();
    let done = mb.block();
    let is_single = mb.is_null(list);
    mb.branch(is_single, single, multiple);

    mb.at(single);
    let result = copy_entry(&mut mb, prototype, source);
    mb.ret(result);

    mb.at(multiple);
    let length = mb.field(list, 0, I32);
    let array = mb.emit(ObjectRef, Inst::AllocArray {
        handle: lamella_ir::synthetic_array_handle(super::ELEMENT_KIND_REFERENCE),
        element: None,
        length,
        element_size: 4,
        element_kind: super::ELEMENT_KIND_REFERENCE,
        element_cast_class: crate::resolver::ARRAY_CAST_CLASS_NONE,
    });
    let zero = mb.int32(0);
    mb.jump(head, vec![zero]);
    let index = mb.enter(head, &[I32])[0];
    let entry = mb.entry(list, index);
    let value = copy_entry(&mut mb, prototype, entry);
    mb.side(Inst::ArrayStore { array, index, value, element_size: 4 });
    let one = mb.int32(1);
    let next = mb.binary_i32(BinOp::Add, index, one);
    let end = mb.equal(next, length);
    mb.branch(end, done, more);
    mb.at(more);
    mb.jump(head, vec![next]);

    mb.at(done);
    let result = mb.emit(ObjectRef, Inst::AllocLike { proto: prototype, payload_size: DELEGATE_SIZE });
    mb.side(Inst::FieldStore { base: result, offset: DELEGATE_INVOCATION_LIST_OFFSET, value: array });
    mb.ret(result);
    mb.finish(Some(ObjectRef))
}

fn copy_entry(mb: &mut MirBuilder, proto: ValueId, entry: ValueId) -> ValueId {
    // Keep the whole entry live across allocation. Read its fields afterwards.
    let result = mb.emit(ObjectRef, Inst::AllocLike { proto, payload_size: DELEGATE_SIZE });
    for (offset, ty) in [(DELEGATE_TARGET_OFFSET, ObjectRef), (DELEGATE_METHODPTR_OFFSET, I32)] {
        let value = mb.field(entry, offset, ty);
        mb.side(Inst::FieldStore { base: result, offset, value });
    }
    result
}
