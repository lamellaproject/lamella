//! Liveness analysis over the middle IR, the foundation for register allocation.

use alloc::vec;
use alloc::vec::Vec;

use lamella_ir::{BlockId, Function, Inst, MirType, Terminator, ValueId};

/// The values live on entry to and exit from each block, indexed by block number.
/// Sets are bitsets over value ids (one `bool` per value).
pub struct Liveness {
    live_in: Vec<Vec<bool>>,
    live_out: Vec<Vec<bool>>,
}

impl Liveness {
    /// Computes liveness for `func` by backward dataflow to a fixpoint.
    pub fn analyze(func: &Function) -> Liveness {
        let n = func.blocks.len();
        let m = func.value_types.len();

        let mut uses: Vec<Vec<bool>> = Vec::with_capacity(n);
        let mut defs: Vec<Vec<bool>> = Vec::with_capacity(n);
        for block in &func.blocks {
            let mut block_uses = bitset(m);
            let mut block_defs = bitset(m);
            for &param in &block.params {
                set(&mut block_defs, param);
            }
            for (result, inst) in &block.insts {
                each_inst_use(inst, |u| {
                    if !get(&block_defs, u) {
                        set(&mut block_uses, u);
                    }
                });
                set(&mut block_defs, *result);
            }
            each_terminator_use(&block.terminator, |u| {
                if !get(&block_defs, u) {
                    set(&mut block_uses, u);
                }
            });
            uses.push(block_uses);
            defs.push(block_defs);
        }

        let mut live_in: Vec<Vec<bool>> = (0..n).map(|_| bitset(m)).collect();
        let mut live_out: Vec<Vec<bool>> = (0..n).map(|_| bitset(m)).collect();

        let mut changed = true;
        while changed {
            changed = false;
            for b in (0..n).rev() {
                for succ in successors(&func.blocks[b].terminator) {
                    if let Some(in_s) = live_in.get(succ.index()) {
                        if union_into(&mut live_out[b], in_s) {
                            changed = true;
                        }
                    }
                }
                for i in 0..m {
                    let want = uses[b][i] || (live_out[b][i] && !defs[b][i]);
                    if want && !live_in[b][i] {
                        live_in[b][i] = true;
                        changed = true;
                    }
                }
            }
        }

        Liveness { live_in, live_out }
    }

    /// Whether any value is live across a call -- defined before a call and used
    /// after it. Such a value cannot survive in a caller-saved register, which the
    /// call clobbers, so the lowering keeps it on the stack instead.
    pub fn any_value_live_across_call(&self, func: &Function) -> bool {
        for (b, block) in func.blocks.iter().enumerate() {
            let mut live = self.live_out[b].clone();
            each_terminator_use(&block.terminator, |u| set(&mut live, u));
            for (result, inst) in block.insts.iter().rev() {
                if is_safepoint(inst)
                    && live
                        .iter()
                        .enumerate()
                        .any(|(v, &alive)| alive && v != result.index())
                {
                    return true;
                }
                live[result.index()] = false;
                each_inst_use(inst, |u| set(&mut live, u));
            }
        }
        false
    }

    /// Whether any REF-LIKE value (an `ObjectRef`/`ManagedPtr` root, or a tagged `PyValue`) is
    /// live across a safepoint -- defined before it and used after. The RISC-V register path's
    /// MEMORY-HOMING gate: its value pool is CALLEE-SAVED registers, so an ordinary value survives
    /// a call correctly there, but a reference doing so would sit where no METHOD_SLOTS stack-map
    /// record can describe it (records enumerate frame SLOTS only) -- invisible to a moving
    /// collector walking the frame mid-call. Such a function must take the all-spilled path.
    /// (ARM needs no ref-scoped variant: its register pool is caller-saved, so
    /// [`Self::any_value_live_across_call`] already forces the spilled path for ANY live-across
    /// value -- hence the riscv32 gate.)
    #[cfg(feature = "riscv32")]
    pub fn any_ref_live_across_safepoint(&self, func: &Function) -> bool {
        let is_ref = |v: usize| {
            func.value_types
                .get(v)
                .is_some_and(|ty| ty.is_gc_reference() || ty.is_tagged_value())
        };
        for (b, block) in func.blocks.iter().enumerate() {
            let mut live = self.live_out[b].clone();
            each_terminator_use(&block.terminator, |u| set(&mut live, u));
            for (result, inst) in block.insts.iter().rev() {
                if is_safepoint(inst)
                    && live
                        .iter()
                        .enumerate()
                        .any(|(v, &alive)| alive && v != result.index() && is_ref(v))
                {
                    return true;
                }
                live[result.index()] = false;
                each_inst_use(inst, |u| set(&mut live, u));
            }
        }
        false
    }

