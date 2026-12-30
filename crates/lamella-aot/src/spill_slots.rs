//! Assign stack slots to values on ARM and RISC-V. A stack map describes
//! a slot for the life of the frame, so only compatible values can share it.

use alloc::vec::Vec;
use lamella_ir::{Function, Inst, MirType, ValueId};

/// Where the fully-spilled path lays a function's values.
pub(crate) struct SlotLayout {
    /// Each value's frame-slot byte offset.
    pub(crate) offsets: Vec<u16>,
    /// The bytes the slots take.
    pub(crate) used: u16,
    /// Where values take turns in slots, when each value holds its slot; `None` without sharing.
    #[cfg_attr(not(feature = "arm32"), allow(dead_code))]
    pub(crate) held: Option<SlotsHeld>,
}

/// When each value that takes turns in a slot holds it: over its span, from the point that makes it to
/// the last point that reads it ([`crate::regalloc::slot_spans`]). Another value can be in the slot
/// before that span or after it, never during it.
#[cfg_attr(not(feature = "arm32"), allow(dead_code))]
#[derive(Clone)]
pub(crate) struct SlotsHeld {
    /// Per value, its span, or `None` for a value that keeps a slot of its own for the whole function.
    pub(crate) spans: Vec<Option<crate::regalloc::Interval>>,
    /// Per block, its entry point and its terminator's point, in the numbering of `spans`.
    pub(crate) blocks: Vec<(u32, u32)>,
}

/// Each value's frame-slot byte offset on the fully-spilled path, plus the total slot bytes, and
/// when each value holds its slot. Each backend passes the space it needs below the slots
/// and uses the same offsets for its instructions and its collector records.
///
/// **With `share`, values take turns in slots.** Two values whose spans do not meet
/// ([`crate::regalloc::slot_spans`]) take one slot when they are of one size and the collector
/// reads them alike ([`crate::stackmaps::slot_roots`]), so a slot that holds a reference holds
/// only references, of one kind, and the method's record stays right for every value in it. A
/// frame then holds what is live at once, not every value the method makes, which a `Main` of
/// many statements needs on a part with a few kilobytes of stack. Some values keep a slot of their
/// own for the whole method, as without `share`: a struct, whose bytes a pointer can reach after
/// its last use as a value; a member of a storage class that stays one slot; a reference turned
/// into a raw address, which may still be in use when the reference is not; and a value of no
/// bytes. Without `share`, which a Debug build asks for, every value keeps its own slot, so a
/// debugger finds each local where its location says, at every point of the method. With it, a
/// value's location holds only over its span ([`SlotLayout::held`]).
pub(crate) fn layout(func: &Function, share: bool, mut used: u16) -> SlotLayout {
    let mut offsets: Vec<u16> = Vec::with_capacity(func.value_types.len());
    let storage = crate::struct_storage::StorageClasses::of(func);
    // The placeholder result of a debug nop is never stored or read.
    let mut placeholder = alloc::vec![false; func.value_types.len()];
    for block in &func.blocks {
        for (result, inst) in &block.insts {
            if matches!(inst, Inst::Nop) {
                if let Some(flag) = placeholder.get_mut(result.index()) {
                    *flag = true;
                }
            }
        }
    }
    let entry_params: Vec<usize> = func
        .blocks
        .get(func.entry.index())
        .map(|block| block.params.iter().map(|param| param.index()).collect())
        .unwrap_or_default();
    let mut laid: Vec<Option<u16>> = alloc::vec![None; func.value_types.len()];
    let mut own = alloc::vec![!share; func.value_types.len()];
    if share {
        for (value, ty) in func.value_types.iter().enumerate() {
            own[value] = matches!(ty, MirType::ValueType { .. })
                || ty.stack_slot_bytes() == 0
                || placeholder[value]
                || storage.slot_owner(ValueId(value as u32)).is_some();
        }
        for block in &func.blocks {
            for (_, inst) in &block.insts {
                if let Inst::Convert { value, kind: lamella_ir::ConvKind::ToNativeInt | lamella_ir::ConvKind::RefToInt } = inst {
                    if let Some(flag) = own.get_mut(value.index()) {
                        *flag = true;
                    }
                }
            }
        }
    }
    type SlotKind = (u16, Vec<(u32, u16)>);
    let kind_of = |value: usize| -> SlotKind {
        let ty = func.value_types[value];
        (ty.stack_slot_bytes() as u16, crate::stackmaps::slot_roots(ty, false).collect())
    };
    let mut shared: Vec<(SlotKind, Vec<(u16, u32)>)> = Vec::new();
    let slot_spans = share.then(|| crate::regalloc::slot_spans(func));
    let spans: &[crate::regalloc::Interval] = slot_spans.as_ref().map_or(&[], |s| &s.values);
    let order = entry_params
        .iter()
        .copied()
        .chain((0..func.value_types.len()).filter(|value| !entry_params.contains(value)));
    for value in order {
        if laid[value].is_some() {
            continue;
        }
        let is_param = entry_params.contains(&value);
        if !own[value] && !is_param {
            continue;
        }
        let owner = storage
            .slot_owner(ValueId(value as u32))
            .map_or(value, |owner| owner.index());
        if let Some(offset) = laid[owner] {
            laid[value] = Some(offset);
            continue;
        }
        if placeholder[value] {
            laid[value] = Some(used);
            continue;
        }
        laid[owner] = Some(used);
        laid[value] = Some(used);
        if share && !own[value] {
            let kind = kind_of(value);
            let end = spans[value].end;
            match shared.iter_mut().find(|(k, _)| *k == kind) {
                Some((_, slots)) => slots.push((used, end)),
                None => shared.push((kind, alloc::vec![(used, end)])),
            }
        }
        used = used.saturating_add(func.value_types[owner].stack_slot_bytes().max(4) as u16);
    }
    if share {
        let mut waiting: Vec<usize> = (0..func.value_types.len()).filter(|&value| laid[value].is_none()).collect();
        waiting.sort_by_key(|&value| (spans[value].start, value));
        for value in waiting {
            let kind = kind_of(value);
            let span = spans[value];
            let slots = match shared.iter().position(|(k, _)| *k == kind) {
                Some(at) => &mut shared[at].1,
                None => {
                    shared.push((kind.clone(), Vec::new()));
                    &mut shared.last_mut().expect("just pushed").1
                }
            };
            let free = slots.iter_mut().filter(|(_, end)| *end < span.start).min_by_key(|(offset, _)| *offset);
            match free {
                Some(slot) => {
                    laid[value] = Some(slot.0);
                    slot.1 = span.end;
                }
                None => {
                    laid[value] = Some(used);
                    slots.push((used, span.end));
                    used = used.saturating_add(kind.0);
                }
            }
        }
    }
    offsets.extend(laid.into_iter().map(|offset| offset.unwrap_or(used)));
    let held = slot_spans.map(|slot_spans| SlotsHeld {
        spans: slot_spans
            .values
            .iter()
            .zip(&own)
            .map(|(&span, &own)| (!own).then_some(span))
            .collect(),
        blocks: slot_spans.blocks,
    });
    SlotLayout { offsets, used, held }
}