    /// Whether `value` is live on entry to block `block`.
    pub fn live_in(&self, block: usize, value: ValueId) -> bool {
        self.live_in
            .get(block)
            .and_then(|s| s.get(value.index()))
            .copied()
            .unwrap_or(false)
    }

    /// Whether `value` is live on exit from block `block`.
    pub fn live_out(&self, block: usize, value: ValueId) -> bool {
        self.live_out
            .get(block)
            .and_then(|s| s.get(value.index()))
            .copied()
            .unwrap_or(false)
    }
}

/// A value's live interval: the half-open span of program points from its first
/// definition to its last use, conservatively contiguous across any holes. The
/// linear scan sorts intervals by `start` and assigns registers, spilling the
/// interval that ends furthest away when it runs out.
#[derive(Debug, Clone, Copy)]
pub struct Interval {
    /// The first program point at which the value is live.
    pub start: u32,
    /// The last program point at which the value is live.
    pub end: u32,
}

/// Builds a live interval per value from the block-level liveness, numbering
/// program points in block-layout order (a block-entry point, one per instruction,
/// then a terminator point). A value live into or out of a block extends to that
/// block's entry or terminator point, so loop-carried values span the loop.
pub fn live_intervals(func: &Function, live: &Liveness) -> Vec<Interval> {
    let m = func.value_types.len();
    let mut lo = vec![u32::MAX; m];
    let mut hi = vec![0u32; m];
    let mut defined = vec![false; m];

    let mut point = 0u32;
    for (b, block) in func.blocks.iter().enumerate() {
        let entry = point;
        point += 1;
        for &param in &block.params {
            mark(&mut lo, &mut hi, &mut defined, param, entry);
        }
        for v in 0..m {
            if live.live_in(b, ValueId(v as u32)) {
                lo[v] = lo[v].min(entry);
                defined[v] = true;
            }
        }
        for (result, inst) in &block.insts {
            let ip = point;
            point += 1;
            match inst {
                Inst::Binary { lhs, rhs, .. } | Inst::Compare { lhs, rhs, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *lhs, ip);
                    mark(&mut lo, &mut hi, &mut defined, *rhs, ip);
                }
                Inst::Call { args, .. }
                | Inst::CallVirtual { args, .. }
                | Inst::CallInterface { args, .. }
                | Inst::CastClassScan { args, .. }
                | Inst::CallNative { args, .. }
                | Inst::PInvoke { args, .. }
                | Inst::PyIntrinsic { args, .. } => {
                    for arg in args {
                        mark(&mut lo, &mut hi, &mut defined, *arg, ip);
                    }
                }
                Inst::CallIndirect { target, args, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *target, ip);
                    for arg in args {
                        mark(&mut lo, &mut hi, &mut defined, *arg, ip);
                    }
                }
                Inst::VirtualFuncAddr { object, .. } | Inst::InterfaceFuncAddr { object, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *object, ip);
                }
                Inst::InvokeDelegate { delegate, args, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *delegate, ip);
                    for arg in args {
                        mark(&mut lo, &mut hi, &mut defined, *arg, ip);
                    }
                }
                Inst::FuncAddr { .. } => {}
                Inst::Store { address, value, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *address, ip);
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::Load { address, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *address, ip);
                }
                Inst::CopyBlock { dst, src, size } => {
                    mark(&mut lo, &mut hi, &mut defined, *dst, ip);
                    mark(&mut lo, &mut hi, &mut defined, *src, ip);
                    mark(&mut lo, &mut hi, &mut defined, *size, ip);
                }
                Inst::FillBlock { dst, value, size } => {
                    mark(&mut lo, &mut hi, &mut defined, *dst, ip);
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                    mark(&mut lo, &mut hi, &mut defined, *size, ip);
                }
                Inst::Convert { value, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::Widen { value, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::Truncate { value } | Inst::LocalAlloc { size: value } => {
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::InitStruct | Inst::Nop => {}
                Inst::FieldLoad { base, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *base, ip);
                }
                Inst::FieldStore { base, value, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *base, ip);
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::FieldLoadNarrow { base, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *base, ip);
                }
                Inst::FieldStoreNarrow { base, value, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *base, ip);
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::FieldAddr { base, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *base, ip);
                }
                Inst::LoadTypeDesc { object } | Inst::NullCheck { object } => {
                    mark(&mut lo, &mut hi, &mut defined, *object, ip);
                }
                Inst::InterfaceHasTag { descriptor, .. }
                | Inst::DescriptorWord { descriptor, .. }
                | Inst::TypeName { descriptor }
                | Inst::TypeObject { descriptor } => {
                    mark(&mut lo, &mut hi, &mut defined, *descriptor, ip);
                }
                Inst::InterfaceHasArrayElementTag {
                    descriptor,
                    array_descriptor,
                } | Inst::ArrayStoreTypeTest { descriptor, array_descriptor } => {
                    mark(&mut lo, &mut hi, &mut defined, *descriptor, ip);
                    mark(&mut lo, &mut hi, &mut defined, *array_descriptor, ip);
                }
                Inst::TypeDescAddr { .. } => {}
                Inst::TypeDescLiteral { .. } => {}
                Inst::CopyStruct { src } => {
                    mark(&mut lo, &mut hi, &mut defined, *src, ip);
                }
                Inst::SemihostWrite { .. } => {}
                Inst::WriteInt { value } => {
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::StringLiteral { .. } | Inst::DataAddr { .. } => {}
                Inst::StringEquals { lhs, rhs } | Inst::StringConcat { lhs, rhs } => {
                    mark(&mut lo, &mut hi, &mut defined, *lhs, ip);
                    mark(&mut lo, &mut hi, &mut defined, *rhs, ip);
                }
                Inst::IntToString { value } => {
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::Alloc { .. } => {}
                Inst::AllocLike { proto, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *proto, ip);
                }
                Inst::AllocDescribed {
                    descriptor,
                    payload_size,
                } => {
                    mark(&mut lo, &mut hi, &mut defined, *descriptor, ip);
                    mark(&mut lo, &mut hi, &mut defined, *payload_size, ip);
                }
                Inst::AllocArray { length, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *length, ip);
                }
                Inst::ArrayLoad { array, index, .. }
                | Inst::ArrayElemAddr { array, index, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *array, ip);
                    mark(&mut lo, &mut hi, &mut defined, *index, ip);
                }
                Inst::ArrayStore {
                    array,
                    index,
                    value,
                    ..
                } => {
                    mark(&mut lo, &mut hi, &mut defined, *array, ip);
                    mark(&mut lo, &mut hi, &mut defined, *index, ip);
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::AllocArray2D { dim0, dim1, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *dim0, ip);
                    mark(&mut lo, &mut hi, &mut defined, *dim1, ip);
                }
                Inst::Array2DLoad {
                    array,
                    index0,
                    index1,
                    ..
                }
                | Inst::Array2DElemAddr {
                    array,
                    index0,
                    index1,
                    ..
                } => {
                    mark(&mut lo, &mut hi, &mut defined, *array, ip);
                    mark(&mut lo, &mut hi, &mut defined, *index0, ip);
                    mark(&mut lo, &mut hi, &mut defined, *index1, ip);
                }
                Inst::Array2DStore {
                    array,
                    index0,
                    index1,
                    value,
                    ..
                } => {
                    mark(&mut lo, &mut hi, &mut defined, *array, ip);
                    mark(&mut lo, &mut hi, &mut defined, *index0, ip);
                    mark(&mut lo, &mut hi, &mut defined, *index1, ip);
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::AllocArrayMD { dims, .. } => {
                    for &d in dims.iter() {
                        mark(&mut lo, &mut hi, &mut defined, d, ip);
                    }
                }
                Inst::ArrayMDLoad { array, indices, .. }
                | Inst::ArrayMDElemAddr { array, indices, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *array, ip);
                    for &i in indices.iter() {
                        mark(&mut lo, &mut hi, &mut defined, i, ip);
                    }
                }
                Inst::ArrayMDStore {
                    array,
                    indices,
                    value,
                    ..
                } => {
                    mark(&mut lo, &mut hi, &mut defined, *array, ip);
                    for &i in indices.iter() {
                        mark(&mut lo, &mut hi, &mut defined, i, ip);
                    }
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::StaticLoad { .. } | Inst::StaticAddr { .. } => {}
                Inst::StaticStore { value, .. } => {
                    mark(&mut lo, &mut hi, &mut defined, *value, ip);
                }
                Inst::ConstInt { .. } => {}
            }
            mark(&mut lo, &mut hi, &mut defined, *result, ip);
        }
        let term = point;
        point += 1;
        match &block.terminator {
            Some(Terminator::Jump { args, .. }) => {
                for a in args {
                    mark(&mut lo, &mut hi, &mut defined, *a, term);
                }
            }
            Some(Terminator::Branch {
                cond,
                true_args,
                false_args,
                ..
            }) => {
                mark(&mut lo, &mut hi, &mut defined, *cond, term);
                for a in true_args.iter().chain(false_args) {
                    mark(&mut lo, &mut hi, &mut defined, *a, term);
                }
            }
            Some(Terminator::Allocation { object: v, .. } | Terminator::Return(Some(v))) => mark(&mut lo, &mut hi, &mut defined, *v, term),
            _ => {}
        }
        for v in 0..m {
            if live.live_out(b, ValueId(v as u32)) {
                hi[v] = hi[v].max(term);
                defined[v] = true;
            }
        }
    }

    (0..m)
        .map(|v| Interval {
            start: if defined[v] { lo[v] } else { 0 },
            end: hi[v],
        })
        .collect()
}

/// Each value's span of program points, for frame slots that values share: two values whose spans do not meet
/// are never live at one point, so one slot can hold both.
///
/// The points are numbered block by block, in each block its entry point, one point per instruction, then its
/// terminator's point. A span runs from a value's first point to its last, both included, over every point where it
/// is defined, read, live into a block or live out of one. So a value that an instruction reads and that
/// instruction's result always meet, and the slot of one is never written while the other is read. The uses are
/// those that [`Liveness`] reads, through `each_inst_use` and `each_terminator_use`.
///
/// A block parameter is written by the edge into its block, at the terminator of the block it comes from, so its
/// span takes that terminator's point too. It meets every argument of that edge and every value live across it,
/// and no edge's moves can write a slot that another value still needs.
///
/// **Any order of the blocks gives spans that are right**, because a block's points are consecutive: a value live
/// at a point of a block is marked in that block at or before that point and at or after it, so its span holds
/// the point. The blocks are numbered in [`reverse_postorder`], where a block comes after every block that leads to
/// it except across a loop's back edge, so that a span runs about as long as its value lives.
#[cfg_attr(not(feature = "arm32"), allow(dead_code))]
pub(crate) fn slot_spans(func: &Function) -> SlotSpans {
    let live = Liveness::analyze(func);
    let m = func.value_types.len();
    let mut lo = vec![u32::MAX; m];
    let mut hi = vec![0u32; m];
    let mut defined = vec![false; m];
    let mut entry = vec![0u32; func.blocks.len()];
    let mut terminator = vec![0u32; func.blocks.len()];
    let mut point = 0u32;
    for b in reverse_postorder(func) {
        entry[b] = point;
        point += 1 + func.blocks[b].insts.len() as u32;
        terminator[b] = point;
        point += 1;
    }
    for (b, block) in func.blocks.iter().enumerate() {
        for &param in &block.params {
            mark(&mut lo, &mut hi, &mut defined, param, entry[b]);
        }
        for v in 0..m {
            if live.live_in[b][v] {
                mark(&mut lo, &mut hi, &mut defined, ValueId(v as u32), entry[b]);
            }
            if live.live_out[b][v] {
                mark(&mut lo, &mut hi, &mut defined, ValueId(v as u32), terminator[b]);
            }
        }
        for (i, (result, inst)) in block.insts.iter().enumerate() {
            let ip = entry[b] + 1 + i as u32;
            each_inst_use(inst, |u| mark(&mut lo, &mut hi, &mut defined, u, ip));
            mark(&mut lo, &mut hi, &mut defined, *result, ip);
        }
        each_terminator_use(&block.terminator, |u| mark(&mut lo, &mut hi, &mut defined, u, terminator[b]));
        for succ in successors(&block.terminator) {
            if let Some(target) = func.blocks.get(succ.index()) {
                for &param in &target.params {
                    mark(&mut lo, &mut hi, &mut defined, param, terminator[b]);
                }
            }
        }
    }
    SlotSpans {
        values: (0..m)
            .map(|v| Interval {
                start: if defined[v] { lo[v] } else { 0 },
                end: hi[v],
            })
            .collect(),
        blocks: entry.into_iter().zip(terminator).collect(),
    }
}

/// What [`slot_spans`] answers: each value's span, and where each block's points lie among them.
#[cfg_attr(not(feature = "arm32"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct SlotSpans {
    /// Per value, its span.
    pub(crate) values: Vec<Interval>,
    /// Per block, its entry point and its terminator's point: every point of the block lies between the two.
    pub(crate) blocks: Vec<(u32, u32)>,
}

/// The indices of `func`'s blocks in reverse postorder of a depth-first walk from its entry block, then every block
/// the entry does not reach, in block order. Each block the entry reaches comes after every block that leads to it,
/// except across a loop's back edge.
#[cfg_attr(not(feature = "arm32"), allow(dead_code))]
fn reverse_postorder(func: &Function) -> Vec<usize> {
    let n = func.blocks.len();
    let mut seen = vec![false; n];
    let mut post = Vec::with_capacity(n);
    let entry = func.entry.index();
    if entry < n {
        seen[entry] = true;
        let mut path: Vec<(usize, Vec<BlockId>, usize)> = vec![(entry, successors(&func.blocks[entry].terminator), 0)];
        while let Some(top) = path.last_mut() {
            match top.1.get(top.2).copied() {
                Some(next) => {
                    top.2 += 1;
                    let next = next.index();
                    if next < n && !seen[next] {
                        seen[next] = true;
                        path.push((next, successors(&func.blocks[next].terminator), 0));
                    }
                }
                None => {
                    post.push(top.0);
                    path.pop();
                }
            }
        }
    }
    post.reverse();
    post.extend((0..n).filter(|&b| !seen[b]));
    post
}

fn mark(lo: &mut [u32], hi: &mut [u32], defined: &mut [bool], value: ValueId, point: u32) {
    let i = value.index();
    if i < lo.len() {
        lo[i] = lo[i].min(point);
        hi[i] = hi[i].max(point);
        defined[i] = true;
    }
}

/// Where the allocator places a value: an allocatable register index (in
/// `0..reg_count`, which the target maps to a real machine register) or a spill slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// An allocatable register, numbered from zero.
    Register(u32),
    /// A stack spill slot, numbered from zero.
    Spill(u32),
}

/// The result of register allocation: a location per value, the number of registers
/// used (for the prologue's saves), and the number of spill slots (for the frame).
pub struct Allocation {
    /// The location chosen for each value, indexed by value id.
    pub locations: Vec<Location>,
    /// The count of distinct registers used (highest index plus one). The
    /// callee-saved prologue consults it; unused until spilling and saves land.
    #[allow(dead_code)]
    pub registers_used: u32,
    /// The count of spill slots used.
    pub spill_count: u32,
}

/// Linear-scan register allocation (Poletto and Sarkar): intervals are taken in
/// order of start point, each claiming a free register; when none is free, the
/// interval reaching furthest -- the new one or an active one -- is spilled. With
/// `reg_count` registers and never a panic, even for zero registers.
pub fn allocate(intervals: &[Interval], reg_count: usize) -> Allocation {
    let mut order: Vec<usize> = (0..intervals.len()).collect();
    order.sort_by_key(|&v| intervals[v].start);

    let mut locations = vec![Location::Spill(0); intervals.len()];
    let mut active: Vec<usize> = Vec::new();
    let mut free: Vec<u32> = (0..reg_count as u32).rev().collect();
    let mut spill_count = 0u32;
    let mut registers_used = 0u32;

    for &v in &order {
        let start = intervals[v].start;
        let mut kept = Vec::with_capacity(active.len());
        for &a in &active {
            if intervals[a].end < start {
                if let Location::Register(r) = locations[a] {
                    free.push(r);
                }
            } else {
                kept.push(a);
            }
        }
        active = kept;

        if let Some(r) = free.pop() {
            locations[v] = Location::Register(r);
            registers_used = registers_used.max(r + 1);
            active.push(v);
        } else {
            let furthest = active.iter().max_by_key(|&&a| intervals[a].end).copied();
            match furthest {
                Some(a) if intervals[a].end > intervals[v].end => {
                    if let Location::Register(r) = locations[a] {
                        locations[v] = Location::Register(r);
                        registers_used = registers_used.max(r + 1);
                    }
                    locations[a] = Location::Spill(spill_count);
                    spill_count += 1;
                    active.retain(|&x| x != a);
                    active.push(v);
                }
                _ => {
                    locations[v] = Location::Spill(spill_count);
                    spill_count += 1;
                }
            }
        }
    }

    Allocation {
        locations,
        registers_used,
        spill_count,
    }
}

/// For each block, a per-instruction entry: `Some(roots)` when the instruction is a GC
/// safepoint (a call, an allocation, or a Python intrinsic), listing the `ObjectRef` and
/// `PyValue` roots live across it -- the roots a relocating collector must find and update at
/// that return address (a `PyValue` is decoded by tag, so it is recorded but traced only when it
/// holds a heap pointer). A value's own
/// result is excluded: at the return it is in the result register, not yet a frame slot, and
/// it was not a pre-existing root during any collection inside the call. Every call is treated
/// as a safepoint (conservatively may-allocate), so the stack walk finds caller-frame roots.
/// Whether an instruction is a SAFEPOINT -- a call or allocation that clobbers caller-saved registers
/// and at which the collector may run. The spilling decision (`any_value_live_across_call` + the
/// `has_calls` gate), the stack-map root set (`safepoint_roots`), and the live-across check MUST agree
/// on this set: a value live across any of these has to be a stack-slot root, so naming it only here
/// keeps the three from diverging (an object-path `Alloc`/P/Invoke lowers to `CallNative`, so omitting
/// `CallNative` once silently left such roots in registers the stack map cannot describe).
pub(crate) fn is_safepoint(inst: &Inst) -> bool {
    matches!(
        inst,
        Inst::Call { .. }
            | Inst::CallVirtual { .. }
            | Inst::CallInterface { .. }
            | Inst::CallIndirect { .. }
            | Inst::CallNative { .. }
            | Inst::InvokeDelegate { .. }
            | Inst::Alloc { .. }
            | Inst::AllocLike { .. }
            | Inst::AllocDescribed { .. }
            | Inst::AllocArray { .. }
            | Inst::AllocArray2D { .. }
            | Inst::AllocArrayMD { .. }
            | Inst::PyIntrinsic { .. }
    )
}

pub(crate) fn safepoint_roots(
    func: &Function,
    value_types: &[MirType],
) -> Vec<Vec<Option<Vec<ValueId>>>> {
    let live = Liveness::analyze(func);
    let is_root = |v: usize| {
        matches!(
            value_types.get(v),
            Some(MirType::ObjectRef | MirType::PyValue)
        )
    };
    func.blocks
        .iter()
        .enumerate()
        .map(|(b, block)| {
            let mut alive = live.live_out[b].clone();
            each_terminator_use(&block.terminator, |u| set(&mut alive, u));
            let mut per_inst: Vec<Option<Vec<ValueId>>> = vec![None; block.insts.len()];
            for (i, (result, inst)) in block.insts.iter().enumerate().rev() {
                if is_safepoint(inst) {
                    let mut roots: Vec<ValueId> = alive
                        .iter()
                        .enumerate()
                        .filter(|&(v, &a)| a && v != result.index() && is_root(v))
                        .map(|(v, _)| ValueId(v as u32))
                        .collect();
                    if let Inst::InvokeDelegate { delegate, args, .. } = inst {
                        for v in core::iter::once(*delegate).chain(args.iter().copied()) {
                            if is_root(v.index()) && !roots.contains(&v) {
                                roots.push(v);
                            }
                        }
                    }
                    if let Inst::AllocLike { proto, .. } = inst {
                        if is_root(proto.index()) && !roots.contains(proto) {
                            roots.push(*proto);
                        }
                    }
                    per_inst[i] = Some(roots);
                }
                if let Some(slot) = alive.get_mut(result.index()) {
                    *slot = false;
                }
                each_inst_use(inst, |u| set(&mut alive, u));
            }
            per_inst
        })
        .collect()
}

/// A fresh bitset over `m` value ids, all clear.
fn bitset(m: usize) -> Vec<bool> {
    let mut v = Vec::new();
    v.resize(m, false);
    v
}

fn set(s: &mut [bool], value: ValueId) {
    if let Some(slot) = s.get_mut(value.index()) {
        *slot = true;
    }
}

fn get(s: &[bool], value: ValueId) -> bool {
    s.get(value.index()).copied().unwrap_or(false)
}

/// Sets every bit of `dst` that is set in `src`, reporting whether `dst` changed.
fn union_into(dst: &mut [bool], src: &[bool]) -> bool {
    let mut changed = false;
    for (d, s) in dst.iter_mut().zip(src) {
        if *s && !*d {
            *d = true;
            changed = true;
        }
    }
    changed
}

/// Calls `f` with each value an instruction reads.
pub(crate) fn each_inst_use(inst: &Inst, mut f: impl FnMut(ValueId)) {
    match inst {
        Inst::ConstInt { .. } => {}
        Inst::Binary { lhs, rhs, .. } | Inst::Compare { lhs, rhs, .. } => {
            f(*lhs);
            f(*rhs);
        }
        Inst::Call { args, .. }
        | Inst::CallVirtual { args, .. }
        | Inst::CallInterface { args, .. }
        | Inst::CastClassScan { args, .. }
        | Inst::CallNative { args, .. }
        | Inst::PInvoke { args, .. }
        | Inst::PyIntrinsic { args, .. } => {
            args.iter().for_each(|a| f(*a));
        }
        Inst::CallIndirect { target, args, .. } => {
            f(*target);
            args.iter().for_each(|a| f(*a));
        }
        Inst::InvokeDelegate { delegate, args, .. } => {
            f(*delegate);
            args.iter().for_each(|a| f(*a));
        }
        Inst::FuncAddr { .. } => {}
        Inst::Store { address, value, .. } => {
            f(*address);
            f(*value);
        }
        Inst::Load { address, .. } => f(*address),
        Inst::CopyBlock { dst, src, size } => {
            f(*dst);
            f(*src);
            f(*size);
        }
        Inst::FillBlock { dst, value, size } => {
            f(*dst);
            f(*value);
            f(*size);
        }
        Inst::Convert { value, .. } => f(*value),
        Inst::Widen { value, .. } => f(*value),
        Inst::Truncate { value } | Inst::LocalAlloc { size: value } => f(*value),
        Inst::InitStruct | Inst::Nop => {}
        Inst::FieldLoad { base, .. } => f(*base),
        Inst::FieldStore { base, value, .. } => {
            f(*base);
            f(*value);
        }
        Inst::FieldLoadNarrow { base, .. } => f(*base),
        Inst::FieldStoreNarrow { base, value, .. } => {
            f(*base);
            f(*value);
        }
        Inst::FieldAddr { base, .. } => f(*base),
        Inst::LoadTypeDesc { object } | Inst::NullCheck { object } => f(*object),
        Inst::InterfaceHasTag { descriptor, .. }
        | Inst::DescriptorWord { descriptor, .. }
        | Inst::TypeName { descriptor }
        | Inst::TypeObject { descriptor } => f(*descriptor),
        Inst::InterfaceHasArrayElementTag {
            descriptor,
            array_descriptor,
        } | Inst::ArrayStoreTypeTest { descriptor, array_descriptor } => {
            f(*descriptor);
            f(*array_descriptor);
        }
        Inst::VirtualFuncAddr { object, .. } | Inst::InterfaceFuncAddr { object, .. } => f(*object),
        Inst::TypeDescAddr { .. } => {}
        Inst::TypeDescLiteral { .. } => {}
        Inst::CopyStruct { src } => f(*src),
        Inst::SemihostWrite { .. } => {}
        Inst::WriteInt { value } => f(*value),
        Inst::StringLiteral { .. } | Inst::DataAddr { .. } => {}
        Inst::StringEquals { lhs, rhs } | Inst::StringConcat { lhs, rhs } => {
            f(*lhs);
            f(*rhs);
        }
        Inst::IntToString { value } => f(*value),
        Inst::Alloc { .. } => {}
        Inst::AllocLike { proto, .. } => f(*proto),
        Inst::AllocDescribed {
            descriptor,
            payload_size,
        } => {
            f(*descriptor);
            f(*payload_size);
        }
        Inst::AllocArray { length, .. } => f(*length),
        Inst::ArrayLoad { array, index, .. } | Inst::ArrayElemAddr { array, index, .. } => {
            f(*array);
            f(*index);
        }
        Inst::ArrayStore {
            array,
            index,
            value,
            ..
        } => {
            f(*array);
            f(*index);
            f(*value);
        }
        Inst::AllocArray2D { dim0, dim1, .. } => {
            f(*dim0);
            f(*dim1);
        }
        Inst::Array2DLoad {
            array,
            index0,
            index1,
            ..
        }
        | Inst::Array2DElemAddr {
            array,
            index0,
            index1,
            ..
        } => {
            f(*array);
            f(*index0);
            f(*index1);
        }
        Inst::Array2DStore {
            array,
            index0,
            index1,
            value,
            ..
        } => {
            f(*array);
            f(*index0);
            f(*index1);
            f(*value);
        }
        Inst::AllocArrayMD { dims, .. } => dims.iter().for_each(|&d| f(d)),
        Inst::ArrayMDLoad { array, indices, .. }
        | Inst::ArrayMDElemAddr { array, indices, .. } => {
            f(*array);
            indices.iter().for_each(|&i| f(i));
        }
        Inst::ArrayMDStore {
            array,
            indices,
            value,
            ..
        } => {
            f(*array);
            indices.iter().for_each(|&i| f(i));
            f(*value);
        }
        Inst::StaticLoad { .. } | Inst::StaticAddr { .. } => {}
        Inst::StaticStore { value, .. } => f(*value),
    }
}

/// Calls `f` with each value a terminator reads (branch condition and arguments,
/// or a returned value).
fn each_terminator_use(terminator: &Option<Terminator>, mut f: impl FnMut(ValueId)) {
    match terminator {
        Some(Terminator::Jump { args, .. }) => args.iter().for_each(|a| f(*a)),
        Some(Terminator::Branch {
            cond,
            true_args,
            false_args,
            ..
        }) => {
            f(*cond);
            true_args.iter().for_each(|a| f(*a));
            false_args.iter().for_each(|a| f(*a));
        }
        Some(Terminator::Allocation { object: v, .. } | Terminator::Return(Some(v))) => f(*v),
        _ => {}
    }
}

/// The blocks a terminator may transfer control to.
fn successors(terminator: &Option<Terminator>) -> Vec<BlockId> {
    let mut succ = Vec::new();
    match terminator {
        Some(Terminator::Jump { target, .. }) => succ.push(*target),
        Some(Terminator::Branch {
            if_true, if_false, ..
        } | Terminator::Allocation { success: if_true, exhausted: if_false, .. }) => {
            succ.push(*if_true);
            succ.push(*if_false);
        }
        _ => {}
    }
    succ
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_ir::{BasicBlock, BinOp, CmpOp, MirType};

    /// A counting loop: block 0 sets up, block 1 (header) compares, block 2 (body)
    /// updates and jumps back, block 3 returns. The bound (v2) is defined in block 0
    /// and read in block 1, so it stays live around the loop -- including through
    /// the body, which never mentions it.
    fn loop_function() -> Function {
        Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32; 8],
            entry: BlockId(0),
            blocks: vec![
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![
                        (
                            ValueId(0),
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: 0,
                            },
                        ),
                        (
                            ValueId(1),
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: 1,
                            },
                        ),
                        (
                            ValueId(2),
                            Inst::ConstInt {
                                ty: MirType::I32,
                                value: 5,
                            },
                        ),
                    ],
                    terminator: Some(Terminator::Jump {
                        target: BlockId(1),
                        args: vec![ValueId(0), ValueId(1)],
                    }),
                },
                BasicBlock {
                    params: vec![ValueId(3), ValueId(4)],
                    insts: vec![(
                        ValueId(5),
                        Inst::Compare {
                            op: CmpOp::SignedGt,
                            lhs: ValueId(4),
                            rhs: ValueId(2),
                        },
                    )],
                    terminator: Some(Terminator::Branch {
                        cond: ValueId(5),
                        if_true: BlockId(3),
                        true_args: Vec::new(),
                        if_false: BlockId(2),
                        false_args: Vec::new(),
                    }),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![
                        (
                            ValueId(6),
                            Inst::Binary {
                                op: BinOp::Add,
                                lhs: ValueId(3),
                                rhs: ValueId(4),
                            },
                        ),
                        (
                            ValueId(7),
                            Inst::Binary {
                                op: BinOp::Add,
                                lhs: ValueId(4),
                                rhs: ValueId(1),
                            },
                        ),
                    ],
                    terminator: Some(Terminator::Jump {
                        target: BlockId(1),
                        args: vec![ValueId(6), ValueId(7)],
                    }),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: Vec::new(),
                    terminator: Some(Terminator::Return(Some(ValueId(3)))),
                },
            ],
        }
    }

    /// The entry block comes first, and each block it reaches after every block that leads to it, whatever the
    /// blocks' numbers, except across the loop's back edge; a block the entry does not reach comes last.
    #[test]
    fn reverse_postorder_follows_the_edges_and_puts_an_unreached_block_last() {
        let cond = ValueId(0);
        let jump = |to: u32| Some(Terminator::Jump { target: BlockId(to), args: Vec::new() });
        let block = |insts: Vec<(ValueId, Inst)>, terminator| BasicBlock { params: Vec::new(), insts, terminator };
        let func = Function {
            params: Vec::new(),
            ret: None,
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![
                block(vec![(cond, Inst::ConstInt { ty: MirType::I32, value: 1 })], jump(3)),
                block(
                    Vec::new(),
                    Some(Terminator::Branch {
                        cond,
                        if_true: BlockId(3),
                        true_args: Vec::new(),
                        if_false: BlockId(4),
                        false_args: Vec::new(),
                    }),
                ),
                block(Vec::new(), Some(Terminator::Return(None))),
                block(Vec::new(), jump(1)),
                block(Vec::new(), Some(Terminator::Return(None))),
            ],
        };
        assert_eq!(reverse_postorder(&func), vec![0, 3, 1, 4, 2]);
    }

    #[test]
    fn loop_carried_value_is_live_around_the_loop() {
        let live = Liveness::analyze(&loop_function());
        assert!(live.live_out(0, ValueId(2)));
        assert!(live.live_in(1, ValueId(2)));
        assert!(live.live_in(2, ValueId(2)));
        assert!(live.live_out(2, ValueId(2)));
        assert!(!live.live_in(3, ValueId(2)));
    }

    #[test]
    fn increment_constant_is_live_through_the_body() {
        let live = Liveness::analyze(&loop_function());
        assert!(live.live_in(2, ValueId(1)));
        assert!(!live.live_out(1, ValueId(5)));
        assert!(!live.live_in(2, ValueId(5)));
    }

    #[test]
    fn loop_carried_values_have_longer_intervals() {
        let func = loop_function();
        let live = Liveness::analyze(&func);
        let intervals = live_intervals(&func, &live);
        let span = |i: usize| intervals[i].end.saturating_sub(intervals[i].start);
        assert!(span(2) > span(5));
        assert!(span(1) > span(5));
    }

    #[test]
    fn linear_scan_assigns_and_spills() {
        let func = loop_function();
        let intervals = live_intervals(&func, &Liveness::analyze(&func));
        let roomy = allocate(&intervals, 8);
        assert_eq!(roomy.locations.len(), func.value_types.len());
        assert!(allocate(&intervals, 2).spill_count > 0);
        let none = allocate(&intervals, 0);
        assert_eq!(none.registers_used, 0);
        assert_eq!(none.spill_count as usize, func.value_types.len());
    }
}
