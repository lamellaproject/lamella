//! The RV32IM (RISC-V) target code generator.

use alloc::vec::Vec;

use lamella_asm_riscv32::{BranchCond, Encoder, Label, Reg};
use lamella_ir::{
    BinOp, CmpOp, ConvKind, Function, Inst, MirType, StaticOwner, Terminator, TypeHandle, ValueId,
    VerifyError,
};

use crate::cil::{CheckStubs, InlineCheck};
use crate::parallel_moves::SlotWord;
use crate::resolver::{
    ARRAY_DESC_MARK, STRING_ALLOCATING_SEAMS, STRING_TYPEDESC_SYMBOL, TypeMeta, VtableEntry,
    descriptor_symbol,
};
use crate::stringgen::{CONSOLE_WRITE_BYTES, LiteralPool};
use crate::target::falls_through;
pub use crate::resolver::DescQualifiers;
pub use crate::stackmaps::AssemblyStatics;
use crate::stackmaps::{
    encode_stackmap_record, pinned_values, type_statics_place, NamedTypeRegions, STACKMAP_MODE_METHOD_SLOTS,
    STACKMAP_MODE_STATICS, TYPE_STATICS_PAYLOAD,
};

/// Why a function could not be lowered to RV32IM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LowerError {
    /// The function did not pass IR verification.
    ///
    /// CARRIES THE VERIFIER'S OWN ERRORS rather than collapsing them: a bare "not well formed" names
    /// neither the malformed instruction nor the types that disagreed, so a refusing row reported no
    /// reason at all. The verifier has always returned a `Vec<VerifyError>`; only this boundary threw
    /// it away.
    NotWellFormed {
        /// What [`lamella_ir::verify`] rejected. Never empty -- it is constructed only from an `Err`.
        errors: Vec<VerifyError>,
    },
    /// An instruction or shape this backend does not lower yet.
    Unsupported,
    /// The all-spilled frame's slot offsets exceed the 12-bit lw/sw immediate (a function past
    /// ~500 values).
    TooManyValues,
    /// A control-flow shape this backend does not handle.
    ControlFlowUnsupported,
    /// The final image could not be assembled: a branch could not reach its target. Carries the
    /// SITE and the DISTANCE, because "too large" alone cannot say which branch tier was asked for
    /// (conditional +/-4 KB, jump +/-1 MB) nor how far short it fell.
    CodeTooLarge {
        /// Byte offset of the instruction whose target was unreachable.
        at: u32,
        /// The distance it needed, in bytes, signed.
        offset: i64,
        /// The reach the encoding has, as `+/-limit` bytes.
        limit: i64,
    },
    /// A PROGRAM image reaches a runtime string seam ([`crate::resolver::STRING_ALLOCATING_SEAMS`])
    /// while this build cannot name `System.String`, so the ambient descriptor word would be laid 0
    /// and every string those seams return would carry a null descriptor.
    ///
    /// **REFUSED ON THE HOST, BECAUSE THE DEVICE COULD ONLY STOP ON IT.** The archive is built
    /// `--release` with `panic = "abort"`, so a debug assertion there compiles out, and any other
    /// assertion can only stop a device that is already running the program, with one line on its
    /// console. This is a BUILD-WIRING fact, known at link time, in a process that has stderr and an
    /// exit code -- which is the only place a guard for it can refuse the build. The ARM twin
    /// (`crate::arm32::LowerError::StringSeamWithoutDescriptor`) refuses on the same terms.
    ///
    /// Carries the seam that forced it, so the message names a member rather than a condition.
    StringSeamWithoutDescriptor {
        /// The imported seam symbol whose presence made the descriptor necessary.
        seam: alloc::string::String,
    },
    /// A DISPATCHED call -- `callvirt`, an interface call, `calli`, a delegate invoke -- whose result
    /// is a value type wider than the two registers a result is returned in. `Call` and `CallNative`
    /// pass a hidden result pointer ([`emit_sret_arg`]); these four do not, because a0 already
    /// carries the receiver or the dispatch target.
    ///
    /// **REFUSED RATHER THAN EMITTED, AND THE REASON IS THAT THE WRONG ANSWER IS SILENT**: without
    /// the convention the caller stores a0:a1 into a slot several words wide and leaves the rest of
    /// it whatever it was. The arm32 twin
    /// (`crate::arm32::LowerError::BigStructResultUnsupported`) refuses only `calli` and a delegate
    /// invoke: it finds a virtual or interface call's target before it passes the pointer.
    ///
    /// Carries the call kind, so the message names what cannot be lowered rather than a condition.
    BigStructResultUnsupported {
        /// The dispatch kind, in CIL terms.
        call: &'static str,
    },
    /// A string literal holds a UTF-16 code unit this build's string storage cannot represent: a LONE
    /// surrogate under `string-utf8`. Refused rather than replaced with U+FFFD -- see
    /// `stringgen::encode_string_bytes` for why a compiler refuses where the interpreter throws.
    UnencodableStringUnit {
        /// The offending UTF-16 code unit.
        unit: u16,
        /// Its index in the literal, in UTF-16 code units.
        index: u32,
    },
    /// An instruction asked for an immediate its 12-bit field cannot hold: a load or store offset,
    /// or an `addi`-family operand, outside -2048..=2047. The field keeps only the low 12 bits, so
    /// the instruction would reach a different byte than the one meant and nothing would trap.
    ///
    /// **REFUSED BECAUSE THE WRONG ANSWER IS SILENT**, and per function, so a library build stubs
    /// the one method rather than the whole library. Carries the instruction's byte offset and the
    /// immediate asked for.
    ImmediateOutOfRange {
        /// The byte offset of the instruction.
        at: u32,
        /// The immediate it asked for.
        imm: i32,
    },
    /// The object's `.debug_frame` would have a row inside an instruction rather than on one. A row
    /// is placed by counting whole four-byte instructions, so the row cannot be expressed, and
    /// rounding it would describe the frame at a different instruction. Every instruction this back
    /// end emits is four bytes, so this refuses a defect in how the frame was recorded, not a
    /// program.
    FrameRowMisaligned(crate::dwarf::MisalignedFrameRow),
}

impl core::fmt::Display for LowerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            LowerError::NotWellFormed { errors } => match errors.split_first() {
                Some((first, rest)) if rest.is_empty() => {
                    write!(f, "the function does not verify: {first:?}")
                }
                Some((first, rest)) => write!(
                    f,
                    "the function does not verify: {first:?}, and {} further problem(s)",
                    rest.len(),
                ),
                None => write!(f, "the function does not verify"),
            },
            LowerError::Unsupported => write!(
                f,
                "the function uses an instruction or shape the RISC-V backend does not lower yet",
            ),
            LowerError::TooManyValues => write!(
                f,
                "the function's frame is larger than a single lw/sw immediate can reach -- every \
                 value is spilled on this target, so a slot past 12 signed bits of the frame \
                 pointer cannot be addressed (roughly five hundred live values)",
            ),
            LowerError::ControlFlowUnsupported => write!(
                f,
                "the function has a control-flow shape this target does not lower: a branch \
                 target that takes parameters (a merge must go through a Jump), or a reference \
                 to a block that is not there",
            ),
            LowerError::CodeTooLarge { at, offset, limit } => write!(
                f,
                "a branch at byte {at} had to reach {offset} bytes, past the +/-{limit} this \
                 encoding covers -- the function is too large for that branch's reach, not for \
                 the image",
            ),
            LowerError::StringSeamWithoutDescriptor { seam } => write!(
                f,
                "this image calls the string-allocating seam `{seam}` but cannot name \
                 `System.String`, so every string that seam returns would carry a null type \
                 descriptor",
            ),
            LowerError::BigStructResultUnsupported { call } => write!(
                f,
                "a `{call}` returns a value type too wide for registers, and that dispatch has \
                 no register left for the hidden result pointer -- a0 is already the receiver or \
                 the target",
            ),
            LowerError::UnencodableStringUnit { unit, index } => write!(
                f,
                "a string literal holds the UTF-16 code unit 0x{unit:04X} at index {index}, \
                 which this build's string storage cannot represent -- a lone surrogate has no \
                 form under `string-utf8`",
            ),
            LowerError::ImmediateOutOfRange { at, imm } => write!(
                f,
                "the instruction at byte {at} needs the immediate {imm}, outside the \
                 -2048..2047 a RISC-V load, store or `addi` holds -- encoded, it would reach a \
                 different address than the one meant",
            ),
            LowerError::FrameRowMisaligned(row) => core::fmt::Display::fmt(row, f),
        }
    }
}

/// The target register profile. `Rv32im` uses all 32 registers + hardware mul/div (QEMU `virt` and
/// larger cores); `Rv32ec` -- the CH32V003 and other tiny cores -- is RV32E(C): only x0-x15 exist and
/// there is no M-extension. RV32E therefore takes an EMPTY allocatable pool (so every value-bearing
/// function goes down the all-spilled path, which stays within x0-x15), swaps `t6` for `s1` as the
/// spilled scratch ([`spilled_scratch`]), caps arguments at a0-a5 (six), and lowers mul/div/rem to
/// soft-routine calls.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RiscvProfile {
    /// RV32IM: 32 registers, hardware mul/div. The default.
    #[default]
    Rv32im,
    /// RV32E(C): 16 registers (x0-x15 only), no M-extension.
    Rv32ec,
}

/// The number of argument registers a profile passes in registers: a0-a7 on RV32IM, a0-a5 on RV32E.
fn arg_reg_count(profile: RiscvProfile) -> usize {
    match profile {
        RiscvProfile::Rv32im => 8,
        RiscvProfile::Rv32ec => 6,
    }
}

/// The callee-saved registers the trivial value map hands out (RV32IM: s0-s11 = x8, x9, x18-x27).
/// Callee-saved means a value survives a `call` without spilling -- the prologue saves each one the
/// function uses and the epilogue restores it. RV32E has no x18-x31, so its pool is EMPTY: every
/// value-bearing function takes the all-spilled path instead, which this backend keeps within x0-x15.
/// `a0`-`a7`/`a0`-`a5` carry call arguments and the return value; `ra`/`sp`/`x0` are ABI-reserved.
fn allocatable(profile: RiscvProfile) -> Vec<Reg> {
    let r = |n: u8| Reg::new(n).unwrap_or(Reg::ZERO);
    match profile {
        RiscvProfile::Rv32im => {
            alloc::vec![
                r(8),
                r(9),
                r(18),
                r(19),
                r(20),
                r(21),
                r(22),
                r(23),
                r(24),
                r(25),
                r(26),
                r(27)
            ]
        }
        RiscvProfile::Rv32ec => Vec::new(),
    }
}

/// The argument/return register `a<index>` (x10-x17), or `None` past the eighth. RV32E callers
/// pre-validate that no function passes more than six arguments (see [`arg_reg_count`]), so on that
/// profile this is only ever indexed `0..6` (a0-a5).
fn arg_reg(index: usize) -> Option<Reg> {
    (index < 8).then(|| Reg::new(10 + index as u8).unwrap_or(Reg::ZERO))
}

/// The all-spilled path's extra scratch register -- the array-element address, and the fourth temporary
/// in the int64 helpers. `t6` (x31) on RV32IM; `s1` (x9) on RV32E, which has no x31. The RV32E spilled
/// prologue saves + restores `s1`, so borrowing it here never clobbers a caller's value.
fn spilled_scratch(profile: RiscvProfile) -> Reg {
    let n = match profile {
        RiscvProfile::Rv32im => 31,
        RiscvProfile::Rv32ec => 9,
    };
    Reg::new(n).unwrap_or(Reg::ZERO)
}

/// `t6` (x31), the REGISTER-path array-addressing scratch. RV32E never takes the register path for a
/// value-bearing function (its pool is empty), so this stays x31; the all-spilled path uses
/// [`spilled_scratch`] instead.
fn scratch() -> Reg {
    Reg::new(31).unwrap_or(Reg::ZERO)
}

/// `t5` (x30), reserved SOLELY for reaching an address past the 12-bit `lw`/`sw` immediate: a frame
/// slot, or a word of a value type wider than 2 KB through the pointer it travels by. Nothing
/// else in this backend touches x30, which is the point: a far STORE cannot borrow its source
/// register, and picking a "probably dead" temporary at each of ~200 access sites would be a
/// per-site judgement call with a silent miscompile as the failure mode. One reserved register makes
/// the far path uniform instead.
///
/// RV32E has no x30 -- and keeps the 2047 frame cap ([`FRAME_IMM_MAX`]), so it never takes the far
/// path. That is a real limit, not an oversight: the CH32V003 has 2 KB of RAM total, so a frame
/// larger than the immediate can reach cannot arise there.
fn far_scratch() -> Reg {
    Reg::new(30).unwrap_or(Reg::ZERO)
}

/// The largest frame offset a bare `lw`/`sw` immediate reaches (12-bit signed).
const FRAME_IMM_MAX: i32 = 2047;

/// `lw rd, off(sp)`, extended past [`FRAME_IMM_MAX`]. The address is assembled in the DESTINATION
/// register, so a far load needs no scratch at all -- the same trick arm32's `slot_load` uses.
/// Byte-identical to a bare `lw` for an in-range offset, so converting every site is behaviour-free
/// for every frame that already fit. A near load of the word `rd` already holds -- the instruction
/// just emitted stored it ([`Encoder::holds_sp_slot`]) -- emits nothing.
fn slot_load(enc: &mut Encoder, rd: Reg, off: i32) {
    if (-2048..=FRAME_IMM_MAX).contains(&off) {
        if !enc.holds_sp_slot(rd, off) {
            enc.lw(rd, Reg::SP, off);
        }
        return;
    }
    enc.li(rd, off);
    enc.add(rd, rd, Reg::SP);
    enc.lw(rd, rd, 0);
}

/// `sw rs, off(sp)`, extended the same way. A store has no spare destination to borrow, so the far
/// path goes through the reserved [`far_scratch`]. Byte-identical to a bare `sw` in range.
fn slot_store(enc: &mut Encoder, rs: Reg, off: i32) {
    if (-2048..=FRAME_IMM_MAX).contains(&off) {
        enc.sw(rs, Reg::SP, off);
        return;
    }
    let far = far_scratch();
    enc.li(far, off);
    enc.add(far, far, Reg::SP);
    enc.sw(rs, far, 0);
}

/// `lbu rd, off(sp)`, extended past [`FRAME_IMM_MAX`] the way [`slot_load`] is: the address is
/// assembled in the destination register, so a far load needs no scratch. Byte-identical to a bare
/// `lbu` in range.
fn slot_load_byte(enc: &mut Encoder, rd: Reg, off: i32) {
    if (-2048..=FRAME_IMM_MAX).contains(&off) {
        enc.lbu(rd, Reg::SP, off);
        return;
    }
    enc.li(rd, off);
    enc.add(rd, rd, Reg::SP);
    enc.lbu(rd, rd, 0);
}

/// `sb rs, off(sp)`, extended past [`FRAME_IMM_MAX`] through the reserved [`far_scratch`], as
/// [`slot_store`] is. Byte-identical to a bare `sb` in range.
fn slot_store_byte(enc: &mut Encoder, rs: Reg, off: i32) {
    if (-2048..=FRAME_IMM_MAX).contains(&off) {
        enc.sb(rs, Reg::SP, off);
        return;
    }
    let far = far_scratch();
    enc.li(far, off);
    enc.add(far, far, Reg::SP);
    enc.sb(rs, far, 0);
}

/// Returns a base register and displacement for a pointer access. A displacement outside the
/// signed 12-bit range needs a temporary distinct from the base and any live store value.
fn pointer_operand(enc: &mut Encoder, base: Reg, off: i32, temp: Reg) -> (Reg, i32) {
    if (-2048..=FRAME_IMM_MAX).contains(&off) {
        return (base, off);
    }
    enc.li(temp, off);
    enc.add(temp, temp, base);
    (temp, 0)
}

/// `lw rd, off(base)` for an offset from a POINTER rather than from sp, extended past
/// [`FRAME_IMM_MAX`]: a value type wider than 2 KB is copied word by word from the address it
/// travels by. The far address is assembled in `rd`, or in [`far_scratch`] when `rd` is the base
/// itself. Byte-identical to a bare `lw` in range.
fn load_word_at(enc: &mut Encoder, rd: Reg, base: Reg, off: i32) {
    let temp = if rd == base { far_scratch() } else { rd };
    let (addr, imm) = pointer_operand(enc, base, off, temp);
    enc.lw(rd, addr, imm);
}

/// Stores a word through a pointer using the caller's temporary for a far address.
fn store_word_at(enc: &mut Encoder, rs: Reg, base: Reg, off: i32, temp: Reg) {
    let (addr, imm) = pointer_operand(enc, base, off, temp);
    enc.sw(rs, addr, imm);
}

/// Ends a block on `value`: control goes to `if_true` when it is nonzero and to `if_false`
/// otherwise. An edge to the block emitted next falls through ([`falls_through`]); for the true
/// edge that means branching on the inverse condition.
fn branch_on_nonzero(
    enc: &mut Encoder,
    value: Reg,
    from: usize,
    if_true: lamella_ir::BlockId,
    true_label: Label,
    if_false: lamella_ir::BlockId,
    false_label: Label,
) {
    if falls_through(from, if_false) {
        enc.branch(BranchCond::Ne, value, Reg::ZERO, true_label);
    } else if falls_through(from, if_true) {
        enc.branch(BranchCond::Eq, value, Reg::ZERO, false_label);
    } else {
        enc.branch(BranchCond::Ne, value, Reg::ZERO, true_label);
        enc.j(false_label);
    }
}

/// The prologue's `addi sp, sp, -frame`, extended past [`FRAME_IMM_MAX`] via [`far_scratch`]. x30 is
/// dead here by construction: the prologue runs before any value is live, and incoming arguments sit
/// in a0-a7. Only the frame SIZE reaches the stack-map record, never the prologue's length, so
/// growing this to three instructions is invisible to the collector's frame hop.
fn frame_alloc(enc: &mut Encoder, frame: usize) {
    let bytes = frame as i32;
    if bytes <= FRAME_IMM_MAX {
        enc.addi(Reg::SP, Reg::SP, -bytes);
        return;
    }
    let far = far_scratch();
    enc.li(far, bytes);
    enc.sub(Reg::SP, Reg::SP, far);
}

/// The epilogue's `addi sp, sp, +frame`, the twin of [`frame_alloc`]. x30 is dead here too -- the
/// return value is already in a0 (and a1 for a pair) by this point.
fn frame_free(enc: &mut Encoder, frame: usize) {
    let bytes = frame as i32;
    if bytes <= FRAME_IMM_MAX {
        enc.addi(Reg::SP, Reg::SP, bytes);
        return;
    }
    let far = far_scratch();
    enc.li(far, bytes);
    enc.add(Reg::SP, Reg::SP, far);
}

/// `addi rd, sp, off` -- a slot's ADDRESS (a value-type field, an sret pointer) -- extended past
/// [`FRAME_IMM_MAX`] by assembling the offset in `rd` first. No scratch, no memory access.
fn slot_addr(enc: &mut Encoder, rd: Reg, off: i32) {
    if (-2048..=FRAME_IMM_MAX).contains(&off) {
        enc.addi(rd, Reg::SP, off);
        return;
    }
    enc.li(rd, off);
    enc.add(rd, rd, Reg::SP);
}

/// The number of argument WORDS a call must pass on the STACK -- the overflow past the profile's argument
/// registers, which [`marshal_call_args`] stores into the outgoing-args area at the BOTTOM of the caller's
/// spilled frame (`sp+0..`). Mirrors that function's register packing exactly: a wide (>2-word) value-type
/// argument rides ONE register (its slot ADDRESS, by reference), an int64/f64/small-struct a register PAIR,
/// a scalar one. Returns 0 for a call that fits in registers, or for a non-call inst.
///
/// EVERY call kind is measured, each at the register index its own lowering starts marshalling from, so the
/// reservation always covers the real overflow:
///   - `Call`/`CallNative` -- from a0, unless a wide RESULT reserves a0 for the sret pointer.
///   - `CallVirtual`/`CallInterface`/`CallIndirect` -- from a0; the receiver is `args[0]` (and an indirect
///     call's target is a separate field), so no register is reserved ahead of the arguments.
///   - `InvokeDelegate` -- its args EXCLUDE the receiver: an INSTANCE target puts `this` in a0 and shifts
///     them to a1, so measure from 1, the widest case. A static target marshals from a0 and fits inside
///     that same reservation.
/// The register count comes from the PROFILE, never a literal: a new RISC-V profile changes the data, not
/// this code.
fn call_stack_words(
    inst: &Inst,
    result: ValueId,
    value_types: &[MirType],
    profile: RiscvProfile,
) -> usize {
    let (args, first) = match inst {
        Inst::Call { args, .. } | Inst::CallNative { args, .. } => {
            (args, usize::from(value_words(value_types, result) > 2))
        }
        Inst::CallVirtual { args, .. }
        | Inst::CallInterface { args, .. }
        | Inst::CallIndirect { args, .. } => (args, 0),
        Inst::InvokeDelegate { args, .. } => (args, 1),
        _ => return 0,
    };
    let regs = arg_reg_count(profile);
    let mut reg = first;
    let mut stack = 0usize;
    for &arg in args {
        let words = value_words(value_types, arg);
        let units = if words > 2 { 1 } else { words as usize };
        for _ in 0..units {
            if reg < regs {
                reg += 1;
            } else {
                stack += 1;
            }
        }
    }
    stack
}

/// True if `op` is an integer mul/div/rem -- the operations RV32E must lower to a soft-routine CALL,
/// since it has no M-extension. Add/sub, bitwise, and shifts stay native (base RV32I).
fn is_soft_int_binop(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Mul | BinOp::DivSigned | BinOp::DivUnsigned | BinOp::RemSigned | BinOp::RemUnsigned
    )
}

/// The compiler-rt soft-routine symbol for an integer mul/div/rem `op`, called `(a0, a1) -> a0`. These
/// are the standard names a `libgcc`/`compiler-builtins` (or the hand-written provider) exports.
fn soft_int_routine(op: BinOp) -> &'static str {
    match op {
        BinOp::Mul => "__mulsi3",
        BinOp::DivSigned => "__divsi3",
        BinOp::DivUnsigned => "__udivsi3",
        BinOp::RemSigned => "__modsi3",
        BinOp::RemUnsigned => "__umodsi3",
        _ => "__mulsi3",
    }
}

/// The compiler-rt soft routine for an int64 (two-word) DIV/REM `op`, called `(a0:a1, a2:a3) -> a0:a1`.
/// There is no inline 64-bit division on either profile, so these route to a call regardless of RV32IM /
/// RV32E. `None` for a non-div/rem op (int64 mul is handled separately -- inline on RV32IM, `__muldi3`
/// on RV32E; add/sub/shift/bitwise lower inline via [`emit_i64_binary`]).
fn int64_soft_routine(op: BinOp) -> Option<&'static str> {
    match op {
        BinOp::DivSigned => Some("__divdi3"),
        BinOp::DivUnsigned => Some("__udivdi3"),
        BinOp::RemSigned => Some("__moddi3"),
        BinOp::RemUnsigned => Some("__umoddi3"),
        _ => None,
    }
}

/// Whether `op` is an integer divide or remainder: the operations that raise DivideByZeroException on a
/// zero divisor.
fn is_divide_op(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::DivSigned | BinOp::DivUnsigned | BinOp::RemSigned | BinOp::RemUnsigned
    )
}

/// Emits the test an integer `div` or `rem` makes before it divides: a zero `divisor` branches to the
/// function's `DivideByZeroException` stub entry. RV32M's divide instructions do not trap -- a zero
/// divisor gives a quotient with every bit set and a remainder equal to the dividend -- and the soft
/// routines do not either, so without this a division by zero answers a number where the CLI raises
/// DivideByZeroException.
fn emit_divisor_zero_test(enc: &mut Encoder, divisor: Reg, stubs: &mut CheckStubs<Label>) {
    let zero = stubs.entry(InlineCheck::DivideByZero, || enc.new_label());
    enc.branch(BranchCond::Eq, divisor, Reg::ZERO, zero);
}

fn check_division_overflow_word(
    enc: &mut Encoder,
    dividend: Reg,
    divisor: Reg,
    scratch: Reg,
    stubs: &mut CheckStubs<Label>,
) {
    let ok = enc.new_label();
    let overflow = stubs.entry(InlineCheck::Overflow, || enc.new_label());
    enc.li(scratch, i32::MIN);
    enc.branch(BranchCond::Ne, dividend, scratch, ok);
    enc.addi(scratch, divisor, 1);
    enc.branch(BranchCond::Eq, scratch, Reg::ZERO, overflow);
    enc.bind_label(ok);
}

fn emit_division_checks32(
    enc: &mut Encoder,
    op: BinOp,
    dividend: Reg,
    divisor: Reg,
    scratch: Reg,
    stubs: &mut CheckStubs<Label>,
) {
    if is_divide_op(op) {
        emit_divisor_zero_test(enc, divisor, stubs);
        if matches!(op, BinOp::DivSigned | BinOp::RemSigned) {
            check_division_overflow_word(enc, dividend, divisor, scratch, stubs);
        }
    }
}

fn emit_division_checks64(
    enc: &mut Encoder,
    op: BinOp,
    (lhs_low, lhs_high): (Reg, Reg),
    (rhs_low, rhs_high): (Reg, Reg),
    scratch: Reg,
    stubs: &mut CheckStubs<Label>,
) {
    enc.or(scratch, rhs_low, rhs_high);
    emit_divisor_zero_test(enc, scratch, stubs);
    if matches!(op, BinOp::DivSigned | BinOp::RemSigned) {
        let ok = enc.new_label();
        enc.branch(BranchCond::Ne, lhs_low, Reg::ZERO, ok);
        enc.branch(BranchCond::Ne, rhs_low, rhs_high, ok);
        check_division_overflow_word(enc, lhs_high, rhs_low, scratch, stubs);
        enc.bind_label(ok);
    }
}

/// Whether `value` is a float (`f32`/`f64`). The RV32IM/RV32E cores have no FPU, so every float op lowers
/// to a `compiler_builtins`/libgcc soft-float CALL (the compiler-rt names, NOT ARM's `__aeabi_*`); an
/// `f32` rides one register (a0), an `f64` a register pair (a0:a1), matching the multi-word value ABI.
fn is_float(value_types: &[MirType], value: ValueId) -> bool {
    matches!(
        value_types.get(value.index()),
        Some(MirType::F32 | MirType::F64)
    )
}

/// The soft-float routine for a float ARITHMETIC `Binary`, keyed by the (float) result width; `None` when
/// the result is not a float (an integer op). `f32` -> `__addsf3`/... called `(a0, a1) -> a0`; `f64` ->
/// `__adddf3`/... called `(a0:a1, a2:a3) -> a0:a1`. A remainder is the C library's `fmod`/`fmodf`, under the
/// same calling convention: ECMA-335 4th ed III.3.55 defines a floating-point `rem` as the integer one with
/// a quotient truncated toward zero (NaN for a zero divisor or an infinite dividend, the dividend for an
/// infinite divisor), which is `fmod`'s definition, and compiler-rt has no remainder routine.
fn soft_float_arith(op: BinOp, result_ty: Option<&MirType>) -> Option<&'static str> {
    let is_f64 = matches!(result_ty, Some(MirType::F64));
    if !is_f64 && !matches!(result_ty, Some(MirType::F32)) {
        return None;
    }
    Some(match (op, is_f64) {
        (BinOp::Add, true) => "__adddf3",
        (BinOp::Sub, true) => "__subdf3",
        (BinOp::Mul, true) => "__muldf3",
        (BinOp::DivSigned | BinOp::DivUnsigned, true) => "__divdf3",
        (BinOp::Add, false) => "__addsf3",
        (BinOp::Sub, false) => "__subsf3",
        (BinOp::Mul, false) => "__mulsf3",
        (BinOp::DivSigned | BinOp::DivUnsigned, false) => "__divsf3",
        (BinOp::RemSigned | BinOp::RemUnsigned, true) => "fmod",
        (BinOp::RemSigned | BinOp::RemUnsigned, false) => "fmodf",
        _ => return None,
    })
}

/// The compiler-rt soft routine for a float CONVERSION the no-FPU core cannot do inline, with the source
/// and destination WORD counts (for the register-pair marshalling: `f64`/`i64` span a0:a1, the rest a0).
/// `None` for an integer widen/narrow, which stays inline in [`emit_convert`].
fn soft_float_convert(kind: ConvKind) -> Option<(&'static str, u32, u32)> {
    Some(match kind {
        ConvKind::IntToFloat32 => ("__floatsisf", 1, 1),
        ConvKind::IntToFloat64 => ("__floatsidf", 1, 2),
        ConvKind::UIntToFloat64 => ("__floatunsidf", 1, 2),
        ConvKind::LongToFloat64 => ("__floatdidf", 2, 2),
        ConvKind::LongToFloat32 => ("__floatdisf", 2, 1),
        ConvKind::ULongToFloat64 => ("__floatundidf", 2, 2),
        ConvKind::Float32ToInt => ("__fixsfsi", 1, 1),
        ConvKind::Float64ToInt => ("__fixdfsi", 2, 1),
        ConvKind::Float32ToLong => ("__fixsfdi", 1, 2),
        ConvKind::Float64ToLong => ("__fixdfdi", 2, 2),
        ConvKind::Float32ToUInt => ("__fixunssfsi", 1, 1),
        ConvKind::Float64ToUInt => ("__fixunsdfsi", 2, 1),
        ConvKind::Float32ToULong => ("__fixunssfdi", 1, 2),
        ConvKind::Float64ToULong => ("__fixunsdfdi", 2, 2),
        ConvKind::Float32ToFloat64 => ("__extendsfdf2", 1, 2),
        ConvKind::Float64ToFloat32 => ("__truncdfsf2", 2, 1),
        _ => return None,
    })
}

/// The compiler-rt comparison routine SUFFIX for a float `Compare`, plus the SIGNED integer test (of the
/// routine's returned int, against zero) that yields the CLI bool -- reused through [`materialize_compare`]
/// with `a0` vs `x0`. The routines are ORDERED and return `<0`/`0`/`>0`; the CLI's unordered forms
/// (`clt.un` etc.) select the opposite-sense routine and read its sign the other way -- e.g. `clt.un`
/// (a<b OR NaN) = `!(a>=b ordered)` = `__gedf2(...) < 0`. The full name is `__<suffix>df2`/`__<suffix>sf2`.
fn float_compare_plan(op: CmpOp) -> (&'static str, CmpOp) {
    match op {
        CmpOp::Eq => ("eq", CmpOp::Eq),
        CmpOp::Ne => ("ne", CmpOp::Ne),
        CmpOp::SignedLt => ("lt", CmpOp::SignedLt),
        CmpOp::SignedGt => ("gt", CmpOp::SignedGt),
        CmpOp::SignedLe => ("le", CmpOp::SignedLe),
        CmpOp::SignedGe => ("ge", CmpOp::SignedGe),
        CmpOp::UnsignedLt => ("ge", CmpOp::SignedLt),
        CmpOp::UnsignedGt => ("le", CmpOp::SignedGt),
        CmpOp::UnsignedLe => ("gt", CmpOp::SignedLe),
        CmpOp::UnsignedGe => ("lt", CmpOp::SignedGe),
    }
}

/// True if `inst` lowers to a soft-float CALL on the FPU-less RISC-V cores -- a float arithmetic `Binary`,
/// a float `Compare`, or a float `Convert`. Such a function is non-leaf (its `ra` is saved) and takes the
/// all-spilled path (which hosts the call marshalling), the same as an integer soft-routine call.
fn inst_is_softfloat_call(inst: &Inst, result: ValueId, value_types: &[MirType]) -> bool {
    match inst {
        Inst::Binary { .. } => is_float(value_types, result),
        Inst::Compare { lhs, .. } => is_float(value_types, *lhs),
        Inst::Convert { kind, .. } => soft_float_convert(*kind).is_some(),
        _ => false,
    }
}

/// Emits `product = a * b` (low 32 bits). RV32IM uses the hardware `mul`; RV32E has no M-extension, so
/// it shifts and adds INLINE (no call, so it never clobbers other live registers). The RV32E path
/// MUTATES `a` (shifted left) and `b` (shifted down to zero), so the caller must not need either after
/// -- true at the array-address helpers + the int64 cross-terms, where the operands are dead once the
/// product is formed. `product`/`a`/`b`/`tmp` must be four distinct registers.
fn emit_soft_mul32(
    enc: &mut Encoder,
    product: Reg,
    a: Reg,
    b: Reg,
    tmp: Reg,
    profile: RiscvProfile,
) {
    if !matches!(profile, RiscvProfile::Rv32ec) {
        enc.mul(product, a, b);
        return;
    }
    enc.li(product, 0);
    let top = enc.new_label();
    let skip = enc.new_label();
    let done = enc.new_label();
    enc.bind_label(top);
    enc.branch(BranchCond::Eq, b, Reg::ZERO, done);
    enc.andi(tmp, b, 1);
    enc.branch(BranchCond::Eq, tmp, Reg::ZERO, skip);
    enc.add(product, product, a);
    enc.bind_label(skip);
    enc.slli(a, a, 1);
    enc.srli(b, b, 1);
    enc.j(top);
    enc.bind_label(done);
}

/// The absolute RAM address where the module's static-field region begins -- a static field at MIR
/// byte `offset` lives at `STATIC_FIELD_BASE + offset`. Placed above the boot image (start of RAM),
/// the heap (`0x8010_0000`), and the stack (grows down from `0x8020_0000`) on the QEMU `virt` board.
/// Mirrors ARM32's fixed static base; a device build threads the linker-provided `.bss` address
/// instead.
///
/// **An unwritten static reads 0, the CIL default, because the boot image CLEARS this region before
/// it calls the entry** (`build::riscv_virt_boot_image`) -- not because of where it sits. RAM is
/// undefined at power-on, and the region's word 0 is the exception tag every call site tests.
pub(crate) const STATIC_FIELD_BASE: u32 = 0x8030_0000;

/// Marks a call relocation whose target is an EXTERNAL symbol (an `Inst::CallNative`) rather than an
/// intra-module function index, so `lower_object` maps it to an undefined symbol the linker resolves
/// from another object. The high bit, disjoint from the small function/extern indices it flags.
const EXTERN_SYMBOL_FLAG: u32 = 0x8000_0000;

/// Marks a relocation whose low bits are a TYPE HANDLE, targeting that type's canonical descriptor
/// symbol (`__lamella_typedesc_<handle>`) rather than a function. `lower_object` resolves it to the
/// descriptor's symbol index (its WORDS, via a `+vtable_bytes` addend). Bit 30, disjoint from
/// [`EXTERN_SYMBOL_FLAG`]; a type handle is a small metadata row, so it never collides.
const DESC_SYMBOL_FLAG: u32 = 0x4000_0000;

/// A `desc_relocs` target standing for a statics-region base (`__lamella_statics_<hash>`, laid by
/// the linker in the machine's RAM window). The low bits carry which region: 0 = this assembly's
/// OWN, `ordinal + 1` = the reference at that ordinal in the build's reference list, and with
/// [`TYPE_STATICS_PAYLOAD`] a constructed type's (the ARM encoding). Matched by TOP BYTE, which no other target can wear: an `EXTERN_SYMBOL_FLAG` /
/// `DESC_SYMBOL_FLAG` target's own flag bit puts it far above, and a plain function index far
/// below.
const STATICS_BASE_SYMBOL_FLAG: u32 = 0x1000_0000;
/// The reference-ordinal capacity of [`STATICS_BASE_SYMBOL_FLAG`]'s payload -- matching the ARM
/// encoding's, and asserted loud at the emission site rather than silently aliasing a region.
const STATICS_MAX_REFERENCES: u8 = 16;
/// The ONE VES-global in-flight-exception word (`__lamella_eh_tag` = the entry region's word 0):
/// every assembly's throw/catch names the SAME symbol, which is what keeps a library throw
/// visible to a program catch. Exact-equality target (no payload).
const EH_TAG_SYMBOL_FLAG: u32 = 0x0800_0000;

/// One emitted descriptor SYMBOL on the object path: `(type handle, its vtable-start byte offset, its
/// total byte size, its vtable byte size)`. The symbol value is the vtable start (so it spans
/// vtable+words+itable and `--gc-sections` copies the whole descriptor + follows its relocations); a
/// reference to the descriptor resolves to the WORDS = symbol + vtable_bytes.
type DescSym = (u32, u32, u32, u32);

/// One descriptor `R_LAMELLA_REL_DESC` relocation on the object path: `(site byte offset, target, signed
/// addend)`. The target is a plain function index, an `EXTERN_SYMBOL_FLAG`-tagged extern (an inherited
/// library virtual), or a `DESC_SYMBOL_FLAG`-tagged type handle (a base_ptr chain link); the addend pins
/// the slot to its descriptor so `S + A - P` reduces to `entry - type_desc`.
type DescReloc = (u32, u32, i32);

/// Where an allocation's `lamella_gc_alloc(payload_size [a0], &TypeDesc [a1]) -> payload* [a0]` call
/// resolves. The allocator writes the descriptor pointer at `payload-4` for every object, as on ARM, so
/// the emitted code asks for the payload alone and keeps the pointer it gets back. The flat image calls
/// a FIXED absolute address (an allocator baked into the image); the relocatable object calls an
/// EXTERN symbol the linker resolves against the object that provides the allocator. `None` means no
/// allocator is wired, so an allocation is rejected (loud).
#[derive(Clone, Copy)]
enum AllocSite {
    /// No allocator wired: an `Alloc`/`AllocArray`/`AllocArray2D` is `Unsupported`.
    None,
    /// Flat path: call the runtime allocator at this fixed absolute address.
    Address(u32),
    /// Object path: call the `lamella_gc_alloc` extern at this interned symbol index (an
    /// `R_RISCV_CALL_PLT` the linker resolves) -- like an `Inst::CallNative` target.
    Extern(u32),
}

/// Interns `name` into the module's extern-symbol table, returning its index (deduplicating a repeat).
/// The first DISPATCHED call in `func` whose result is a value type wider than the two registers a
/// result comes back in, named in CIL terms -- or `None`, which is every function today.
///
/// `Call` and `CallNative` implement the sret convention ([`emit_sret_arg`]: a0 = &result, arguments
/// marshalled from a1); `CallVirtual`, `CallInterface`, `CallIndirect` and `InvokeDelegate` do not,
/// because a0 already carries the receiver or the dispatch target. Emitting one anyway stores a0:a1
/// into a wider slot and leaves the rest of it stale -- see
/// [`LowerError::BigStructResultUnsupported`]. A program build refuses; a library build stubs the
/// method and reports it, which is this backend's existing contract for a method it cannot lower.
fn big_struct_result_without_sret(func: &Function) -> Option<&'static str> {
    func.blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find_map(|(result, inst)| {
            if value_words(&func.value_types, *result) <= 2 {
                return None;
            }
            if !matches!(func.value_type(*result), Some(MirType::ValueType { .. })) {
                return None;
            }
            match inst {
                Inst::CallVirtual { .. } => Some("callvirt"),
                Inst::CallInterface { .. } => Some("interface call"),
                Inst::CallIndirect { .. } => Some("calli"),
                Inst::InvokeDelegate { .. } => Some("delegate invoke"),
                _ => None,
            }
        })
}

/// The RISC-V twin of the ARM backend's helper: a `CallNative { symbol: i }` names `externs[i]`.
fn intern_extern(externs: &mut Vec<alloc::string::String>, name: &str) -> u32 {
    if let Some(i) = externs.iter().position(|s| s == name) {
        i as u32
    } else {
        externs.push(name.into());
        (externs.len() - 1) as u32
    }
}

/// Does the function contain a heap allocation (so the object path must wire `lamella_gc_alloc`, and
/// the spilled frame must save `ra` for the call)?
fn func_allocates(func: &Function) -> bool {
    func.blocks.iter().any(|b| {
        b.insts.iter().any(|(_, i)| {
            matches!(
                i,
                Inst::Alloc { .. }
                    | Inst::AllocLike { .. }
                    | Inst::AllocDescribed { .. }
                    | Inst::AllocArray { .. }
                    | Inst::AllocArray2D { .. }
                    | Inst::AllocArrayMD { .. }
            )
        })
    })
}

/// Rewrites each `Inst::PInvoke { import, args }` to an `Inst::CallNative { symbol, args }`, interning
/// the import name into `externs` -- the object path resolves a P/Invoke through the linker exactly as
/// it resolves a `CallNative` (the ARM `lower_runtime_calls` PInvoke arm, RISC-V side). Marshalling
/// P/Invokes (`str_to_native`/`frame_end`) are ordinary imports the same rewrite interns.
fn rewrite_pinvoke(func: &Function, externs: &mut Vec<alloc::string::String>) -> Function {
    let mut func = func.clone();
    for block in &mut func.blocks {
        for (_, inst) in &mut block.insts {
            if let Inst::PInvoke { import, args } = inst {
                let symbol = intern_extern(externs, import);
                *inst = Inst::CallNative {
                    symbol,
                    args: core::mem::take(args),
                };
            }
        }
    }
    func
}

fn clamp_rectangular_count(enc: &mut Encoder, count: Reg, rank: usize, element_size: u32) {
    let fits = enc.new_label();
    enc.li(Reg::T1, crate::cil::max_rectangular_count(rank, element_size) as i32);
    enc.branch(BranchCond::GeU, Reg::T1, count, fits);
    enc.mv(count, Reg::T1);
    enc.bind_label(fits);
}

/// Emits the `lamella_gc_alloc` call (a0 = the payload size and a1 = &TypeDesc, both set by the
/// caller; the object comes back in a0 with its header already written). The flat path calls the fixed
/// runtime address via a scratch register; the object path emits an `R_RISCV_CALL_PLT` to the interned
/// extern (like [`emit_call`] of a `CallNative`). No allocator wired is a loud `Unsupported`.
fn emit_alloc_call(
    enc: &mut Encoder,
    alloc: AllocSite,
    func_labels: &[Label],
    relocs: &mut Vec<(u32, u32)>,
    relocate: bool,
    stubs: &mut CheckStubs<Label>,
    exhausted: Option<Label>,
) -> Result<(), LowerError> {
    match alloc {
        AllocSite::None => Err(LowerError::Unsupported),
        AllocSite::Address(addr) => {
            enc.li(Reg::T0, addr as i32);
            enc.jalr(Reg::RA, Reg::T0, 0);
            Ok(())
        }
        AllocSite::Extern(symbol) => emit_call(
            enc,
            func_labels,
            relocs,
            relocate,
            EXTERN_SYMBOL_FLAG | symbol,
        ),
    }?;
    check_allocation_result(enc, stubs, exhausted);
    Ok(())
}

fn check_allocation_result(enc: &mut Encoder, stubs: &mut CheckStubs<Label>, exhausted: Option<Label>) {
    let failed = exhausted.unwrap_or_else(|| stubs.entry(InlineCheck::OutOfMemory, || enc.new_label()));
    let allocated = enc.new_label();
    enc.branch(BranchCond::Ne, Reg::A0, Reg::ZERO, allocated);
    enc.j(failed);
    enc.bind_label(allocated);
}

/// Lowers a single [`Function`] to RV32IM machine code -- a one-function module.
pub fn lower(func: &Function) -> Result<Vec<u8>, LowerError> {
    lower_module(core::slice::from_ref(func))
}

/// Lowers a module of [`Function`]s to RV32IM machine code with the calling convention: each
/// function gets an entry label, a `Call` jumps to it (`jal`), arguments pass in a0-a7 and the
/// result returns in a0. Module order fixes call indices -- function 0 is the entry. Values live
/// in callee-saved registers so they survive a call; each function saves the ones it uses.
pub fn lower_module(funcs: &[Function]) -> Result<Vec<u8>, LowerError> {
    lower_module_inner(funcs, None, &[], RiscvProfile::Rv32im)
}

/// As [`lower_module`], but for a chosen register [`RiscvProfile`] -- e.g. `Rv32ec` restricts the output
/// to the CH32V003's x0-x15 and lowers scalar i32 mul/div/rem to soft-routine calls. A self-contained
/// flat image (no GC).
pub fn lower_module_profile(
    funcs: &[Function],
    profile: RiscvProfile,
) -> Result<Vec<u8>, LowerError> {
    lower_module_inner(funcs, None, &[], profile)
}

/// As [`lower_module`], but with the garbage-collected allocator threaded: `Alloc` lowers to a
/// `lamella_gc_alloc(payload_size [a0], &TypeDesc [a1]) -> payload* [a0]` call at `alloc_addr`, whose
/// allocator writes each object's header, and each function's emitted TypeDescs follow its code
/// (addressed PC-relatively via `la`).
pub fn lower_module_gc(funcs: &[Function], alloc_addr: u32) -> Result<Vec<u8>, LowerError> {
    lower_module_gc_with_descriptors(funcs, alloc_addr, &[])
}


/// As [`lower_module_gc`], but also threading the per-type descriptors, so a virtual type's descriptor
/// lays its vtable and `CallVirtual` dispatches through the descriptor pointer the allocator wrote at
/// `obj-4`.
pub fn lower_module_gc_with_descriptors(
    funcs: &[Function],
    alloc_addr: u32,
    descriptors: &[TypeMeta],
) -> Result<Vec<u8>, LowerError> {
    lower_module_inner(funcs, Some(alloc_addr), descriptors, RiscvProfile::Rv32im)
}

fn lower_module_inner(
    funcs: &[Function],
    alloc_addr: Option<u32>,
    descriptors: &[TypeMeta],
    profile: RiscvProfile,
) -> Result<Vec<u8>, LowerError> {
    let alloc = match alloc_addr {
        Some(addr) => AllocSite::Address(addr),
        None => AllocSite::None,
    };
    lower_module_to_image(
        funcs,
        alloc,
        descriptors,
        &mut Vec::new(),
        profile,
        false,
        false,
        None,
        None,
        None,
        &Default::default(),
        None,
        &[],
    )
        .map(|(bytes, ..)| bytes)
}

/// A library build's stub report: each function the build emitted as a bare `ret` instead of a body,
/// as `(function index, the lowering error that forced it)` -- the RISC-V twin of arm32's
/// [`crate::arm32::LibraryStubReport`].
///
/// The tolerant library path stubs an un-lowerable method so one gap does not sink the whole corlib,
/// and a bare `ret` RETURNS ITS FIRST ARGUMENT -- a silently truthy no-op, not a crash. Without this
/// list that demotion is invisible: it is exactly how the string markers stayed unlowered on the
/// RISC-V object path unnoticed. Empty for a program (non-tolerant), where a failure stays fatal.
pub type LibraryStubReport = alloc::vec::Vec<(usize, LowerError)>;

/// A lowered module: the code bytes, each function's entry offset, the call relocations as `(auipc
/// offset, callee index)` pairs, the object path's type-descriptor symbols + their
/// `R_LAMELLA_REL_DESC` relocations (both empty on the flat, non-relocatable path), each function's
/// `.lamella_stackmaps` METHOD_SLOTS record material (`None` = a leaf or a stub -- never observed
/// mid-walk, no record), and the tolerant path's [`LibraryStubReport`].
/// Per method, `(its code offset within the object, its native-offset -> CIL-offset rows)` -- the
/// RISC-V twin of [`crate::arm32::MethodLineTables`], carrying raw rows because this target has no
/// `LineTable` newtype of its own.
pub type MethodLineTables = Vec<(u32, Vec<(u32, u32)>)>;

#[derive(Default)]
struct LiteralLayout {
    // Each span starts at the optional object header and includes the payload.
    spans: Vec<(u32, u32)>,
    // A method holds one relative word per literal it uses.
    sites: Vec<(u32, usize)>,
}

type LoweredModule = (
    Vec<u8>,
    Vec<u32>,
    Vec<(u32, u32)>,
    Vec<DescSym>,
    Vec<DescReloc>,
    Vec<DescReloc>,
    Vec<DescReloc>,
    Vec<Option<MethodRecordInfo>>,
    LibraryStubReport,
    Vec<Vec<(u32, u32)>>,
    Option<u32>,
    // The last function ends before the shared literals and descriptors.
    u32,
    Vec<FrameFacts>,
    LiteralLayout,
);

/// One function's `.lamella_stackmaps` METHOD_SLOTS record material (the shared format in
/// [`crate::stackmaps`]): the fixed frame-hop constants its ONE prologue establishes, and its
/// liveness-free root rows. The RISC-V frame is a single `addi sp, sp, -frame` (no push list), so
/// `frame_words` is the whole frame and `ret_ra_word` is the saved-`ra` slot's word offset --
/// `ra_off/4` on the spilled path, 0 on the register path (`ra` is stored first there).
struct MethodRecordInfo {
    /// SP delta from the stopped SP to the caller's SP, in words (`frame / 4`).
    frame_words: u16,
    /// Word offset from the stopped SP of the saved return address.
    ret_ra_word: u16,
    /// Root rows, `slot word offset | kind << 14`. Empty on the register path: the routing gate
    /// ([`crate::regalloc::Liveness::any_ref_live_across_safepoint`]) proves such a frame holds no
    /// live reference at any PC a walk can observe, so its record only carries the hop past it.
    roots: Vec<u16>,
}

/// What one function's code does to its frame, recorded as its prologue and each of its epilogues
/// are emitted: each change at the position of the first instruction it holds for. The function's
/// `.debug_frame` entry is built from it.
///
/// The positions are taken with `position()` while emitting, so once branch relaxation has run they
/// are carried through [`lamella_asm_riscv32::shift_position`], as the line rows are. Recording
/// binds no label, because binding one makes the encoder forget its last stack store, which the
/// next reload of that slot is elided against, so a label could change the code.
#[derive(Debug, Default)]
struct FrameFacts {
    /// The frame the prologue built, in bytes.
    frame: u32,
    /// Each register the prologue saved, with its slot's distance from the caller's stack pointer.
    saves: Vec<(u8, i32)>,
    /// Where the caller's stack pointer is after each instruction that moved it: `(position, bytes
    /// above the stack pointer)`.
    transitions: Vec<(u32, u32)>,
    /// Each save and restore, at the position it takes effect.
    rules: Vec<(u32, crate::dwarf::RegisterChange)>,
}

impl FrameFacts {
    /// The prologue's `frame_alloc` has just been emitted.
    fn allocated(&mut self, enc: &Encoder, frame: usize) {
        self.frame = frame as u32;
        self.transitions.push((enc.position(), self.frame));
    }

    /// The prologue has just stored `register`, which still holds the caller's value, `offset` bytes
    /// above the stack pointer.
    fn saved(&mut self, enc: &Encoder, register: Reg, offset: i32) {
        let (register, offset) = (register.number(), offset - self.frame as i32);
        self.saves.push((register, offset));
        self.rules
            .push((enc.position(), crate::dwarf::RegisterChange::Saved { register, offset }));
    }

    /// An epilogue's `frame_free` has just been emitted, after the epilogue reloaded every saved
    /// register: the stack pointer is the caller's again, and each register holds the caller's
    /// value. Its slot now lies below the stack pointer, where no frame is.
    fn freed(&mut self, enc: &Encoder) {
        let at = enc.position();
        self.transitions.push((at, 0));
        self.rules.extend(
            self.saves
                .iter()
                .map(|&(register, _)| (at, crate::dwarf::RegisterChange::Restored { register })),
        );
    }

    /// A `ret` has just been emitted. The code after it belongs to another path, which still has the
    /// frame the prologue built and every save it made.
    fn returned(&mut self, enc: &Encoder) {
        if self.frame == 0 {
            return;
        }
        let at = enc.position();
        self.transitions.push((at, self.frame));
        self.rules.extend(self.saves.iter().map(|&(register, offset)| {
            (at, crate::dwarf::RegisterChange::Saved { register, offset })
        }));
    }

    /// Carries every position through the insertions branch relaxation made.
    fn shift(&mut self, shifts: &[(u32, u32)]) {
        for (at, _) in &mut self.transitions {
            *at = lamella_asm_riscv32::shift_position(shifts, *at);
        }
        for (at, _) in &mut self.rules {
            *at = lamella_asm_riscv32::shift_position(shifts, *at);
        }
    }

    /// The function's frame description, with its positions made relative to its entry at `start`.
    fn function_frame(&self, start: u32, code_size: u32) -> crate::dwarf::FunctionFrame {
        crate::dwarf::FunctionFrame {
            code_size,
            transitions: self.transitions.iter().map(|&(at, cfa)| (at - start, cfa)).collect(),
            saved: Vec::new(),
            rules: self.rules.iter().map(|&(at, change)| (at - start, change)).collect(),
        }
    }
}

/// One emitted type descriptor for an allocated reference type. The vtable is laid BEFORE the
/// descriptor (slot k at `desc - 4 - k*4`) as `func - desc` diffs; the `words` are the fixed header
/// `[payload, nrefs, tag, base_ptr]` plus ref_offsets; the itable is laid AFTER as `[count, (tag,
/// method diff)...]`. So `CallVirtual` reads a vtable slot, `CallInterface` searches the itable, and
/// the fixed `nrefs@4` lets dispatch find the itable at `desc + 16 + nrefs*4`. A vtable/itable method
/// is `Some(module function index)` or `None` (an unresolvable inherited implementation).
struct DescEmit {
    label: Label,
    vtable: Vec<Option<u32>>,
    words: Vec<u32>,
    itable: Vec<(u32, Option<u32>)>,
    /// The immediate in-program base type's handle (`None` for an array/element descriptor or a type
    /// whose base leaves this image). Lays the base_ptr@12 word as a `func`-style diff to the base's
    /// descriptor -- the relative step a `CastClassScan` adds to walk the base chain.
    base: Option<TypeHandle>,
    /// For an ARRAY descriptor, the ELEMENT type's handle: lays element_desc@16 the same way word 3
    /// lays the base, so `desc + word` reaches the element type's descriptor WORDS. `None` for a
    /// class descriptor, and for an array whose element names no descriptor that can be read for a
    /// payload size -- the word is then 0, which means ABSENT.
    element: Option<TypeHandle>,
}

/// The fixed descriptor header word count (`[payload, nrefs, tag, base_ptr]`); ref_offsets and then
/// the itable follow. `nrefs` sits at word 1 so dispatch computes the itable offset from it.
const DESC_HEADER_WORDS: u32 = 4;

/// A function's emitted type descriptors, one per allocated reference type.
type TypeDescs = Vec<DescEmit>;

/// Lowers a module and also reports each function's byte offset in the image (its entry point) --
/// the basis for the symbol table when emitting a relocatable object.
#[allow(clippy::too_many_arguments)]
fn lower_module_to_image(
    funcs: &[Function],
    alloc: AllocSite,
    descriptors: &[TypeMeta],
    externs: &mut Vec<alloc::string::String>,
    profile: RiscvProfile,
    relocate: bool,
    tolerant: bool,
    debug: Option<&crate::debugmap::ObjectDebug>,
    string_handle: Option<u32>,
    type_handle: Option<u32>,
    records: &crate::build::reflection::Records,
    task_dispatch: Option<usize>,
    async_steps: &[usize],
) -> Result<LoweredModule, LowerError> {
    let mut program = funcs.to_vec();
    if !relocate {
        crate::stringgen::lower_string_equals(&mut program);
        crate::stringgen::lower_string_concat(&mut program, None);
        crate::stringgen::lower_int_to_string(&mut program, None);
        crate::build::lower_array_store_type_tests(&mut program);
    }
    let funcs: &[Function] = &program;
    if !tolerant {
        for func in funcs {
            if let Err(errors) = lamella_ir::verify(func) {
                return Err(LowerError::NotWellFormed { errors });
            }
        }
    }
    let mut enc = Encoder::new();
    let func_labels: Vec<Label> = (0..funcs.len()).map(|_| enc.new_label()).collect();
    let mut offsets: Vec<u32> = Vec::with_capacity(funcs.len());
    let mut call_relocs: Vec<(u32, u32)> = Vec::new();
    let mut desc_relocs: Vec<DescReloc> = Vec::new();
    let mut abs_desc_relocs: Vec<DescReloc> = Vec::new();
    let mut if_kept_desc_relocs: Vec<DescReloc> = Vec::new();
    let string_header: Option<u32> = string_handle.filter(|_| relocate);
    let mut literals = LiteralPool::new();
    let mut literal_layout = LiteralLayout::default();
    let mut type_descs: TypeDescs = Vec::new();
    let mut type_desc_labels: Vec<(TypeHandle, Label)> = Vec::new();
    let mut method_records: Vec<Option<MethodRecordInfo>> = Vec::with_capacity(funcs.len());
    let mut stub_report: LibraryStubReport = Vec::new();
    let mut method_lines: Vec<Vec<(u32, u32)>> = Vec::with_capacity(funcs.len());
    let mut method_frames: Vec<FrameFacts> = Vec::with_capacity(funcs.len());
    for (index, func) in funcs.iter().enumerate() {
        enc.bind_label(func_labels[index]);
        let mut frame = FrameFacts::default();
        offsets.push(enc.position());
        let share_slots = debug.is_none() && async_steps.contains(&index);
        if task_dispatch == Some(index) {
            crate::task_callbacks::riscv(&mut enc);
        }
        let source_map = debug
            .and_then(|d| d.source_maps.get(index))
            .map(|m| m.rows.as_slice())
            .unwrap_or(&[]);
        let mut lines: Vec<(u32, u32)> = Vec::new();
        if tolerant {
            let mut scratch = Encoder::new();
            let scratch_labels: Vec<Label> =
                (0..funcs.len()).map(|_| scratch.new_label()).collect();
            scratch.bind_label(scratch_labels[index]);
            let mut s_descs: TypeDescs = Vec::new();
            let mut s_desc_labels: Vec<(TypeHandle, Label)> = Vec::new();
            let mut s_call_relocs: Vec<(u32, u32)> = Vec::new();
            let mut s_desc_relocs: Vec<DescReloc> = Vec::new();
            let mut s_externs = externs.clone();
            let lowered = if let Err(errors) = lamella_ir::verify(func) {
                Err(LowerError::NotWellFormed { errors })
            } else {
                lower_function(
                    &mut scratch,
                    func,
                    &scratch_labels,
                    alloc,
                    descriptors,
                    &mut s_descs,
                    &mut s_desc_labels,
                    &mut s_externs,
                    profile,
                    &mut s_call_relocs,
                    &mut s_desc_relocs,
                    &mut LiteralPool::new(),
                    &mut Vec::new(),
                    relocate,
                    share_slots,
                    source_map,
                    &mut Vec::new(),
                    &mut FrameFacts::default(),
                )
                .map(|_| ())
            };
            if let Err(error) = lowered {
                stub_report.push((index, error));
                enc.ret();
                method_records.push(None);
            } else {
                method_records.push(
                    lower_function(
                        &mut enc,
                        func,
                        &func_labels,
                        alloc,
                        descriptors,
                        &mut type_descs,
                        &mut type_desc_labels,
                        externs,
                        profile,
                        &mut call_relocs,
                        &mut desc_relocs,
                        &mut literals,
                        &mut literal_layout.sites,
                        relocate,
                        share_slots,
                        source_map,
                        &mut lines,
                        &mut frame,
                    )
                    .expect("a method that lowered in the dry run lowers for real"),
                );
            }
        } else {
            method_records.push(lower_function(
                &mut enc,
                func,
                &func_labels,
                alloc,
                descriptors,
                &mut type_descs,
                &mut type_desc_labels,
                externs,
                profile,
                &mut call_relocs,
                &mut desc_relocs,
                &mut literals,
                &mut literal_layout.sites,
                relocate,
                share_slots,
                source_map,
                &mut lines,
                &mut frame,
            )?);
        }
        method_lines.push(lines);
        method_frames.push(frame);
    }
    let mut code_end = enc.position();
    // Put the objects outside every method's extent. The linker can then
    // discard the first caller without losing a string another method uses.
    for (label, bytes) in literals.into_blobs() {
        let start = enc.position();
        if let Some(handle) = string_header {
            abs_desc_relocs.push((start, DESC_SYMBOL_FLAG | handle, 0));
            enc.emit_word(0);
        }
        enc.bind_label(label);
        enc.emit_bytes(&bytes);
        while !enc.position().is_multiple_of(4) {
            enc.emit_bytes(&[0]);
        }
        if relocate {
            literal_layout.spans.push((start, enc.position() - start));
        }
    }
    let names_want_header = !cfg!(feature = "strip-type-names")
        && descriptors.iter().any(|m| m.full_name.is_some());
    let lays_ambient_word = relocate && !tolerant;
    if let Some(handle) = string_header
        .filter(|_| !abs_desc_relocs.is_empty() || names_want_header || lays_ambient_word)
    {
        let handle = TypeHandle(handle);
        if !type_desc_labels.iter().any(|(h, _)| *h == handle) {
            if let Some(words) = descriptors
                .iter()
                .find(|m| m.handle == handle)
                .and_then(|m| m.words.as_deref())
            {
                let label = enc.new_label();
                type_descs.push(DescEmit {
                    label,
                    vtable: descriptor_vtable(descriptors, handle, externs),
                    words: words.to_vec(),
                    itable: descriptor_itable(descriptors, handle, externs),
                    base: descriptors.iter().find(|m| m.handle == handle).and_then(TypeMeta::descriptor_link),
                    element: None,
                });
                type_desc_labels.push((handle, label));
            }
        }
    }
    for &handle in &records.handles {
        descriptor_label(&mut enc, handle, descriptors, 0, &[], &mut type_descs, &mut type_desc_labels, externs);
    }
    let type_handle = type_handle.filter(|_| relocate && !descriptors.is_empty()).and_then(|handle| {
        let handle = TypeHandle(handle);
        if !type_desc_labels.iter().any(|(h, _)| *h == handle) {
            let words = descriptors
                .iter()
                .find(|m| m.handle == handle)
                .and_then(|m| m.words.as_deref())?;
            let label = enc.new_label();
            type_descs.push(DescEmit {
                label,
                vtable: descriptor_vtable(descriptors, handle, externs),
                words: words.to_vec(),
                itable: descriptor_itable(descriptors, handle, externs),
                base: descriptors.iter().find(|m| m.handle == handle).and_then(TypeMeta::descriptor_link),
                element: None,
            });
            type_desc_labels.push((handle, label));
        }
        Some(handle.0)
    });
    if lays_ambient_word && string_header.is_none() && !descriptors.is_empty() {
        if let Some(seam) = STRING_ALLOCATING_SEAMS
            .iter()
            .find(|name| externs.iter().any(|e| e == *name))
        {
            return Err(LowerError::StringSeamWithoutDescriptor {
                seam: (*seam).into(),
            });
        }
    }
    // The program supplies the descriptor word for all libraries.
    let mut string_typedesc_position = lays_ambient_word.then(|| {
        debug_assert_eq!(
            enc.position() % 4,
            0,
            "the ambient descriptor word must be word-aligned for the archive's `lw` to read it"
        );
        let at = enc.position();
        match string_header {
            Some(handle) => {
                abs_desc_relocs.push((at, DESC_SYMBOL_FLAG | handle, 0));
                enc.emit_word(0);
            }
            None => enc.emit_word(0),
        }
        at
    });
    if tolerant {
        for meta in descriptors {
            let Some(words) = meta.words.as_deref().filter(|_| meta.exported && !meta.laid_by_owner) else {
                continue;
            };
            let vtable = descriptor_vtable(descriptors, meta.handle, externs);
            let itable = descriptor_itable(descriptors, meta.handle, externs);
            let words = words.to_vec();
            match type_desc_labels.iter().position(|(h, _)| *h == meta.handle) {
                Some(idx) => {
                    type_descs[idx] = DescEmit {
                        label: type_desc_labels[idx].1,
                        vtable,
                        words,
                        itable,
                        base: meta.base,
                        element: None,
                    };
                }
                None => {
                    let label = enc.new_label();
                    type_descs.push(DescEmit {
                        label,
                        vtable,
                        words,
                        itable,
                        base: meta.base,
                        element: None,
                    });
                    type_desc_labels.push((meta.handle, label));
                }
            }
        }
    }
    lay_base_chains(&mut enc, descriptors, &mut type_descs, &mut type_desc_labels, externs, relocate);
    let mut arrayi = 0;
    while arrayi < type_descs.len() {
        if type_descs[arrayi].element.is_none() {
            type_descs[arrayi].element = records.array_element(type_desc_labels[arrayi].0);
        }
        let Some(element) = type_descs[arrayi].element else {
            arrayi += 1;
            continue;
        };
        // The element of a reflected array is never used for its stride.
        let needs_layout = !crate::resolver::is_reflected_array(type_desc_labels[arrayi].0)
            && type_descs[arrayi].words.get(1) != Some(&crate::resolver::ELEMENT_KIND_REFERENCE);
        let laid = |labels: &[(TypeHandle, Label)]| labels.iter().position(|(h, _)| *h == element);
        if laid(&type_desc_labels).is_none()
            && crate::resolver::reference_handle_parts(element).is_none()
        {
            let meta = descriptors.iter().find(|d| d.handle == element);
            match meta.and_then(|m| m.words.as_deref()) {
                Some(words) => {
                    let label = enc.new_label();
                    type_descs.push(DescEmit {
                        label,
                        vtable: descriptor_vtable(descriptors, element, externs),
                        words: words.to_vec(),
                        itable: descriptor_itable(descriptors, element, externs),
                        base: meta.and_then(TypeMeta::descriptor_link),
                        element: None,
                    });
                    type_desc_labels.push((element, label));
                }
                None if !needs_layout => {
                    let label = enc.new_label();
                    type_descs.push(DescEmit {
                        label,
                        vtable: Vec::new(),
                        words: alloc::vec![0, 0, descriptor_tag(descriptors, element), 0],
                        itable: Vec::new(),
                        base: meta.and_then(TypeMeta::descriptor_link),
                        element: None,
                    });
                    type_desc_labels.push((element, label));
                }
                None => type_descs[arrayi].element = None,
            }
        }
        if needs_layout {
            if let Some(pos) = laid(&type_desc_labels) {
                if type_descs[pos].words.first().copied().unwrap_or(0) == 0 {
                    type_descs[arrayi].element = None;
                }
            }
        }
        arrayi += 1;
    }
    let type_names = !cfg!(feature = "strip-type-names");
    let name_header: Option<u32> = relocate.then_some(string_handle).flatten();
    let mut desc_syms = emit_descriptors(
        &mut enc,
        &type_descs,
        &type_desc_labels,
        &func_labels,
        DescEmitCtx {
            descriptors,
            records,
            relocate,
            desc_relocs: &mut desc_relocs,
            abs_desc_relocs: &mut abs_desc_relocs,
            if_kept_desc_relocs: &mut if_kept_desc_relocs,
            type_names,
            string_header: name_header,
            type_header: relocate.then_some(type_handle).flatten(),
        },
    );
    let assembled = enc
        .finish()
        .map_err(|e| match e {
            lamella_asm_riscv32::AssembleError::BranchOutOfRange { at, offset, limit } => {
                LowerError::CodeTooLarge { at, offset, limit }
            }
            lamella_asm_riscv32::AssembleError::UnboundLabel(_) => LowerError::CodeTooLarge {
                at: 0,
                offset: 0,
                limit: 0,
            },
            lamella_asm_riscv32::AssembleError::ImmediateOutOfRange { at, imm } => {
                LowerError::ImmediateOutOfRange { at, imm }
            }
        })?;
    let shifts = &assembled.shifts;
    let bytes = assembled.bytes;
    if !shifts.is_empty() {
        for off in &mut offsets {
            *off = lamella_asm_riscv32::shift_position(shifts, *off);
        }
        for (at, _) in &mut call_relocs {
            *at = lamella_asm_riscv32::shift_position(shifts, *at);
        }
        for (at, _) in &mut literal_layout.sites {
            *at = lamella_asm_riscv32::shift_position(shifts, *at);
        }
        for (start, _) in &mut literal_layout.spans {
            *start = lamella_asm_riscv32::shift_position(shifts, *start);
        }
        for (_, vtable_start, _, _) in &mut desc_syms {
            *vtable_start = lamella_asm_riscv32::shift_position(shifts, *vtable_start);
        }
        for (at, _, _) in &mut desc_relocs {
            *at = lamella_asm_riscv32::shift_position(shifts, *at);
        }
        for (at, _, _) in &mut abs_desc_relocs {
            *at = lamella_asm_riscv32::shift_position(shifts, *at);
        }
        for (at, _, _) in &mut if_kept_desc_relocs {
            *at = lamella_asm_riscv32::shift_position(shifts, *at);
        }
        for lines in &mut method_lines {
            for (at, _) in lines.iter_mut() {
                *at = lamella_asm_riscv32::shift_position(shifts, *at);
            }
        }
        for frame in &mut method_frames {
            frame.shift(shifts);
        }
        if let Some(at) = &mut string_typedesc_position {
            *at = lamella_asm_riscv32::shift_position(shifts, *at);
        }
        code_end = lamella_asm_riscv32::shift_position(shifts, code_end);
    }
    Ok((
        bytes,
        offsets,
        call_relocs,
        desc_syms,
        desc_relocs,
        abs_desc_relocs,
        if_kept_desc_relocs,
        method_records,
        stub_report,
        method_lines,
        string_typedesc_position,
        code_end,
        method_frames,
        literal_layout,
    ))
}

/// Lowers a module into an ELF32 relocatable object: each function becomes a global `STT_FUNC`
/// symbol (named by `names[i]`) at its entry offset, and every call becomes an `R_RISCV_CALL_PLT`
/// relocation to the callee's symbol -- so a linker (ours or another) resolves them and can see the
/// call graph for `--gc-sections`. `names` must have one entry per function in `funcs`.
///
/// The object path resolves the runtime seams through the linker: a `PInvoke` is rewritten to a
/// `CallNative` of its import name, a heap allocation calls the `lamella_gc_alloc` extern, and each such
/// name (plus any the caller passes in `externs`, whose indices lead so a hand-built `CallNative` still
/// names them) becomes an UNDEFINED symbol. `externs` may be `&[]`; the pass discovers the rest.
///
/// `descriptors` are the per-type vtables/itables (the resolver's `type_descriptors()`). Each type gets
/// ONE canonical `__lamella_typedesc_<handle>` symbol laid after the function code, its vtable/itable/
/// base_ptr slots emitted as `R_LAMELLA_REL_DESC` relocations the linker resolves -- so a slot can point
/// ACROSS the link at an inherited library virtual, and `--gc-sections` keeps/drops each descriptor by
/// reachability. An `Alloc`/`TypeDescAddr` reaches its descriptor through a per-function REL_DESC pool
/// word (`emit_desc_words_addr`), not a bare `la`, so the collector follows the Alloc -> descriptor edge.
/// Thus a dispatched/cast type's `Alloc` hands the allocator the descriptor it writes at `obj-4`, and
/// `CallVirtual`/`CallInterface`/`castclass` work over the link AND survive a gc re-layout. Pass `&[]`
/// for no dispatch.
pub fn lower_object(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
) -> Result<Vec<u8>, LowerError> {
    lower_object_profile(funcs, names, externs, descriptors, RiscvProfile::Rv32im)
}

/// As [`lower_object`], but for a chosen register [`RiscvProfile`]. `Rv32ec` restricts every function to
/// the CH32V003's x0-x15 (empty allocatable pool -> all-spilled path, `s1` scratch, a0-a5 arguments) and
/// lowers scalar i32 mul/div/rem to soft-routine calls -- the CH32V003 register and instruction model.
pub fn lower_object_profile(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
    profile: RiscvProfile,
) -> Result<Vec<u8>, LowerError> {
    lower_object_relocatable(
        funcs,
        names,
        externs,
        descriptors,
        None,
        &[],
        &DescQualifiers::default(),
        profile,
        false,
        None,
    )
    .map(|(bytes, ..)| bytes)
}

/// As [`lower_object_profile_statics`], but the object also CARRIES DWARF for its own code -- the
/// RISC-V twin of [`crate::arm32::lower_object_vtables_statics_debug`].
///
/// `debug` supplies both halves: the `CilSourceMap` rows the LOWERING threads, and the resolved
/// source positions the DWARF names. The generator itself is target-independent; only the
/// relocation type differs (`R_RISCV_32` where ARM uses `R_ARM_ABS32`). Passing a `debug` with no
/// methods produces byte-identical output to [`lower_object_profile_statics`].
#[allow(clippy::too_many_arguments)]
pub fn lower_object_profile_statics_debug(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
    statics: Option<&AssemblyStatics>,
    profile: RiscvProfile,
    debug: &crate::debugmap::ObjectDebug,
) -> Result<(Vec<u8>, MethodLineTables), LowerError> {
    lower_object_relocatable(
        funcs,
        names,
        externs,
        descriptors,
        statics,
        &[],
        &DescQualifiers::default(),
        profile,
        false,
        Some(debug),
    )
    .map(|(bytes, _, lines)| (bytes, lines))
}

/// As [`lower_object_profile`], with the assembly's statics record ([`AssemblyStatics`]: region
/// identity + size + GLOBAL-roots rows) attached -- `ldsfld`/`stsfld` then address the
/// linker-placed `__lamella_statics_<hash>` region (and the shared `__lamella_eh_tag` word 0)
/// instead of the flat path's baked base, so trims and multi-object links stay sound, and the
/// region's ref-typed rows ride a mode-2 `__lamella_smstat_<hash>` stack-map record the root
/// walker enumerates. A statics-bearing assembly built WITHOUT a record fails loud at the
/// relocation step.
pub fn lower_object_profile_statics(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
    statics: Option<&AssemblyStatics>,
    profile: RiscvProfile,
) -> Result<Vec<u8>, LowerError> {
    lower_object_relocatable(
        funcs,
        names,
        externs,
        descriptors,
        statics,
        &[],
        &DescQualifiers::default(),
        profile,
        false,
        None,
    )
    .map(|(bytes, ..)| bytes)
}

/// As [`lower_object_profile_statics`], with the ORDERED reference-assembly statics regions
/// attached: `reference_statics[ordinal]` is that reference's `__lamella_statics_<ownerhash>`
/// symbol -- the same identity the owner's own object defines, so a cross-assembly `ldsfld`
/// (`StaticOwner::Reference`) and the owner's own access land on ONE linker-placed region.
/// The ordinals match the reference list the resolver built the MIR against, and `qualifiers`
/// carries the SAME ordinal order for descriptor-symbol identity ([`DescQualifiers`]): a
/// reference-owned type's descriptor names its OWNER's hash + token, matching the owning
/// library's own emission.
#[allow(clippy::too_many_arguments)]
pub fn lower_object_profile_statics_references(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
    statics: Option<&AssemblyStatics>,
    reference_statics: &[&str],
    qualifiers: &DescQualifiers,
    profile: RiscvProfile,
) -> Result<Vec<u8>, LowerError> {
    lower_object_relocatable(
        funcs,
        names,
        externs,
        descriptors,
        statics,
        reference_statics,
        qualifiers,
        profile,
        false,
        None,
    )
    .map(|(bytes, ..)| bytes)
}

/// The RISC-V twin of arm32 [`crate::arm32::lower_object_library`]: lowers a LIBRARY object (corlib) with
/// per-method dry-run TOLERANCE -- a method that fails to lower is stubbed to a bare `ret` and the build
/// continues, so one un-lowerable corlib method does not sink the whole library. `--gc-sections` drops an
/// unreached stub; a program that actually calls one surfaces the gap loudly (its own build stays fatal).
pub fn lower_object_library(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
) -> Result<Vec<u8>, LowerError> {
    lower_object_relocatable(
        funcs,
        names,
        externs,
        descriptors,
        None,
        &[],
        &DescQualifiers::default(),
        RiscvProfile::Rv32im,
        true,
        None,
    )
    .map(|(bytes, ..)| bytes)
}

/// As [`lower_object_library_statics`], but ALSO returning the [`LibraryStubReport`] -- every method
/// the tolerant path demoted to a bare `ret`, and why.
///
/// The object bytes are IDENTICAL to [`lower_object_library_statics`]'s; the report is observation
/// only. It exists because a stub is a SILENT demotion -- a bare `ret` returns its first argument, so
/// a stubbed predicate reads as `true` and a stubbed getter as a plausible value, indistinguishable
/// from a real answer at the call site. Without such a list, a string marker can stay unlowered on
/// this backend's object path unnoticed. The arm32 twin is
/// [`crate::arm32::lower_object_library_vtables_report`].
pub fn lower_object_library_statics_report(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
    statics: Option<&AssemblyStatics>,
    reference_statics: &[&str],
    qualifiers: &DescQualifiers,
) -> Result<(Vec<u8>, LibraryStubReport), LowerError> {
    lower_object_relocatable(
        funcs,
        names,
        externs,
        descriptors,
        statics,
        reference_statics,
        qualifiers,
        RiscvProfile::Rv32im,
        true,
        None,
    )
    .map(|(bytes, report, _)| (bytes, report))
}

/// As [`lower_object_library`], with the library's statics region attached (see
/// [`lower_object_profile_statics`]): the library's own `ldsfld`/`stsfld` resolve against its own
/// `__lamella_statics_<hash>` region rather than the flat base a program's rows would collide
/// with. `qualifiers.own` carries the library's hash, so its own descriptors take the qualified
/// `__lamella_typedesc_<ownhash>_<token>` names a referencing program's emission matches.
pub fn lower_object_library_statics(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
    statics: Option<&AssemblyStatics>,
    reference_statics: &[&str],
    qualifiers: &DescQualifiers,
) -> Result<Vec<u8>, LowerError> {
    lower_object_relocatable(
        funcs,
        names,
        externs,
        descriptors,
        statics,
        reference_statics,
        qualifiers,
        RiscvProfile::Rv32im,
        true,
        None,
    )
    .map(|(bytes, ..)| bytes)
}

/// The shared relocatable-object lowering for [`lower_object_profile`] (a program, `tolerant == false` --
/// every method must lower) and [`lower_object_library`] (a library, `tolerant == true` -- an un-lowerable
/// method is stubbed). `tolerant` threads to [`lower_module_to_image`]'s per-method dry-run.
#[allow(clippy::too_many_arguments)]
fn lower_object_relocatable(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
    statics: Option<&AssemblyStatics>,
    reference_statics: &[&str],
    qualifiers: &DescQualifiers,
    profile: RiscvProfile,
    tolerant: bool,
    debug: Option<&crate::debugmap::ObjectDebug>,
) -> Result<(Vec<u8>, LibraryStubReport, MethodLineTables), LowerError> {
    lower_object_with_records(
        funcs, names, externs, descriptors, statics, reference_statics, qualifiers, profile, tolerant, debug, &Default::default(), None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lower_object_with_records(
    funcs: &[Function],
    names: &[&str],
    externs: &[&str],
    descriptors: &[TypeMeta],
    statics: Option<&AssemblyStatics>,
    reference_statics: &[&str],
    qualifiers: &DescQualifiers,
    profile: RiscvProfile,
    tolerant: bool,
    debug: Option<&crate::debugmap::ObjectDebug>,
    records: &crate::build::reflection::Records,
    resolver: Option<&crate::resolver::MetadataResolver<'_>>,
) -> Result<(Vec<u8>, LibraryStubReport, MethodLineTables), LowerError> {
    let mut extern_names: Vec<alloc::string::String> =
        externs.iter().map(|s| (*s).into()).collect();
    let mut expanded: Vec<Function> = funcs.to_vec();
    crate::stringgen::lower_string_equals(&mut expanded);
    crate::stringgen::lower_string_concat(&mut expanded, qualifiers.string);
    crate::stringgen::lower_int_to_string(&mut expanded, qualifiers.string);
    crate::stringgen::lower_write_int(&mut expanded);
    let mut owned_names: Vec<alloc::string::String> = names
        .iter()
        .map(|s| alloc::string::String::from(*s))
        .chain(crate::stringgen::helper_symbols(names.len()..expanded.len(), qualifiers.own.as_deref()))
        .collect();
    if crate::build::lower_array_store_type_tests(&mut expanded) {
        let owner = qualifiers.own.as_deref().unwrap_or("program");
        owned_names.push(alloc::format!("__lamella_array_store_type_test_{owner}"));
    }
    let names: Vec<&str> = owned_names.iter().map(|s| s.as_str()).collect();
    let names = names.as_slice();
    let program: Vec<Function> = expanded
        .iter()
        .map(|f| rewrite_pinvoke(f, &mut extern_names))
        .collect();
    let alloc = if program.iter().any(func_allocates) {
        AllocSite::Extern(intern_extern(&mut extern_names, "lamella_gc_alloc"))
    } else {
        AllocSite::None
    };
    let (
        mut text,
        offsets,
        call_relocs,
        desc_syms,
        desc_relocs,
        abs_desc_relocs,
        if_kept_desc_relocs,
        method_records,
        stub_report,
        method_lines,
        string_typedesc_position,
        code_end,
        method_frames,
        literal_layout,
    ) = lower_module_to_image(
        &program,
        alloc,
        descriptors,
        &mut extern_names,
        profile,
        true,
        tolerant,
        debug,
        qualifiers.string,
        qualifiers.type_object_class,
        records,
        resolver.and_then(crate::task_callbacks::dispatch),
        &resolver.map(crate::task_callbacks::async_steps).unwrap_or_default(),
    )?;
    let method_records: Vec<(usize, MethodRecordInfo)> = method_records
        .into_iter()
        .enumerate()
        .filter_map(|(i, record)| record.map(|record| (i, record)))
        .collect();
    let smrec_names: Vec<alloc::string::String> = method_records
        .iter()
        .map(|&(i, _)| alloc::format!("{}{}", lamella_elf::STACKMAP_RECORD_PREFIX, names[i]))
        .collect();
    let region_name = statics.map(AssemblyStatics::region_symbol);
    let smstat_name = statics.map(AssemblyStatics::record_symbol);
    let type_regions = NamedTypeRegions::new(
        statics,
        desc_relocs
            .iter()
            .filter(|&&(_, target, _)| target >> 24 == STATICS_BASE_SYMBOL_FLAG >> 24)
            .filter_map(|&(_, target, _)| type_statics_place(target & 0x00ff_ffff)),
    );
    let mut symbols: Vec<lamella_elf::Symbol> = (0..program.len())
        .map(|i| {
            let end = offsets.get(i + 1).copied().unwrap_or(code_end);
            lamella_elf::Symbol {
                name: names[i],
                value: offsets[i],
                size: end - offsets[i],
                binding: lamella_elf::Binding::Global,
                kind: lamella_elf::SymbolType::Func,
                section: lamella_elf::SymbolSection::Text,
            }
        })
        .collect();
    for name in &extern_names {
        symbols.push(lamella_elf::Symbol {
            name: name.as_str(),
            value: 0,
            size: 0,
            binding: lamella_elf::Binding::Global,
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::Undefined,
        });
    }
    let desc_names: Vec<alloc::string::String> = desc_syms
        .iter()
        .map(|(handle, ..)| descriptor_symbol(*handle, qualifiers))
        .collect();
    let mut desc_index: Vec<(u32, u32, u32)> = Vec::with_capacity(desc_syms.len());
    for (i, &(handle, vtable_start, total_size, vtable_bytes)) in desc_syms.iter().enumerate() {
        desc_index.push((handle, symbols.len() as u32, vtable_bytes));
        symbols.push(lamella_elf::Symbol {
            name: desc_names[i].as_str(),
            value: vtable_start,
            size: total_size,
            binding: if tolerant {
                lamella_elf::Binding::Weak
            } else {
                lamella_elf::Binding::Global
            },
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::Text,
        });
    }
    if let Some(position) = string_typedesc_position {
        symbols.push(lamella_elf::Symbol {
            name: STRING_TYPEDESC_SYMBOL,
            value: position,
            size: 4,
            binding: lamella_elf::Binding::Global,
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::Text,
        });
    }
    let mut undef_desc_handles: Vec<u32> = desc_relocs
        .iter()
        .chain(abs_desc_relocs.iter())
        .chain(if_kept_desc_relocs.iter())
        .filter(|&&(_, target, _)| target & DESC_SYMBOL_FLAG != 0)
        .map(|&(_, target, _)| target & !DESC_SYMBOL_FLAG)
        .filter(|handle| !desc_index.iter().any(|(h, _, _)| h == handle))
        .collect();
    let imports = records.imports(descriptors);
    undef_desc_handles.extend(imports.keys().copied());
    undef_desc_handles.sort_unstable();
    undef_desc_handles.dedup();
    let undef_desc_names: Vec<alloc::string::String> = undef_desc_handles
        .iter()
        .map(|&handle| descriptor_symbol(handle, qualifiers))
        .collect();
    let undef_desc_index: alloc::collections::BTreeMap<u32, u32> = undef_desc_handles
        .iter()
        .zip(&undef_desc_names)
        .map(|(&handle, name)| {
            let index = symbols.len() as u32;
            symbols.push(lamella_elf::Symbol {
                name: name.as_str(),
                value: 0,
                size: 0,
                binding: lamella_elf::Binding::Global,
                kind: lamella_elf::SymbolType::NoType,
                section: lamella_elf::SymbolSection::Undefined,
            });
            (handle, index)
        })
        .collect();
    let own_region_referenced = desc_relocs
        .iter()
        .any(|&(_, target, _)| target == STATICS_BASE_SYMBOL_FLAG);
    let emit_statics_record = statics
        .is_some_and(|s| own_region_referenced || s.roots.iter().any(|&row| row & 0x3FFF != 0));
    let statics_index = statics.filter(|_| emit_statics_record).map(|s| {
        let index = symbols.len() as u32;
        symbols.push(lamella_elf::Symbol {
            name: region_name
                .as_deref()
                .expect("a statics record derives its region symbol"),
            value: 0,
            size: s.region_bytes,
            binding: lamella_elf::Binding::Global,
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::Undefined,
        });
        index
    });
    let mut ref_statics_index: alloc::collections::BTreeMap<u32, u32> =
        alloc::collections::BTreeMap::new();
    for &(_, target, _) in &desc_relocs {
        if target >> 24 != STATICS_BASE_SYMBOL_FLAG >> 24 {
            continue;
        }
        let payload = target & 0x00ff_ffff;
        if payload == 0 || type_statics_place(payload).is_some() {
            continue;
        }
        let ordinal = payload - 1;
        if ref_statics_index.contains_key(&ordinal) {
            continue;
        }
        let name = reference_statics
            .get(ordinal as usize)
            .unwrap_or_else(|| panic!("reference ordinal {ordinal} has no statics region name"));
        let index = symbols.len() as u32;
        symbols.push(lamella_elf::Symbol {
            name,
            value: 0,
            size: 0,
            binding: lamella_elf::Binding::Global,
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::Undefined,
        });
        ref_statics_index.insert(ordinal, index);
    }
    let type_region_index = type_regions.add_symbols(&mut symbols);
    let eh_tag_index = desc_relocs
        .iter()
        .any(|&(_, target, _)| target == EH_TAG_SYMBOL_FLAG)
        .then(|| {
            let index = symbols.len() as u32;
            symbols.push(lamella_elf::Symbol {
                name: lamella_elf::EH_TAG_SYMBOL,
                value: 0,
                size: 0,
                binding: lamella_elf::Binding::Global,
                kind: lamella_elf::SymbolType::NoType,
                section: lamella_elf::SymbolSection::Undefined,
            });
            index
        });
    let mut relocations: Vec<lamella_elf::Relocation> = call_relocs
        .iter()
        .map(|&(offset, callee)| lamella_elf::Relocation {
            offset,
            symbol: if callee & EXTERN_SYMBOL_FLAG != 0 {
                program.len() as u32 + (callee & !EXTERN_SYMBOL_FLAG)
            } else {
                callee
            },
            kind: lamella_elf::riscv::R_RISCV_CALL_PLT,
            addend: 0,
        })
        .collect();
    let first_literal = symbols.len() as u32;
    let literal_names: Vec<_> = (0..literal_layout.spans.len())
        .map(|id| crate::stringgen::local_literal_name(qualifiers.own.as_deref(), names, id))
        .collect();
    for (name, (value, size)) in literal_names.iter().zip(literal_layout.spans) {
        symbols.push(lamella_elf::Symbol {
            name,
            value,
            size,
            binding: lamella_elf::Binding::Local,
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::Text,
        });
    }
    // A reference points at the unit count. The descriptor pointer,
    // when present, occupies the preceding word in the same symbol.
    for (offset, id) in literal_layout.sites {
        relocations.push(lamella_elf::Relocation {
            offset,
            symbol: first_literal + id as u32,
            kind: lamella_elf::riscv::R_LAMELLA_REL_DESC,
            addend: if qualifiers.string.is_some() { 4 } else { 0 },
        });
    }
    for (&(offset, target, addend), kind) in desc_relocs
        .iter()
        .map(|r| (r, lamella_elf::riscv::R_LAMELLA_REL_DESC))
        .chain(
            abs_desc_relocs
                .iter()
                .map(|r| (r, lamella_elf::riscv::R_RISCV_32)),
        )
        .chain(
            if_kept_desc_relocs
                .iter()
                .map(|r| (r, lamella_elf::riscv::R_LAMELLA_ABS32_IF_KEPT)),
        )
    {
        let (symbol, final_addend) = if target & DESC_SYMBOL_FLAG != 0 {
            let handle = target & !DESC_SYMBOL_FLAG;
            match desc_index.iter().copied().find(|(h, _, _)| *h == handle) {
                Some((_, symbol_index, vtable_bytes)) => {
                    (symbol_index, addend + vtable_bytes as i32)
                }
                None => (undef_desc_index[&handle], addend),
            }
        } else if target & EXTERN_SYMBOL_FLAG != 0 {
            (
                program.len() as u32 + (target & !EXTERN_SYMBOL_FLAG),
                addend,
            )
        } else if target == EH_TAG_SYMBOL_FLAG {
            (
                eh_tag_index.expect("an EH-tag relocation appended its symbol above"),
                addend,
            )
        } else if target >> 24 == STATICS_BASE_SYMBOL_FLAG >> 24 {
            let payload = target & 0x00ff_ffff;
            match (payload, type_statics_place(payload)) {
                (0, _) => (
                    statics_index
                        .expect("a statics-flagged relocation requires a threaded statics region"),
                    addend,
                ),
                (_, Some(place)) => (type_region_index[&place], addend),
                (payload, None) => (ref_statics_index[&(payload - 1)], addend),
            }
        } else {
            (target, addend)
        };
        relocations.push(lamella_elf::Relocation {
            offset,
            symbol,
            kind,
            addend: final_addend,
        });
    }
    for (record_index, (i, record)) in method_records.iter().enumerate() {
        while text.len() % 4 != 0 {
            text.push(0);
        }
        let rec_offset = text.len() as u32;
        let end = offsets.get(i + 1).copied().unwrap_or(code_end);
        encode_stackmap_record(
            &mut text,
            0,
            end - offsets[*i],
            STACKMAP_MODE_METHOD_SLOTS,
            record.frame_words,
            record.ret_ra_word,
            &record.roots,
        );
        symbols.push(lamella_elf::Symbol {
            name: smrec_names[record_index].as_str(),
            value: rec_offset,
            size: text.len() as u32 - rec_offset,
            binding: lamella_elf::Binding::Weak,
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::Text,
        });
        relocations.push(lamella_elf::Relocation {
            offset: rec_offset,
            symbol: *i as u32,
            kind: lamella_elf::riscv::R_RISCV_32,
            addend: 0,
        });
    }
    if emit_statics_record {
        let statics = statics.expect("the record decision proved a statics record exists");
        while text.len() % 4 != 0 {
            text.push(0);
        }
        let rec_offset = text.len() as u32;
        encode_stackmap_record(
            &mut text,
            0,
            statics.region_bytes,
            STACKMAP_MODE_STATICS,
            0,
            0,
            &statics.roots,
        );
        symbols.push(lamella_elf::Symbol {
            name: smstat_name
                .as_deref()
                .expect("a statics record derives its symbol name"),
            value: rec_offset,
            size: text.len() as u32 - rec_offset,
            binding: lamella_elf::Binding::Weak,
            kind: lamella_elf::SymbolType::NoType,
            section: lamella_elf::SymbolSection::Text,
        });
        relocations.push(lamella_elf::Relocation {
            offset: rec_offset,
            symbol: statics_index.expect("a statics record appends its region symbol"),
            kind: lamella_elf::riscv::R_RISCV_32,
            addend: 0,
        });
    }
    type_regions.add_records(
        &type_region_index,
        lamella_elf::riscv::R_RISCV_32,
        &mut text,
        &mut symbols,
        &mut relocations,
    );
    records.emit(
        &mut text, &mut symbols, &mut relocations, lamella_elf::Machine::RiscV,
        |handle| desc_index.iter().find(|(h, ..)| *h == handle)
            .map(|&(_, index, bytes)| (index, bytes as i32))
            .or_else(|| Some((*undef_desc_index.get(&handle)?, *imports.get(&handle)?))),
    ).ok_or(LowerError::Unsupported)?;
    // Read the calls before rewriting imports to indices so that an
    // external constructor still carries its managed symbol.
    let dispatch_records = crate::dispatch::record_names(&expanded, names, descriptors, qualifiers, resolver);
    symbols.extend(
        dispatch_records
            .iter()
            .map(|name| crate::dispatch::record_symbol(name)),
    );
    let line_tables: MethodLineTables = method_lines
        .iter()
        .enumerate()
        .map(|(index, rows)| (offsets.get(index).copied().unwrap_or(0), rows.clone()))
        .collect();

    let object = match debug {
        Some(dbg) => {
            let described: Vec<(usize, Vec<crate::debugmap::SourceLine>)> = line_tables
                .iter()
                .enumerate()
                .filter_map(|(index, (start, rows))| {
                    let source = dbg.methods.get(index)?;
                    let composed = crate::debugmap::function_rows(rows, source, *start);
                    (!composed.is_empty()).then_some((index, composed))
                })
                .collect();
            let functions: Vec<crate::dwarf::FunctionLines> = described
                .iter()
                .map(|(index, rows)| crate::dwarf::FunctionLines {
                    name: match dbg.methods[*index].name {
                        "" => names[*index],
                        display => display,
                    },
                    file: dbg.methods[*index].file,
                    rows,
                    code_size: symbols[*index].size,
                    entry: crate::debugmap::entry_position(dbg.methods[*index].points),
                    locals: dbg.methods[*index].locals,
                    locations: &[],
                    params: dbg.methods[*index].params,
                    param_locations: &[],
                })
                .collect();
            if functions.is_empty() {
                lamella_elf::write_relocatable_object(
                    lamella_elf::Machine::RiscV,
                    &text,
                    &symbols,
                    &relocations,
                )
            } else {
                let first = described[0].0;
                let last = described[described.len() - 1].0;
                let span = Some(offsets[last] + symbols[last].size - offsets[first]);
                let line = crate::dwarf::line_program(dbg.unit_name, &functions);
                let (info, abbrev, loclists) =
                    crate::dwarf::compilation_unit(
                        crate::dwarf::Target::Riscv32,
                        dbg.unit_name,
                        dbg.producer,
                        span,
                        &functions,
                    );
                let frames: Vec<crate::dwarf::FunctionFrame> = method_frames
                    .iter()
                    .enumerate()
                    .map(|(index, facts)| facts.function_frame(offsets[index], symbols[index].size))
                    .collect();
                let frame = crate::dwarf::frame_section(crate::dwarf::Target::Riscv32, &frames)
                    .map_err(LowerError::FrameRowMisaligned)?;
                let generated = [line, info, abbrev, frame, loclists];
                let first_section_symbol = symbols.len() as u32;
                for i in 0..generated.len() {
                    symbols.push(lamella_elf::Symbol {
                        name: "",
                        value: 0,
                        size: 0,
                        binding: lamella_elf::Binding::Local,
                        kind: lamella_elf::SymbolType::Section,
                        section: lamella_elf::SymbolSection::InSection(i as u32),
                    });
                }
                let debug_relocs: Vec<Vec<lamella_elf::Relocation>> = generated
                    .iter()
                    .map(|section| {
                        let code = section.code_relocs.iter().map(|(at, function)| {
                            lamella_elf::Relocation {
                                offset: *at,
                                symbol: if section.name == ".debug_frame" {
                                    *function as u32
                                } else {
                                    described[*function].0 as u32
                                },
                                kind: lamella_elf::riscv::R_RISCV_32,
                                addend: crate::dwarf::site_addend(section, *at),
                            }
                        });
                        let cross = section.section_relocs.iter().map(|(at, target)| {
                            lamella_elf::Relocation {
                                offset: *at,
                                symbol: first_section_symbol
                                    + generated
                                        .iter()
                                        .position(|s| s.name == *target)
                                        .unwrap_or(0) as u32,
                                kind: lamella_elf::riscv::R_RISCV_32,
                                addend: crate::dwarf::site_addend(section, *at),
                            }
                        });
                        code.chain(cross).collect()
                    })
                    .collect();
                let sections: Vec<lamella_elf::Section> = generated
                    .iter()
                    .enumerate()
                    .map(|(i, section)| lamella_elf::Section {
                        name: section.name,
                        flags: 0,
                        addralign: 1,
                        data: &section.data,
                        relocations: &debug_relocs[i],
                    })
                    .collect();
                lamella_elf::write_relocatable_object_with_sections(
                    lamella_elf::Machine::RiscV,
                    &text,
                    &symbols,
                    &relocations,
                    &sections,
                )
            }
        }
        None => lamella_elf::write_relocatable_object(
            lamella_elf::Machine::RiscV,
            &text,
            &symbols,
            &relocations,
        ),
    };
    Ok((object, stub_report, line_tables))
}

/// Lowers one function into `enc` ([`lower_function_body`]), then refuses it if any instruction it
/// emitted asked for an immediate the encoding cannot hold ([`LowerError::ImmediateOutOfRange`]).
///
/// Checked here, per function, rather than only when the image is finished: a library build lowers
/// each method into a scratch encoder it never finishes, and stubs a method that fails, so a check
/// left to the end would either never run or sink the whole library.
#[allow(clippy::too_many_arguments)]
fn lower_function(
    enc: &mut Encoder,
    func: &Function,
    func_labels: &[Label],
    alloc: AllocSite,
    descriptors: &[TypeMeta],
    type_descs: &mut TypeDescs,
    type_desc_labels: &mut Vec<(TypeHandle, Label)>,
    externs: &mut Vec<alloc::string::String>,
    profile: RiscvProfile,
    relocs: &mut Vec<(u32, u32)>,
    desc_relocs: &mut Vec<DescReloc>,
    literals: &mut LiteralPool<Label>,
    literal_sites: &mut Vec<(u32, usize)>,
    relocate: bool,
    share_slots: bool,
    source_map: &[Vec<u32>],
    line_table: &mut Vec<(u32, u32)>,
    frame_facts: &mut FrameFacts,
) -> Result<Option<MethodRecordInfo>, LowerError> {
    let start = enc.position();
    let record = lower_function_body(
        enc,
        func,
        func_labels,
        alloc,
        descriptors,
        type_descs,
        type_desc_labels,
        externs,
        profile,
        relocs,
        desc_relocs,
        literals,
        literal_sites,
        relocate,
        share_slots,
        source_map,
        line_table,
        frame_facts,
    )?;
    match enc.unencodable_immediate() {
        Some((at, imm)) if at >= start => Err(LowerError::ImmediateOutOfRange { at, imm }),
        _ => Ok(record),
    }
}

/// Lowers one function into `enc`: a prologue that allocates a frame and saves the callee-saved
/// registers it uses (plus `ra` if it calls), the incoming arguments moved from a0-a7 into the
/// entry block's parameters, the block bodies, and -- at each return -- a value moved to a0 then
/// the saved registers restored and `ret`. Returns the function's `.lamella_stackmaps`
/// METHOD_SLOTS record material (`None` for a leaf -- it can never appear mid-walk).
#[allow(clippy::too_many_arguments)]
fn lower_function_body(
    enc: &mut Encoder,
    func: &Function,
    func_labels: &[Label],
    alloc: AllocSite,
    descriptors: &[TypeMeta],
    type_descs: &mut TypeDescs,
    type_desc_labels: &mut Vec<(TypeHandle, Label)>,
    externs: &mut Vec<alloc::string::String>,
    profile: RiscvProfile,
    relocs: &mut Vec<(u32, u32)>,
    desc_relocs: &mut Vec<DescReloc>,
    literals: &mut LiteralPool<Label>,
    literal_sites: &mut Vec<(u32, usize)>,
    relocate: bool,
    share_slots: bool,
    source_map: &[Vec<u32>],
    line_table: &mut Vec<(u32, u32)>,
    frame_facts: &mut FrameFacts,
) -> Result<Option<MethodRecordInfo>, LowerError> {
    if let Some(call) = big_struct_result_without_sret(func) {
        return Err(LowerError::BigStructResultUnsupported { call });
    }
    let pool = allocatable(profile);
    let value_count = func.value_types.len();
    let allocates = func_allocates(func);
    let has_value_types = func.value_types.iter().any(|t| {
        matches!(
            t,
            MirType::ValueType { .. } | MirType::I64 | MirType::F32 | MirType::F64
        )
    });
    let has_dispatch = func.blocks.iter().any(|b| {
        b.insts.iter().any(|(_, i)| {
            matches!(
                i,
                Inst::FuncAddr { .. }
                    | Inst::LocalAlloc { .. }
                    | Inst::CallIndirect { .. }
                    | Inst::InvokeDelegate { .. }
                    | Inst::CallVirtual { .. }
                    | Inst::CallInterface { .. }
                    | Inst::VirtualFuncAddr { .. }
                    | Inst::InterfaceFuncAddr { .. }
                    | Inst::LoadTypeDesc { .. }
                    | Inst::TypeDescAddr { .. }
                    | Inst::TypeDescLiteral { .. }
                    | Inst::CastClassScan { .. }
                    | Inst::InterfaceHasTag { .. }
                    | Inst::InterfaceHasArrayElementTag { .. }
                    | Inst::DescriptorWord { .. }
                    | Inst::TypeName { .. }
                    | Inst::TypeObject { .. }
                    | Inst::CallNative { .. }
                    | Inst::AllocArrayMD { .. }
                    | Inst::ArrayMDLoad { .. }
                    | Inst::ArrayMDStore { .. }
            )
        })
    });
    // The spilled path emits the references to shared string objects
    // and the separate raw byte buffers for console writes and constant data.
    let has_string_literal = func.blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|(_, i)| matches!(i, Inst::StringLiteral { .. } | Inst::SemihostWrite { .. } | Inst::DataAddr { .. }))
    });
    let has_stack_call = func.blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|(r, i)| call_stack_words(i, *r, &func.value_types, profile) > 0)
    });
    let has_stack_params =
        func.blocks[func.entry.index()].params.len() > arg_reg_count(profile);
    let has_statics = relocate
        && func.blocks.iter().any(|b| {
            b.insts.iter().any(|(_, i)| {
                matches!(i, Inst::StaticLoad { .. } | Inst::StaticStore { .. } | Inst::StaticAddr { .. })
            })
        });
    let has_homeless_ref = relocate
        && func
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|(_, i)| crate::regalloc::is_safepoint(i)))
        && crate::regalloc::Liveness::analyze(func).any_ref_live_across_safepoint(func);
    if value_count > pool.len()
        || allocates
        || has_value_types
        || has_dispatch
        || has_string_literal
        || has_stack_call
        || has_stack_params
        || has_statics
        || has_homeless_ref
    {
        return lower_function_spilled(
            enc,
            func,
            func_labels,
            alloc,
            descriptors,
            type_descs,
            type_desc_labels,
            externs,
            profile,
            relocs,
            desc_relocs,
            literals,
            literal_sites,
            relocate,
            share_slots,
            source_map,
            line_table,
            frame_facts,
        );
    }
    let reg = |v: ValueId| pool[v.index()];
    let used = &pool[..value_count];
    let has_calls = func
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|(_, i)| matches!(i, Inst::Call { .. })));
    let saved = value_count + has_calls as usize;
    let frame = (saved * 4).div_ceil(16) * 16;

    if frame > 0 {
        frame_alloc(enc, frame);
        frame_facts.allocated(enc, frame);
    }
    let mut offset = 0i32;
    if has_calls {
        slot_store(enc, Reg::RA, offset);
        frame_facts.saved(enc, Reg::RA, offset);
        offset += 4;
    }
    for &r in used {
        slot_store(enc, r, offset);
        frame_facts.saved(enc, r, offset);
        offset += 4;
    }
    let entry = &func.blocks[func.entry.index()];
    for (i, &param) in entry.params.iter().enumerate() {
        let arg = arg_reg(i).ok_or(LowerError::ControlFlowUnsupported)?;
        if reg(param) != arg {
            enc.mv(reg(param), arg);
        }
    }

    let mut stubs = CheckStubs::default();
    let block_labels: Vec<Label> = (0..func.blocks.len()).map(|_| enc.new_label()).collect();
    if func.entry != lamella_ir::BlockId(0) {
        enc.j(block_labels[func.entry.index()]);
    }

    for (index, block) in func.blocks.iter().enumerate() {
        enc.bind_label(block_labels[index]);

        for (inst_pos, (result, inst)) in block.insts.iter().enumerate() {
            if let Some(&cil) = source_map.get(index).and_then(|b| b.get(inst_pos)) {
                line_table.push((enc.position(), cil));
            }
            lower_inst(
                enc,
                &reg,
                &func.value_types,
                func_labels,
                *result,
                inst,
                relocs,
                relocate,
                &mut stubs,
            )?;
        }

        if let Some(&cil) = source_map.get(index).and_then(|b| b.last()) {
            line_table.push((enc.position(), cil));
        }
        match &block.terminator {
            Some(Terminator::Return(value)) => {
                if let Some(v) = value {
                    enc.mv(Reg::A0, reg(*v));
                }
                let mut offset = 0i32;
                if has_calls {
                    slot_load(enc, Reg::RA, offset);
                    offset += 4;
                }
                for &r in used {
                    slot_load(enc, r, offset);
                    offset += 4;
                }
                if frame > 0 {
                    frame_free(enc, frame);
                    frame_facts.freed(enc);
                }
                enc.ret();
                frame_facts.returned(enc);
            }
            Some(Terminator::Jump { target, args }) => {
                let params = &func
                    .block(*target)
                    .ok_or(LowerError::ControlFlowUnsupported)?
                    .params;
                if args.len() != params.len() {
                    return Err(LowerError::ControlFlowUnsupported);
                }
                let moves: Vec<(Reg, Reg)> = params
                    .iter()
                    .zip(args)
                    .map(|(p, a)| (reg(*p), reg(*a)))
                    .collect();
                for (dst, src) in crate::parallel_moves::schedule(&moves, Reg::T0) {
                    enc.mv(dst, src);
                }
                if !falls_through(index, *target) {
                    enc.j(block_labels[target.index()]);
                }
            }
            Some(Terminator::Branch {
                cond,
                if_true,
                true_args,
                if_false,
                false_args,
            }) => {
                if !true_args.is_empty() || !false_args.is_empty() {
                    return Err(LowerError::ControlFlowUnsupported);
                }
                let true_label = block_labels[if_true.index()];
                let false_label = block_labels[if_false.index()];
                branch_on_nonzero(enc, reg(*cond), index, *if_true, true_label, *if_false, false_label);
            }
            Some(Terminator::Allocation { .. }) => return Err(LowerError::ControlFlowUnsupported),
            Some(Terminator::Unreachable) => enc.ebreak(),
            None => return Err(LowerError::ControlFlowUnsupported),
        }
    }
    if !stubs.is_empty() {
        let mut statics_ptr_pool: Vec<((u32, i32), Label)> = Vec::new();
        let two_words = matches!(func.ret, Some(MirType::I64 | MirType::F64));
        emit_check_stubs(enc, &stubs, two_words, &mut statics_ptr_pool, relocate, |enc| {
            let mut offset = 0i32;
            if has_calls {
                slot_load(enc, Reg::RA, offset);
                offset += 4;
            }
            for &r in used {
                slot_load(enc, r, offset);
                offset += 4;
            }
            if frame > 0 {
                frame_free(enc, frame);
                frame_facts.freed(enc);
            }
            enc.ret();
            frame_facts.returned(enc);
        })?;
        for ((target, addend), label) in &statics_ptr_pool {
            enc.bind_label(*label);
            desc_relocs.push((enc.position(), *target, *addend));
            enc.emit_word(0);
        }
    }
    Ok(has_calls.then(|| MethodRecordInfo {
        frame_words: (frame / 4) as u16,
        ret_ra_word: 0,
        roots: Vec::new(),
    }))
}

/// Emits a call to function `callee`: in object mode (`relocate`) an `auipc`+`jalr` pair whose
/// target is left for a `R_RISCV_CALL_PLT` relocation (the site recorded in `relocs`); otherwise a
/// resolved `jal` to the callee's intra-module label.
fn emit_call(
    enc: &mut Encoder,
    func_labels: &[Label],
    relocs: &mut Vec<(u32, u32)>,
    relocate: bool,
    callee: u32,
) -> Result<(), LowerError> {
    if relocate {
        emit_relocated_call(enc, relocs, callee);
    } else {
        let label = *func_labels
            .get(callee as usize)
            .ok_or(LowerError::ControlFlowUnsupported)?;
        enc.jal(Reg::RA, label);
    }
    Ok(())
}

fn emit_relocated_call(enc: &mut Encoder, relocs: &mut Vec<(u32, u32)>, callee: u32) {
    relocs.push((enc.position(), callee));
    enc.auipc(Reg::RA, 0);
    enc.jalr(Reg::RA, Reg::RA, 0);
}

/// Lowers one value-defining instruction into its assigned register.
#[allow(clippy::too_many_arguments)]
fn lower_inst(
    enc: &mut Encoder,
    reg: &impl Fn(ValueId) -> Reg,
    value_types: &[MirType],
    func_labels: &[Label],
    result: ValueId,
    inst: &Inst,
    relocs: &mut Vec<(u32, u32)>,
    relocate: bool,
    stubs: &mut CheckStubs<Label>,
) -> Result<(), LowerError> {
    match inst {
        Inst::ConstInt { value, .. } => enc.li(reg(result), *value as i32),
        Inst::Call { callee, args } => {
            for (i, &arg) in args.iter().enumerate() {
                let target = arg_reg(i).ok_or(LowerError::ControlFlowUnsupported)?;
                if reg(arg) != target {
                    enc.mv(target, reg(arg));
                }
            }
            emit_call(enc, func_labels, relocs, relocate, *callee)?;
            if reg(result) != Reg::A0 {
                enc.mv(reg(result), Reg::A0);
            }
        }
        Inst::Load {
            address,
            width,
            signed,
        } => match (*width, *signed) {
            (1, true) => enc.lb(reg(result), reg(*address), 0),
            (1, false) => enc.lbu(reg(result), reg(*address), 0),
            (2, true) => enc.lh(reg(result), reg(*address), 0),
            (2, false) => enc.lhu(reg(result), reg(*address), 0),
            _ => enc.lw(reg(result), reg(*address), 0),
        },
        Inst::Store {
            address,
            value,
            width,
        } => match *width {
            1 => enc.sb(reg(*value), reg(*address), 0),
            2 => enc.sh(reg(*value), reg(*address), 0),
            _ => enc.sw(reg(*value), reg(*address), 0),
        },
        Inst::FieldLoad { base, offset } => {
            if !is_pointer(value_types, *base) {
                return Err(LowerError::Unsupported);
            }
            emit_null_test(enc, value_types, *base, reg(*base), stubs);
            load_word_at(enc, reg(result), reg(*base), *offset as i32);
        }
        Inst::NullCheck { object } => {
            emit_null_test(enc, value_types, *object, reg(*object), stubs)
        }
        Inst::FieldStore {
            base,
            offset,
            value,
        } => {
            if !is_pointer(value_types, *base) {
                return Err(LowerError::Unsupported);
            }
            emit_null_test(enc, value_types, *base, reg(*base), stubs);
            store_word_at(enc, reg(*value), reg(*base), *offset as i32, scratch());
        }
        Inst::FieldLoadNarrow {
            base,
            offset,
            size,
            signed,
        } => {
            if !is_pointer(value_types, *base) {
                return Err(LowerError::Unsupported);
            }
            emit_null_test(enc, value_types, *base, reg(*base), stubs);
            let (addr, off) = pointer_operand(enc, reg(*base), *offset as i32, scratch());
            match (*size, *signed) {
                (1, false) => enc.lbu(reg(result), addr, off),
                (1, true) => enc.lb(reg(result), addr, off),
                (2, false) => enc.lhu(reg(result), addr, off),
                (2, true) => enc.lh(reg(result), addr, off),
                _ => return Err(LowerError::Unsupported),
            }
        }
        Inst::FieldStoreNarrow {
            base,
            offset,
            value,
            size,
        } => {
            if !is_pointer(value_types, *base) {
                return Err(LowerError::Unsupported);
            }
            emit_null_test(enc, value_types, *base, reg(*base), stubs);
            let (addr, off) = pointer_operand(enc, reg(*base), *offset as i32, scratch());
            match *size {
                1 => enc.sb(reg(*value), addr, off),
                2 => enc.sh(reg(*value), addr, off),
                _ => return Err(LowerError::Unsupported),
            }
        }
        Inst::FieldAddr { base, offset } => {
            if !is_pointer(value_types, *base) {
                return Err(LowerError::Unsupported);
            }
            emit_null_test(enc, value_types, *base, reg(*base), stubs);
            let (addr, off) = pointer_operand(enc, reg(*base), *offset as i32, scratch());
            enc.addi(reg(result), addr, off);
        }
        Inst::ArrayLoad {
            array,
            index,
            element_size,
            signed,
        } => {
            if !matches!(*element_size, 1 | 2 | 4) {
                return Err(LowerError::Unsupported);
            }
            emit_element_address(
                enc,
                reg(*array),
                reg(*index),
                *element_size,
                RiscvProfile::Rv32im,
                stubs,
            );
            match (*element_size, *signed) {
                (1, true) => enc.lb(reg(result), scratch(), 4),
                (1, false) => enc.lbu(reg(result), scratch(), 4),
                (2, true) => enc.lh(reg(result), scratch(), 4),
                (2, false) => enc.lhu(reg(result), scratch(), 4),
                _ => enc.lw(reg(result), scratch(), 4),
            }
        }
        Inst::ArrayStore {
            array,
            index,
            value,
            element_size,
        } => {
            if !matches!(*element_size, 1 | 2 | 4) {
                return Err(LowerError::Unsupported);
            }
            emit_element_address(
                enc,
                reg(*array),
                reg(*index),
                *element_size,
                RiscvProfile::Rv32im,
                stubs,
            );
            match *element_size {
                1 => enc.sb(reg(*value), scratch(), 4),
                2 => enc.sh(reg(*value), scratch(), 4),
                _ => enc.sw(reg(*value), scratch(), 4),
            }
        }
        Inst::ArrayElemAddr {
            array,
            index,
            element_size,
        } => {
            emit_element_address(
                enc,
                reg(*array),
                reg(*index),
                *element_size,
                RiscvProfile::Rv32im,
                stubs,
            );
            enc.addi(reg(result), scratch(), 4);
        }
        Inst::Binary { op, lhs, rhs } => {
            let (d, a, b) = (reg(result), reg(*lhs), reg(*rhs));
            emit_division_checks32(enc, *op, a, b, scratch(), stubs);
            match op {
                BinOp::Add => enc.add(d, a, b),
                BinOp::Sub => enc.sub(d, a, b),
                BinOp::And => enc.and(d, a, b),
                BinOp::Or => enc.or(d, a, b),
                BinOp::Xor => enc.xor(d, a, b),
                BinOp::Mul => enc.mul(d, a, b),
                BinOp::DivSigned => enc.div(d, a, b),
                BinOp::DivUnsigned => enc.divu(d, a, b),
                BinOp::RemSigned => enc.rem(d, a, b),
                BinOp::RemUnsigned => enc.remu(d, a, b),
                BinOp::Shl => enc.sll(d, a, b),
                BinOp::ShrSigned => enc.sra(d, a, b),
                BinOp::ShrUnsigned => enc.srl(d, a, b),
            }
        }
        Inst::Compare { op, lhs, rhs } => {
            materialize_compare(enc, reg(result), reg(*lhs), reg(*rhs), *op);
        }
        Inst::Convert { value, kind } => emit_convert(enc, reg(result), reg(*value), *kind)?,
        Inst::CopyBlock { dst, src, size } => {
            enc.mv(Reg::T0, reg(*dst));
            enc.mv(Reg::T1, reg(*src));
            enc.mv(Reg::T2, reg(*size));
            emit_copy_block(enc, Reg::T0, Reg::T1, Reg::T2, RiscvProfile::Rv32im);
        }
        Inst::FillBlock { dst, value, size } => {
            enc.mv(Reg::T0, reg(*dst));
            enc.mv(Reg::T1, reg(*value));
            enc.mv(Reg::T2, reg(*size));
            emit_fill_block(enc, Reg::T0, Reg::T1, Reg::T2);
        }
        Inst::StaticLoad { owner, offset } => {
            if !matches!(owner, StaticOwner::Own) {
                return Err(LowerError::Unsupported);
            }
            enc.li(reg(result), (STATIC_FIELD_BASE + *offset) as i32);
            enc.lw(reg(result), reg(result), 0);
        }
        Inst::StaticAddr { owner, offset } => {
            if !matches!(owner, StaticOwner::Own) {
                return Err(LowerError::Unsupported);
            }
            enc.li(reg(result), (STATIC_FIELD_BASE + *offset) as i32);
        }
        Inst::StaticStore {
            owner,
            offset,
            value,
        } => {
            if !matches!(owner, StaticOwner::Own) {
                return Err(LowerError::Unsupported);
            }
            enc.li(scratch(), (STATIC_FIELD_BASE + *offset) as i32);
            enc.sw(reg(*value), scratch(), 0);
        }
        Inst::Array2DLoad {
            array,
            index0,
            index1,
            element_size,
            signed,
        } => {
            if !matches!(*element_size, 1 | 2 | 4) {
                return Err(LowerError::Unsupported);
            }
            emit_2d_element_address(
                enc,
                reg(*array),
                reg(*index0),
                reg(*index1),
                *element_size,
                Reg::T0,
                Reg::T1,
                RiscvProfile::Rv32im,
                stubs,
            );
            match (*element_size, *signed) {
                (1, true) => enc.lb(reg(result), scratch(), 0),
                (1, false) => enc.lbu(reg(result), scratch(), 0),
                (2, true) => enc.lh(reg(result), scratch(), 0),
                (2, false) => enc.lhu(reg(result), scratch(), 0),
                _ => enc.lw(reg(result), scratch(), 0),
            }
        }
        Inst::Array2DStore {
            array,
            index0,
            index1,
            value,
            element_size,
        } => {
            if !matches!(*element_size, 1 | 2 | 4) {
                return Err(LowerError::Unsupported);
            }
            emit_2d_element_address(
                enc,
                reg(*array),
                reg(*index0),
                reg(*index1),
                *element_size,
                Reg::T0,
                Reg::T1,
                RiscvProfile::Rv32im,
                stubs,
            );
            match *element_size {
                1 => enc.sb(reg(*value), scratch(), 0),
                2 => enc.sh(reg(*value), scratch(), 0),
                _ => enc.sw(reg(*value), scratch(), 0),
            }
        }
        _ => return Err(LowerError::Unsupported),
    }
    Ok(())
}

/// The all-spilled frame's value-slot layout: each value's byte offset from SP (the first slot
/// sits just past the `out_args_bytes` outgoing-args area) and the total bytes used. ONE source
/// shared by `lower_function_spilled`'s emitted loads/stores and the stack-map record builder
/// below (the ARM `spilled_slot_offsets` twin), so a record's root offsets can never drift from
/// the slots the code actually writes.
fn spilled_slot_offsets(func: &Function, out_args_bytes: i32) -> (Vec<i32>, i32) {
    let mut offsets: Vec<i32> = Vec::with_capacity(func.value_types.len());
    let mut used = out_args_bytes;
    let storage = crate::struct_storage::StorageClasses::of(func);
    for (value, ty) in func.value_types.iter().enumerate() {
        if let Some(owner) = storage
            .slot_owner(ValueId(value as u32))
            .filter(|owner| owner.index() < value)
        {
            offsets.push(offsets[owner.index()]);
            continue;
        }
        offsets.push(used);
        used += ty.stack_slot_bytes() as i32;
    }
    (offsets, used)
}

/// The METHOD_SLOTS root list for one all-spilled riscv frame: EVERY ref-typed value's slot
/// (values sharing a slot have the same root kind and the prologue clears each
/// non-parameter root before the first call). `offsets` are the frame's
/// value-slot byte offsets from SP, the SAME computation the emitted loads/stores use, so a
/// record's rows can never drift from the slots the code writes. Kinds mirror the ARM builder:
/// an `ObjectRef` a `RefToInt` derives a raw pointer from in an anchor-seam-calling function is
/// PINNED ([`pinned_values`]); a `ManagedPtr` relocates base-only; a `PyValue` traces by tag.
fn method_record_roots(
    func: &Function,
    externs: &[alloc::string::String],
    offsets: &[i32],
) -> Vec<u16> {
    let pinned = pinned_values(func, externs);
    let mut roots = Vec::new();
    for (v, ty) in func.value_types.iter().enumerate() {
        for (offset, kind) in crate::stackmaps::slot_roots(*ty, pinned[v]) {
            let root = (((offsets[v] + offset as i32) / 4) as u16) | (kind << 14);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    roots
}

/// Lowers a function whose value count exceeds the 12 callee-saved registers into an ALL-SPILLED
/// frame: every value gets a 4-byte stack slot, each instruction loads its operands into the
/// `t0`-`t2` scratch registers, computes, and stores the result back. Nothing live sits in a
/// register across a call, so the caller's values survive with no callee-saved bookkeeping (only
/// `ra` is saved). Block parameters move slot-to-slot through `t0`. Each
/// argument and its destination overlap at the edge in [`crate::regalloc::slot_spans`].
#[allow(clippy::too_many_arguments)]
fn lower_function_spilled(
    enc: &mut Encoder,
    func: &Function,
    func_labels: &[Label],
    alloc: AllocSite,
    descriptors: &[TypeMeta],
    type_descs: &mut TypeDescs,
    type_desc_labels: &mut Vec<(TypeHandle, Label)>,
    externs: &mut Vec<alloc::string::String>,
    profile: RiscvProfile,
    relocs: &mut Vec<(u32, u32)>,
    desc_relocs: &mut Vec<DescReloc>,
    literals: &mut LiteralPool<Label>,
    literal_sites: &mut Vec<(u32, usize)>,
    relocate: bool,
    share_slots: bool,
    source_map: &[Vec<u32>],
    line_table: &mut Vec<(u32, u32)>,
    frame_facts: &mut FrameFacts,
) -> Result<Option<MethodRecordInfo>, LowerError> {
    let saves_scratch = matches!(profile, RiscvProfile::Rv32ec);
    let local_memory = if func.uses_local_memory() {
        if !relocate {
            return Err(LowerError::ControlFlowUnsupported);
        }
        Some((
            EXTERN_SYMBOL_FLAG | intern_extern(externs, "lamella_local_alloc"),
            EXTERN_SYMBOL_FLAG | intern_extern(externs, "lamella_local_release"),
        ))
    } else {
        None
    };
    let has_calls = func.blocks.iter().any(|b| {
        b.insts.iter().any(|(r, i)| {
            matches!(
                i,
                Inst::Call { .. }
                    | Inst::LocalAlloc { .. }
                    | Inst::Alloc { .. }
                    | Inst::AllocLike { .. }
                    | Inst::AllocDescribed { .. }
                    | Inst::AllocArray { .. }
                    | Inst::AllocArray2D { .. }
                    | Inst::AllocArrayMD { .. }
                    | Inst::CallIndirect { .. }
                    | Inst::InvokeDelegate { .. }
                    | Inst::CallVirtual { .. }
                    | Inst::CallInterface { .. }
                    | Inst::CallNative { .. }
                    | Inst::SemihostWrite { .. }
            ) || matches!(
                i,
                Inst::Binary { op, .. }
                    if int64_soft_routine(*op).is_some() && is_i64(&func.value_types, *r)
            ) || matches!(
                (profile, i),
                (RiscvProfile::Rv32ec, Inst::Binary { op, .. })
                    if (is_soft_int_binop(*op) && !is_i64(&func.value_types, *r))
                        || (matches!(op, BinOp::Mul) && is_i64(&func.value_types, *r))
            ) || inst_is_softfloat_call(i, *r, &func.value_types)
        })
    });
    let out_args_words = func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .map(|(result, inst)| call_stack_words(inst, *result, &func.value_types, profile))
        .max()
        .unwrap_or(0);
    let out_args_bytes = out_args_words as i32 * 4;
    let (offsets, used) = spilled_slot_offsets(func, out_args_bytes);
    // A large async method can have hundreds of short-lived values. A
    // callback that completes the next task keeps this frame for every
    // nested completion. When offsets would exceed a signed immediate,
    // use the same disjoint live ranges and root kinds as ARM. Keep the
    // RV32E and flat layouts and the existing upper bound on frame size.
    let share = share_slots && relocate && !saves_scratch && (FRAME_IMM_MAX + 1..=32768).contains(&used);
    let (offsets, used) = if share {
        let slots = crate::spill_slots::layout(func, true, out_args_bytes as u16);
        (slots.offsets.into_iter().map(i32::from).collect(), i32::from(slots.used))
    } else {
        (offsets, used)
    };
    let local_head = used;
    let ra_off = used + i32::from(local_memory.is_some()) * 4;
    let release_local_memory = |enc: &mut Encoder, relocs: &mut Vec<(u32, u32)>| {
        if let Some((_, release)) = local_memory {
            slot_addr(enc, Reg::A0, local_head);
            emit_relocated_call(enc, relocs, release);
        }
    };
    let scratch_off = ra_off + has_calls as i32 * 4;
    let returns_sret = func
        .ret
        .as_ref()
        .is_some_and(|t| t.stack_slot_bytes() / 4 > 2);
    let sret_off = scratch_off + saves_scratch as i32 * 4;
    let invokes_delegate = func
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|(_, i)| matches!(i, Inst::InvokeDelegate { .. })));
    let delegate_result_wide = func.blocks.iter().flat_map(|b| &b.insts).any(|(result, i)| {
        matches!(i, Inst::InvokeDelegate { .. }) && value_words(&func.value_types, *result) >= 2
    });
    let mc_off = sret_off + returns_sret as i32 * 4;
    let frame = ((ra_off
        + has_calls as i32 * 4
        + saves_scratch as i32 * 4
        + returns_sret as i32 * 4
        + invokes_delegate as i32 * 12
        + delegate_result_wide as i32 * 4) as usize)
        .div_ceil(16)
        * 16;
    let frame_ceiling = match profile {
        RiscvProfile::Rv32im => 32 * 1024,
        RiscvProfile::Rv32ec => FRAME_IMM_MAX as usize,
    };
    if frame > frame_ceiling {
        return Err(LowerError::TooManyValues);
    }
    let has_safepoint = func
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|(_, i)| crate::regalloc::is_safepoint(i)));
    let method_record = has_safepoint.then(|| {
        debug_assert!(has_calls, "a safepoint is always a call: `ra` is saved");
        MethodRecordInfo {
            frame_words: (frame / 4) as u16,
            ret_ra_word: (ra_off / 4) as u16,
            roots: method_record_roots(func, externs, &offsets),
        }
    });
    let slot = |v: ValueId| offsets[v.index()];
    // Keep the pointer words inside the referring method so section
    // collection follows their relocations. Console writes use raw bytes.
    let mut literal_words = alloc::collections::BTreeMap::new();
    let mut byte_blobs: Vec<(Label, Vec<u8>)> = Vec::new();
    let mut desc_ptr_pool: Vec<(TypeHandle, Label)> = Vec::new();
    let mut func_ptr_pool: Vec<(u32, Label)> = Vec::new();
    let mut statics_ptr_pool: Vec<((u32, i32), Label)> = Vec::new();
    let mut stubs = CheckStubs::default();

    if frame > 0 {
        frame_alloc(enc, frame);
        frame_facts.allocated(enc, frame);
    }
    if has_calls {
        slot_store(enc, Reg::RA, ra_off);
        frame_facts.saved(enc, Reg::RA, ra_off);
    }
    if saves_scratch {
        slot_store(enc, spilled_scratch(profile), scratch_off);
        frame_facts.saved(enc, spilled_scratch(profile), scratch_off);
    }
    if local_memory.is_some() {
        slot_store(enc, Reg::ZERO, local_head);
    }
    let entry = &func.blocks[func.entry.index()];
    let mut arg_index = 0usize;
    if returns_sret {
        slot_store(enc, Reg::A0, sret_off);
        arg_index = 1;
    }
    let mut stack_word = 0i32;
    for &param in &entry.params {
        let words = value_words(&func.value_types, param);
        if words > 2 {
            let ptr = if arg_index < arg_reg_count(profile) {
                let register = arg_reg(arg_index).ok_or(LowerError::ControlFlowUnsupported)?;
                arg_index += 1;
                register
            } else {
                let off = frame as i32 + stack_word * 4;
                slot_load(enc, Reg::T1, off);
                stack_word += 1;
                Reg::T1
            };
            for w in 0..slot_words(&func.value_types, param) as i32 {
                load_word_at(enc, Reg::T0, ptr, w * 4);
                slot_store(enc, Reg::T0, slot(param) + w * 4);
            }
            continue;
        }
        for w in 0..words {
            if arg_index < arg_reg_count(profile) {
                let arg = arg_reg(arg_index).ok_or(LowerError::ControlFlowUnsupported)?;
                slot_store(enc, arg, slot(param) + w as i32 * 4);
                arg_index += 1;
            } else {
                let off = frame as i32 + stack_word * 4;
                slot_load(enc, Reg::T0, off);
                slot_store(enc, Reg::T0, slot(param) + w as i32 * 4);
                stack_word += 1;
            }
        }
    }

    if relocate && has_safepoint {
        for (v, ty) in func.value_types.iter().enumerate() {
            // A later reference may reuse an argument's slot. Its initial
            // value is the argument just stored by the prologue.
            if entry.params.iter().any(|p| offsets[p.index()] == offsets[v]) {
                continue;
            }
            for (offset, _) in crate::stackmaps::slot_roots(*ty, false) {
                slot_store(enc, Reg::ZERO, offsets[v] + offset as i32);
            }
        }
    }

    let block_labels: Vec<Label> = (0..func.blocks.len()).map(|_| enc.new_label()).collect();
    if func.entry != lamella_ir::BlockId(0) {
        enc.j(block_labels[func.entry.index()]);
    }

    let mut collection_sites = None;
    for (index, block) in func.blocks.iter().enumerate() {
        enc.bind_label(block_labels[index]);
        for (inst_pos, (result, inst)) in block.insts.iter().enumerate() {
            if let Some(&cil) = source_map.get(index).and_then(|b| b.get(inst_pos)) {
                line_table.push((enc.position(), cil));
            }
            if let Some(args) = crate::stackmaps::collection_args(inst, externs) {
                let sites = collection_sites.get_or_insert_with(|| {
                    crate::regalloc::safepoint_roots(func, &func.value_types)
                });
                let live = sites[index][inst_pos].as_deref().expect("call safepoint");
                for off in crate::stackmaps::dead_object_slots(func, externs, &offsets, live, args) {
                    slot_store(enc, Reg::ZERO, off);
                }
            }
            if let Inst::LocalAlloc { size } = inst {
                let (alloc, _) = local_memory.ok_or(LowerError::ControlFlowUnsupported)?;
                slot_addr(enc, Reg::A0, local_head);
                slot_load(enc, Reg::A1, slot(*size));
                emit_relocated_call(enc, relocs, alloc);
                slot_store(enc, Reg::A0, slot(*result));
                continue;
            }
            lower_inst_spilled(
                enc,
                &slot,
                &func.value_types,
                func_labels,
                *result,
                inst,
                alloc,
                descriptors,
                type_descs,
                type_desc_labels,
                literals,
                &mut literal_words,
                &mut byte_blobs,
                &mut desc_ptr_pool,
                &mut func_ptr_pool,
                &mut statics_ptr_pool,
                externs,
                profile,
                relocs,
                relocate,
                mc_off,
                &mut stubs,
                block.allocation_failure(*result).map(|b| block_labels[b.index()]),
            )?;
        }
        if let Some(&cil) = source_map.get(index).and_then(|b| b.last()) {
            line_table.push((enc.position(), cil));
        }
        match &block.terminator {
            Some(Terminator::Return(value)) => {
                release_local_memory(enc, relocs);
                if let Some(v) = value {
                    let words = value_words(&func.value_types, *v);
                    if words > 2 {
                        slot_load(enc, Reg::T0, sret_off);
                        for w in 0..slot_words(&func.value_types, *v) as i32 {
                            slot_load(enc, Reg::T1, slot(*v) + w * 4);
                            store_word_at(enc, Reg::T1, Reg::T0, w * 4, far_scratch());
                        }
                        enc.mv(Reg::A0, Reg::T0);
                    } else {
                        slot_load(enc, Reg::A0, slot(*v));
                        if words >= 2 {
                            slot_load(enc, Reg::A1, slot(*v) + 4);
                        }
                    }
                }
                if has_calls {
                    slot_load(enc, Reg::RA, ra_off);
                }
                if saves_scratch {
                    slot_load(enc, spilled_scratch(profile), scratch_off);
                }
                if frame > 0 {
                    frame_free(enc, frame);
                    frame_facts.freed(enc);
                }
                enc.ret();
                frame_facts.returned(enc);
            }
            Some(Terminator::Jump { target, args }) => {
                let params = &func
                    .block(*target)
                    .ok_or(LowerError::ControlFlowUnsupported)?
                    .params;
                if args.len() != params.len() {
                    return Err(LowerError::ControlFlowUnsupported);
                }
                let mut moves = Vec::new();
                for (p, a) in params.iter().zip(args) {
                    for w in 0..slot_words(&func.value_types, *p) as i32 {
                        moves.push((
                            SlotWord::At(slot(*p) + w * 4),
                            SlotWord::At(slot(*a) + w * 4),
                        ));
                    }
                }
                for (dst, src) in crate::parallel_moves::schedule(&moves, SlotWord::Saved) {
                    match (dst, src) {
                        (SlotWord::At(d), SlotWord::At(s)) => {
                            slot_load(enc, Reg::T0, s);
                            slot_store(enc, Reg::T0, d);
                        }
                        (SlotWord::Saved, SlotWord::At(s)) => slot_load(enc, Reg::T1, s),
                        (SlotWord::At(d), SlotWord::Saved) => slot_store(enc, Reg::T1, d),
                        (SlotWord::Saved, SlotWord::Saved) => {
                            unreachable!("the schedule never moves its scratch into itself")
                        }
                    }
                }
                if !falls_through(index, *target) {
                    enc.j(block_labels[target.index()]);
                }
            }
            Some(Terminator::Branch {
                cond,
                if_true,
                true_args,
                if_false,
                false_args,
            }) => {
                if !true_args.is_empty() || !false_args.is_empty() {
                    return Err(LowerError::ControlFlowUnsupported);
                }
                let true_label = block_labels[if_true.index()];
                let false_label = block_labels[if_false.index()];
                slot_load(enc, Reg::T0, slot(*cond));
                branch_on_nonzero(enc, Reg::T0, index, *if_true, true_label, *if_false, false_label);
            }
            Some(Terminator::Allocation { success, .. }) => {
                if !falls_through(index, *success) {
                    enc.j(block_labels[success.index()]);
                }
            }
            Some(Terminator::Unreachable) => enc.ebreak(),
            None => return Err(LowerError::ControlFlowUnsupported),
        }
    }
    if !stubs.is_empty() {
        let two_words = matches!(func.ret, Some(MirType::I64 | MirType::F64));
        let scratch = spilled_scratch(profile);
        emit_check_stubs(enc, &stubs, two_words, &mut statics_ptr_pool, relocate, |enc| {
            if local_memory.is_some() {
                release_local_memory(enc, relocs);
                enc.li(Reg::A0, 0);
                if two_words {
                    enc.li(Reg::A1, 0);
                }
            }
            if has_calls {
                slot_load(enc, Reg::RA, ra_off);
            }
            if saves_scratch {
                slot_load(enc, scratch, scratch_off);
            }
            if frame > 0 {
                frame_free(enc, frame);
                frame_facts.freed(enc);
            }
            enc.ret();
            frame_facts.returned(enc);
        })?;
    }
    for (handle, label) in &desc_ptr_pool {
        enc.bind_label(*label);
        let vtable_bytes = descriptors
            .iter()
            .find(|meta| meta.handle == *handle && meta.laid_by_owner)
            .map_or(0, |meta| meta.vtable.len() as i32 * 4);
        desc_relocs.push((enc.position(), DESC_SYMBOL_FLAG | handle.0, vtable_bytes));
        enc.emit_word(0);
    }
    for (func_index, label) in &func_ptr_pool {
        enc.bind_label(*label);
        desc_relocs.push((enc.position(), *func_index, 0));
        enc.emit_word(0);
    }
    for ((target, addend), label) in &statics_ptr_pool {
        enc.bind_label(*label);
        desc_relocs.push((enc.position(), *target, *addend));
        enc.emit_word(0);
    }
    for (id, label) in literal_words {
        enc.bind_label(label);
        literal_sites.push((enc.position(), id));
        enc.emit_word(0);
    }
    for (label, bytes) in &byte_blobs {
        enc.bind_label(*label);
        for word in bytes.chunks(4) {
            let mut packed = 0u32;
            for (i, &b) in word.iter().enumerate() {
                packed |= u32::from(b) << (8 * i);
            }
            enc.emit_word(packed);
        }
    }
    Ok(method_record)
}

/// An interface type test: leaves 1 in `t0` when the itable of the descriptor in the frame slot
/// `descriptor` holds the tag `load_sought` puts in `sought`, and 0 when it does not. `t1`, `t2` and
/// `sought` are clobbered.
///
/// A null reference's descriptor is 0 and implements nothing, so `load_sought` is reached only with a
/// real descriptor and a non-empty itable.
fn emit_interface_type_test(
    enc: &mut Encoder,
    descriptor: i32,
    sought: Reg,
    load_sought: impl FnOnce(&mut Encoder),
) {
    let (t0, t1, t2) = (Reg::T0, Reg::T1, Reg::T2);
    let miss = enc.new_label();
    let found = enc.new_label();
    let search = enc.new_label();
    let done = enc.new_label();
    slot_load(enc, t0, descriptor);
    enc.branch(BranchCond::Eq, t0, Reg::ZERO, miss);
    let array_form = enc.new_label();
    let have_itable = enc.new_label();
    enc.lw(t1, t0, 0);
    enc.srli(t1, t1, 24);
    enc.li(t2, (ARRAY_DESC_MARK >> 24) as i32);
    enc.branch(BranchCond::Eq, t1, t2, array_form);
    enc.lw(t1, t0, 4);
    enc.slli(t1, t1, 2);
    enc.addi(t1, t1, 16);
    enc.j(have_itable);
    enc.bind_label(array_form);
    enc.li(t1, crate::resolver::ARRAY_ITABLE_OFFSET as i32);
    enc.bind_label(have_itable);
    enc.add(t1, t0, t1);
    enc.lw(t2, t1, 0);
    enc.branch(BranchCond::Eq, t2, Reg::ZERO, miss);
    enc.addi(t1, t1, 4);
    load_sought(enc);
    enc.bind_label(search);
    enc.lw(t0, t1, 0);
    enc.branch(BranchCond::Eq, t0, sought, found);
    enc.addi(t1, t1, 8);
    enc.addi(t2, t2, -1);
    enc.branch(BranchCond::Ne, t2, Reg::ZERO, search);
    enc.bind_label(miss);
    enc.li(t0, 0);
    enc.j(done);
    enc.bind_label(found);
    enc.li(t0, 1);
    enc.bind_label(done);
}

/// Leaves in `scratch` the code pointer of `tag`'s implementation for the object in the frame slot
/// `receiver`: its descriptor's itable is searched for `tag`, and a missing entry traps. ONE lookup
/// for both readers -- [`Inst::CallInterface`] calls the pointer and [`Inst::InterfaceFuncAddr`]
/// hands it to a delegate -- so the two cannot disagree about which implementation a receiver has.
/// Clobbers a0 and t0-t2.
fn emit_interface_target(enc: &mut Encoder, receiver: i32, tag: u32, scratch: Reg) {
    let (t0, t1, t2) = (Reg::T0, Reg::T1, Reg::T2);
    enc.li(Reg::A0, tag as i32);
    slot_load(enc, t0, receiver);
    enc.lw(t0, t0, -4);
    let array_form = enc.new_label();
    let have_itable = enc.new_label();
    enc.lw(t1, t0, 0);
    enc.srli(t1, t1, 24);
    enc.li(t2, (ARRAY_DESC_MARK >> 24) as i32);
    enc.branch(BranchCond::Eq, t1, t2, array_form);
    enc.lw(t1, t0, 4);
    enc.slli(t1, t1, 2);
    enc.addi(t1, t1, (DESC_HEADER_WORDS * 4) as i32);
    enc.j(have_itable);
    enc.bind_label(array_form);
    enc.li(t1, crate::resolver::ARRAY_ITABLE_OFFSET as i32);
    enc.bind_label(have_itable);
    enc.add(t1, t0, t1);
    enc.lw(t2, t1, 0);
    enc.addi(t1, t1, 4);
    let loop_top = enc.new_label();
    let notfound = enc.new_label();
    let found = enc.new_label();
    enc.bind_label(loop_top);
    enc.branch(BranchCond::Eq, t2, Reg::ZERO, notfound);
    enc.lw(scratch, t1, 0);
    enc.branch(BranchCond::Eq, scratch, Reg::A0, found);
    enc.addi(t1, t1, 8);
    enc.addi(t2, t2, -1);
    enc.j(loop_top);
    enc.bind_label(notfound);
    enc.ebreak();
    enc.bind_label(found);
    enc.lw(scratch, t1, 4);
    enc.add(scratch, t0, scratch);
}

/// Lowers one instruction in the all-spilled frame: load operands from their slots into `t0`-`t2`,
/// compute, store the result back to its slot. Mirrors [`lower_inst`] but slot-based; `t6` stays
/// the array-addressing scratch and a0-a7 carry call arguments.
#[allow(clippy::too_many_arguments)]
fn lower_inst_spilled(
    enc: &mut Encoder,
    slot: &impl Fn(ValueId) -> i32,
    value_types: &[MirType],
    func_labels: &[Label],
    result: ValueId,
    inst: &Inst,
    alloc: AllocSite,
    descriptors: &[TypeMeta],
    type_descs: &mut TypeDescs,
    type_desc_labels: &mut Vec<(TypeHandle, Label)>,
    literals: &mut LiteralPool<Label>,
    literal_words: &mut alloc::collections::BTreeMap<usize, Label>,
    byte_blobs: &mut Vec<(Label, Vec<u8>)>,
    desc_ptr_pool: &mut Vec<(TypeHandle, Label)>,
    func_ptr_pool: &mut Vec<(u32, Label)>,
    statics_ptr_pool: &mut Vec<((u32, i32), Label)>,
    externs: &mut Vec<alloc::string::String>,
    profile: RiscvProfile,
    relocs: &mut Vec<(u32, u32)>,
    relocate: bool,
    mc_off: i32,
    stubs: &mut CheckStubs<Label>,
    exhausted: Option<Label>,
) -> Result<(), LowerError> {
    let (t0, t1, t2) = (Reg::T0, Reg::T1, Reg::T2);
    let scratch = spilled_scratch(profile);
    match inst {
        Inst::Nop => enc.addi(Reg::ZERO, Reg::ZERO, 0),
        Inst::ConstInt { ty, value } => {
            enc.li(t0, *value as i32);
            slot_store(enc, t0, slot(result));
            if matches!(ty, MirType::I64 | MirType::F64) {
                enc.li(t0, (*value >> 32) as i32);
                slot_store(enc, t0, slot(result) + 4);
            }
        }
        Inst::Widen { value, signed } => {
            slot_load(enc, t0, slot(*value));
            slot_store(enc, t0, slot(result));
            if *signed {
                enc.srai(t0, t0, 31);
            } else {
                enc.li(t0, 0);
            }
            slot_store(enc, t0, slot(result) + 4);
        }
        Inst::Truncate { value } => {
            slot_load(enc, t0, slot(*value));
            slot_store(enc, t0, slot(result));
        }
        Inst::Binary { op, lhs, rhs } => {
            if is_i64(value_types, result) {
                let routine = int64_soft_routine(*op).or_else(|| {
                    (matches!(profile, RiscvProfile::Rv32ec) && matches!(op, BinOp::Mul))
                        .then_some("__muldi3")
                });
                if let Some(routine) = routine {
                    if !relocate {
                        return Err(LowerError::Unsupported);
                    }
                    let (a2, a3) = (
                        Reg::new(12).unwrap_or(Reg::ZERO),
                        Reg::new(13).unwrap_or(Reg::ZERO),
                    );
                    slot_load(enc, Reg::A0, slot(*lhs));
                    slot_load(enc, Reg::A1, slot(*lhs) + 4);
                    slot_load(enc, a2, slot(*rhs));
                    slot_load(enc, a3, slot(*rhs) + 4);
                    if is_divide_op(*op) {
                        emit_division_checks64(enc, *op, (Reg::A0, Reg::A1), (a2, a3), t0, stubs);
                    }
                    let target = EXTERN_SYMBOL_FLAG | intern_extern(externs, routine);
                    emit_call(enc, func_labels, relocs, relocate, target)?;
                    slot_store(enc, Reg::A0, slot(result));
                    slot_store(enc, Reg::A1, slot(result) + 4);
                } else {
                    emit_i64_binary(enc, slot, *op, result, *lhs, *rhs, profile)?;
                }
            } else if is_float(value_types, result) {
                let Some(routine) = soft_float_arith(*op, value_types.get(result.index())) else {
                    return Err(LowerError::Unsupported);
                };
                if !relocate {
                    return Err(LowerError::Unsupported);
                }
                if matches!(value_types.get(result.index()), Some(MirType::F64)) {
                    let (a2, a3) = (
                        Reg::new(12).unwrap_or(Reg::ZERO),
                        Reg::new(13).unwrap_or(Reg::ZERO),
                    );
                    slot_load(enc, Reg::A0, slot(*lhs));
                    slot_load(enc, Reg::A1, slot(*lhs) + 4);
                    slot_load(enc, a2, slot(*rhs));
                    slot_load(enc, a3, slot(*rhs) + 4);
                    let target = EXTERN_SYMBOL_FLAG | intern_extern(externs, routine);
                    emit_call(enc, func_labels, relocs, relocate, target)?;
                    slot_store(enc, Reg::A0, slot(result));
                    slot_store(enc, Reg::A1, slot(result) + 4);
                } else {
                    slot_load(enc, Reg::A0, slot(*lhs));
                    slot_load(enc, Reg::A1, slot(*rhs));
                    let target = EXTERN_SYMBOL_FLAG | intern_extern(externs, routine);
                    emit_call(enc, func_labels, relocs, relocate, target)?;
                    slot_store(enc, Reg::A0, slot(result));
                }
            } else if matches!(profile, RiscvProfile::Rv32ec) && is_soft_int_binop(*op) {
                slot_load(enc, Reg::A0, slot(*lhs));
                slot_load(enc, Reg::A1, slot(*rhs));
                emit_division_checks32(enc, *op, Reg::A0, Reg::A1, t0, stubs);
                let target = EXTERN_SYMBOL_FLAG | intern_extern(externs, soft_int_routine(*op));
                emit_call(enc, func_labels, relocs, relocate, target)?;
                slot_store(enc, Reg::A0, slot(result));
            } else {
                slot_load(enc, t0, slot(*lhs));
                slot_load(enc, t1, slot(*rhs));
                emit_division_checks32(enc, *op, t0, t1, t2, stubs);
                match op {
                    BinOp::Add => enc.add(t0, t0, t1),
                    BinOp::Sub => enc.sub(t0, t0, t1),
                    BinOp::And => enc.and(t0, t0, t1),
                    BinOp::Or => enc.or(t0, t0, t1),
                    BinOp::Xor => enc.xor(t0, t0, t1),
                    BinOp::Mul => enc.mul(t0, t0, t1),
                    BinOp::DivSigned => enc.div(t0, t0, t1),
                    BinOp::DivUnsigned => enc.divu(t0, t0, t1),
                    BinOp::RemSigned => enc.rem(t0, t0, t1),
                    BinOp::RemUnsigned => enc.remu(t0, t0, t1),
                    BinOp::Shl => enc.sll(t0, t0, t1),
                    BinOp::ShrSigned => enc.sra(t0, t0, t1),
                    BinOp::ShrUnsigned => enc.srl(t0, t0, t1),
                }
                slot_store(enc, t0, slot(result));
            }
        }
        Inst::Compare { op, lhs, rhs } => {
            if is_i64(value_types, *lhs) {
                emit_i64_compare(enc, slot, *op, result, *lhs, *rhs, profile)?;
            } else if is_float(value_types, *lhs) {
                if !relocate {
                    return Err(LowerError::Unsupported);
                }
                let (suffix, result_op) = float_compare_plan(*op);
                let is_f64 = matches!(value_types.get(lhs.index()), Some(MirType::F64));
                let name = alloc::format!("__{}{}2", suffix, if is_f64 { "df" } else { "sf" });
                if is_f64 {
                    let (a2, a3) = (
                        Reg::new(12).unwrap_or(Reg::ZERO),
                        Reg::new(13).unwrap_or(Reg::ZERO),
                    );
                    slot_load(enc, Reg::A0, slot(*lhs));
                    slot_load(enc, Reg::A1, slot(*lhs) + 4);
                    slot_load(enc, a2, slot(*rhs));
                    slot_load(enc, a3, slot(*rhs) + 4);
                } else {
                    slot_load(enc, Reg::A0, slot(*lhs));
                    slot_load(enc, Reg::A1, slot(*rhs));
                }
                let target = EXTERN_SYMBOL_FLAG | intern_extern(externs, &name);
                emit_call(enc, func_labels, relocs, relocate, target)?;
                materialize_compare(enc, t0, Reg::A0, Reg::ZERO, result_op);
                slot_store(enc, t0, slot(result));
            } else {
                slot_load(enc, t0, slot(*lhs));
                slot_load(enc, t1, slot(*rhs));
                materialize_compare(enc, t2, t0, t1, *op);
                slot_store(enc, t2, slot(result));
            }
        }
        Inst::Convert { value, kind } => {
            if let Some((routine, src_words, dst_words)) = soft_float_convert(*kind) {
                if !relocate {
                    return Err(LowerError::Unsupported);
                }
                slot_load(enc, Reg::A0, slot(*value));
                if src_words >= 2 {
                    slot_load(enc, Reg::A1, slot(*value) + 4);
                }
                let target = EXTERN_SYMBOL_FLAG | intern_extern(externs, routine);
                emit_call(enc, func_labels, relocs, relocate, target)?;
                slot_store(enc, Reg::A0, slot(result));
                if dst_words >= 2 {
                    slot_store(enc, Reg::A1, slot(result) + 4);
                }
            } else {
                slot_load(enc, t0, slot(*value));
                emit_convert(enc, t0, t0, *kind)?;
                slot_store(enc, t0, slot(result));
            }
        }
        Inst::CopyBlock { dst, src, size } => {
            slot_load(enc, t0, slot(*dst));
            slot_load(enc, t1, slot(*src));
            slot_load(enc, t2, slot(*size));
            emit_copy_block(enc, t0, t1, t2, profile);
        }
        Inst::FillBlock { dst, value, size } => {
            slot_load(enc, t0, slot(*dst));
            slot_load(enc, t1, slot(*value));
            slot_load(enc, t2, slot(*size));
            emit_fill_block(enc, t0, t1, t2);
        }
        Inst::StaticLoad { owner, offset } => {
            if let Some(MirType::ValueType { size, .. }) = value_types.get(result.index()).copied() {
                let full_words = size / 4;
                let rem = size % 4;
                check_static_copy_size(size)?;
                emit_static_addr(enc, t0, t1, owner, *offset, statics_ptr_pool, relocate)?;
                for w in 0..full_words {
                    enc.lw(t1, t0, (w * 4) as i32);
                    slot_store(enc, t1, slot(result) + (w * 4) as i32);
                }
                if rem != 0 {
                    slot_addr(enc, t2, slot(result));
                    for k in 0..rem {
                        let at = (full_words * 4 + k) as i32;
                        enc.lbu(t1, t0, at);
                        enc.sb(t1, t2, at);
                    }
                }
                return Ok(());
            }
            emit_static_addr(enc, t0, t1, owner, *offset, statics_ptr_pool, relocate)?;
            if matches!(value_types.get(result.index()), Some(MirType::I64 | MirType::F64)) {
                enc.lw(t1, t0, 4);
                slot_store(enc, t1, slot(result) + 4);
            }
            enc.lw(t0, t0, 0);
            slot_store(enc, t0, slot(result));
        }
        Inst::StaticAddr { owner, offset } => {
            emit_static_addr(enc, t0, t1, owner, *offset, statics_ptr_pool, relocate)?;
            slot_store(enc, t0, slot(result));
        }
        Inst::StaticStore {
            owner,
            offset,
            value,
        } => {
            if let Some(MirType::ValueType { size, .. }) = value_types.get(value.index()).copied() {
                let full_words = size / 4;
                let rem = size % 4;
                check_static_copy_size(size)?;
                emit_static_addr(enc, t0, t1, owner, *offset, statics_ptr_pool, relocate)?;
                for w in 0..full_words {
                    slot_load(enc, t1, slot(*value) + (w * 4) as i32);
                    enc.sw(t1, t0, (w * 4) as i32);
                }
                if rem != 0 {
                    slot_addr(enc, t2, slot(*value));
                    for k in 0..rem {
                        let at = (full_words * 4 + k) as i32;
                        enc.lbu(t1, t2, at);
                        enc.sb(t1, t0, at);
                    }
                }
                return Ok(());
            }
            emit_static_addr(enc, t0, t1, owner, *offset, statics_ptr_pool, relocate)?;
            slot_load(enc, t1, slot(*value));
            enc.sw(t1, t0, 0);
            if matches!(
                value_types.get(value.index()),
                Some(MirType::I64 | MirType::F64)
            ) {
                slot_load(enc, t1, slot(*value) + 4);
                enc.sw(t1, t0, 4);
            }
        }
        Inst::AllocArray2D {
            handle,
            dim0,
            dim1,
            element_size,
            element_kind,
            element,
            element_cast_class,
        } => {
            if matches!(profile, RiscvProfile::Rv32ec) && !element_size.is_power_of_two() {
                return Err(LowerError::Unsupported);
            }
            let desc_label = match type_desc_labels.iter().find(|(h, _)| h == handle) {
                Some((_, l)) => *l,
                None => {
                    let l = enc.new_label();
                    type_descs.push(DescEmit {
                        label: l,
                        vtable: descriptor_vtable(descriptors, *handle, externs),
                        words: alloc::vec![
                            crate::resolver::ARRAY_DESC_MARK | 2,
                            *element_kind,
                            0,
                            0,
                            0,
                            *element_cast_class
                        ],
                        itable: descriptor_itable(descriptors, *handle, externs),
                        base: descriptors
                            .iter()
                            .find(|m| m.handle == *handle)
                            .and_then(TypeMeta::descriptor_link),
                        element: *element,
                    });
                    type_desc_labels.push((*handle, l));
                    l
                }
            };
            slot_load(enc, t0, slot(*dim0));
            slot_load(enc, t1, slot(*dim1));
            emit_soft_mul32(enc, t2, t0, t1, scratch, profile);
            clamp_rectangular_count(enc, t2, 2, *element_size);
            if element_size.is_power_of_two() {
                enc.slli(t2, t2, element_size.trailing_zeros());
            } else {
                enc.li(t1, *element_size as i32);
                enc.mul(t2, t2, t1);
            }
            enc.addi(Reg::A0, t2, 8);
            emit_desc_words_addr(enc, Reg::A1, t0, *handle, desc_label, desc_ptr_pool, relocate);
            emit_alloc_call(enc, alloc, func_labels, relocs, relocate, stubs, exhausted)?;
            slot_load(enc, t0, slot(*dim0));
            enc.sw(t0, Reg::A0, 0);
            slot_load(enc, t0, slot(*dim1));
            enc.sw(t0, Reg::A0, 4);
            slot_store(enc, Reg::A0, slot(result));
        }
        Inst::Array2DLoad {
            array,
            index0,
            index1,
            element_size,
            signed,
        } => {
            if !matches!(*element_size, 1 | 2 | 4 | 8) {
                return Err(LowerError::Unsupported);
            }
            slot_load(enc, t0, slot(*array));
            slot_load(enc, t1, slot(*index0));
            slot_load(enc, t2, slot(*index1));
            emit_2d_element_address(
                enc,
                t0,
                t1,
                t2,
                *element_size,
                Reg::A0,
                Reg::A1,
                profile,
                stubs,
            );
            match (*element_size, *signed) {
                (1, true) => enc.lb(t0, scratch, 0),
                (1, false) => enc.lbu(t0, scratch, 0),
                (2, true) => enc.lh(t0, scratch, 0),
                (2, false) => enc.lhu(t0, scratch, 0),
                (8, _) => {
                    enc.lw(t0, scratch, 0);
                    slot_store(enc, t0, slot(result));
                    enc.lw(t0, scratch, 4);
                    slot_store(enc, t0, slot(result) + 4);
                    return Ok(());
                }
                _ => enc.lw(t0, scratch, 0),
            }
            slot_store(enc, t0, slot(result));
        }
        Inst::Array2DStore {
            array,
            index0,
            index1,
            value,
            element_size,
        } => {
            if !matches!(*element_size, 1 | 2 | 4 | 8) {
                return Err(LowerError::Unsupported);
            }
            slot_load(enc, t0, slot(*array));
            slot_load(enc, t1, slot(*index0));
            slot_load(enc, t2, slot(*index1));
            emit_2d_element_address(
                enc,
                t0,
                t1,
                t2,
                *element_size,
                Reg::A0,
                Reg::A1,
                profile,
                stubs,
            );
            slot_load(enc, t0, slot(*value));
            match *element_size {
                1 => enc.sb(t0, scratch, 0),
                2 => enc.sh(t0, scratch, 0),
                8 => {
                    enc.sw(t0, scratch, 0);
                    slot_load(enc, t0, slot(*value) + 4);
                    enc.sw(t0, scratch, 4);
                }
                _ => enc.sw(t0, scratch, 0),
            }
        }
        Inst::AllocArrayMD {
            handle,
            dims,
            element_size,
            element_kind,
            element,
            element_cast_class,
        } => {
            if matches!(profile, RiscvProfile::Rv32ec) {
                return Err(LowerError::Unsupported);
            }
            let n = dims.len() as i32;
            let header = 4 * n;
            let desc_label = match type_desc_labels.iter().find(|(h, _)| h == handle) {
                Some((_, l)) => *l,
                None => {
                    let l = enc.new_label();
                    type_descs.push(DescEmit {
                        label: l,
                        vtable: descriptor_vtable(descriptors, *handle, externs),
                        words: alloc::vec![
                            crate::resolver::ARRAY_DESC_MARK | u32::try_from(dims.len()).unwrap_or(1),
                            *element_kind,
                            0,
                            0,
                            0,
                            *element_cast_class
                        ],
                        itable: descriptor_itable(descriptors, *handle, externs),
                        base: descriptors
                            .iter()
                            .find(|m| m.handle == *handle)
                            .and_then(TypeMeta::descriptor_link),
                        element: *element,
                    });
                    type_desc_labels.push((*handle, l));
                    l
                }
            };
            slot_load(enc, t0, slot(dims[0]));
            for d in &dims[1..] {
                slot_load(enc, t1, slot(*d));
                enc.mul(t0, t0, t1);
            }
            clamp_rectangular_count(enc, t0, dims.len(), *element_size);
            if element_size.is_power_of_two() {
                enc.slli(t0, t0, element_size.trailing_zeros());
            } else {
                enc.li(t1, *element_size as i32);
                enc.mul(t0, t0, t1);
            }
            enc.addi(Reg::A0, t0, header);
            emit_desc_words_addr(enc, Reg::A1, t0, *handle, desc_label, desc_ptr_pool, relocate);
            emit_alloc_call(enc, alloc, func_labels, relocs, relocate, stubs, exhausted)?;
            for (k, d) in dims.iter().enumerate() {
                slot_load(enc, t0, slot(*d));
                enc.sw(t0, Reg::A0, 4 * k as i32);
            }
            slot_store(enc, Reg::A0, slot(result));
        }
        Inst::Array2DElemAddr {
            array,
            index0,
            index1,
            element_size,
        } => {
            if matches!(profile, RiscvProfile::Rv32ec) && !element_size.is_power_of_two() {
                return Err(LowerError::Unsupported);
            }
            slot_load(enc, t0, slot(*array));
            slot_load(enc, t1, slot(*index0));
            slot_load(enc, t2, slot(*index1));
            emit_2d_element_address(
                enc,
                t0,
                t1,
                t2,
                *element_size,
                Reg::A0,
                Reg::A1,
                profile,
                stubs,
            );
            slot_store(enc, scratch, slot(result));
        }
        Inst::ArrayMDElemAddr {
            array,
            indices,
            element_size,
        } => {
            if matches!(profile, RiscvProfile::Rv32ec) {
                return Err(LowerError::Unsupported);
            }
            slot_load(enc, t0, slot(*array));
            emit_md_element_address(enc, t0, t1, t2, scratch, slot, indices, *element_size, stubs);
            slot_store(enc, t1, slot(result));
        }
        Inst::ArrayMDLoad {
            array,
            indices,
            element_size,
            signed,
        } => {
            if matches!(profile, RiscvProfile::Rv32ec) || !matches!(*element_size, 1 | 2 | 4 | 8) {
                return Err(LowerError::Unsupported);
            }
            slot_load(enc, t0, slot(*array));
            emit_md_element_address(enc, t0, t1, t2, scratch, slot, indices, *element_size, stubs);
            match (*element_size, *signed) {
                (1, true) => enc.lb(t0, t1, 0),
                (1, false) => enc.lbu(t0, t1, 0),
                (2, true) => enc.lh(t0, t1, 0),
                (2, false) => enc.lhu(t0, t1, 0),
                (8, _) => {
                    enc.lw(t0, t1, 0);
                    slot_store(enc, t0, slot(result));
                    enc.lw(t0, t1, 4);
                    slot_store(enc, t0, slot(result) + 4);
                    return Ok(());
                }
                _ => enc.lw(t0, t1, 0),
            }
            slot_store(enc, t0, slot(result));
        }
        Inst::ArrayMDStore {
            array,
            indices,
            value,
            element_size,
        } => {
            if matches!(profile, RiscvProfile::Rv32ec) || !matches!(*element_size, 1 | 2 | 4 | 8) {
                return Err(LowerError::Unsupported);
            }
            slot_load(enc, t0, slot(*array));
            emit_md_element_address(enc, t0, t1, t2, scratch, slot, indices, *element_size, stubs);
            slot_load(enc, t0, slot(*value));
            match *element_size {
                1 => enc.sb(t0, t1, 0),
                2 => enc.sh(t0, t1, 0),
                8 => {
                    enc.sw(t0, t1, 0);
                    slot_load(enc, t0, slot(*value) + 4);
                    enc.sw(t0, t1, 4);
                }
                _ => enc.sw(t0, t1, 0),
            }
        }
        Inst::Load {
            address,
            width,
            signed,
        } => {
            slot_load(enc, t0, slot(*address));
            match (*width, *signed) {
                (1, true) => enc.lb(t1, t0, 0),
                (1, false) => enc.lbu(t1, t0, 0),
                (2, true) => enc.lh(t1, t0, 0),
                (2, false) => enc.lhu(t1, t0, 0),
                _ => enc.lw(t1, t0, 0),
            }
            slot_store(enc, t1, slot(result));
            if *width == 8 {
                enc.lw(t1, t0, 4);
                slot_store(enc, t1, slot(result) + 4);
            }
        }
        Inst::Store {
            address,
            value,
            width,
        } => {
            slot_load(enc, t0, slot(*address));
            slot_load(enc, t1, slot(*value));
            match *width {
                1 => enc.sb(t1, t0, 0),
                2 => enc.sh(t1, t0, 0),
                _ => enc.sw(t1, t0, 0),
            }
            if *width == 8 {
                slot_load(enc, t1, slot(*value) + 4);
                enc.sw(t1, t0, 4);
            }
        }
        Inst::NullCheck { object } => {
            slot_load(enc, t0, slot(*object));
            emit_null_test(enc, value_types, *object, t0, stubs);
        }
        Inst::FieldLoad { base, offset } => {
            let ptr = is_pointer(value_types, *base);
            if let Some((size, align)) = struct_under_a_word(value_types, result) {
                let from = if ptr {
                    slot_load(enc, t0, slot(*base));
                    emit_null_test(enc, value_types, *base, t0, stubs);
                    *offset
                } else {
                    slot_addr(enc, t0, slot(*base) + *offset as i32);
                    0
                };
                slot_addr(enc, t2, slot(result));
                copy_struct_by_units(enc, (t2, 0), (t0, from), (size, align), t1, profile);
            } else if let Some((full_words, rem)) = value_type_copy_extent(value_types, result) {
                if ptr {
                    slot_load(enc, t0, slot(*base));
                    emit_null_test(enc, value_types, *base, t0, stubs);
                }
                for w in 0..full_words {
                    let foff = *offset + w * 4;
                    if ptr {
                        load_word_at(enc, t1, t0, foff as i32);
                    } else {
                        slot_load(enc, t1, slot(*base) + foff as i32);
                    }
                    slot_store(enc, t1, slot(result) + (w * 4) as i32);
                }
                for k in 0..rem {
                    let at = full_words * 4 + k;
                    if ptr {
                        let (addr, off) = pointer_operand(enc, t0, (*offset + at) as i32, scratch);
                        enc.lbu(t1, addr, off);
                    } else {
                        slot_load_byte(enc, t1, slot(*base) + (*offset + at) as i32);
                    }
                    slot_store_byte(enc, t1, slot(result) + at as i32);
                }
            } else if ptr {
                slot_load(enc, t0, slot(*base));
                emit_null_test(enc, value_types, *base, t0, stubs);
                load_word_at(enc, t1, t0, *offset as i32);
                slot_store(enc, t1, slot(result));
            } else {
                slot_load(enc, t1, slot(*base) + *offset as i32);
                slot_store(enc, t1, slot(result));
            }
        }
        Inst::FieldStore {
            base,
            offset,
            value,
        } => {
            let ptr = is_pointer(value_types, *base);
            if let Some((size, align)) = struct_under_a_word(value_types, *value) {
                let to = if ptr {
                    slot_load(enc, t0, slot(*base));
                    emit_null_test(enc, value_types, *base, t0, stubs);
                    *offset
                } else {
                    slot_addr(enc, t0, slot(*base) + *offset as i32);
                    0
                };
                slot_addr(enc, t2, slot(*value));
                copy_struct_by_units(enc, (t0, to), (t2, 0), (size, align), t1, profile);
            } else if let Some((full_words, rem)) = value_type_copy_extent(value_types, *value) {
                if ptr {
                    slot_load(enc, t0, slot(*base));
                    emit_null_test(enc, value_types, *base, t0, stubs);
                }
                for w in 0..full_words {
                    let foff = *offset + w * 4;
                    slot_load(enc, t1, slot(*value) + (w * 4) as i32);
                    if ptr {
                        store_word_at(enc, t1, t0, foff as i32, scratch);
                    } else {
                        slot_store(enc, t1, slot(*base) + foff as i32);
                    }
                }
                for k in 0..rem {
                    let at = full_words * 4 + k;
                    slot_load_byte(enc, t1, slot(*value) + at as i32);
                    if ptr {
                        let (addr, off) = pointer_operand(enc, t0, (*offset + at) as i32, scratch);
                        enc.sb(t1, addr, off);
                    } else {
                        slot_store_byte(enc, t1, slot(*base) + (*offset + at) as i32);
                    }
                }
            } else if ptr {
                slot_load(enc, t0, slot(*base));
                emit_null_test(enc, value_types, *base, t0, stubs);
                slot_load(enc, t1, slot(*value));
                store_word_at(enc, t1, t0, *offset as i32, scratch);
            } else {
                slot_load(enc, t1, slot(*value));
                slot_store(enc, t1, slot(*base) + *offset as i32);
            }
        }
        Inst::FieldLoadNarrow {
            base,
            offset,
            size,
            signed,
        } => {
            if is_pointer(value_types, *base) {
                slot_load(enc, t0, slot(*base));
                emit_null_test(enc, value_types, *base, t0, stubs);
            } else {
                slot_addr(enc, t0, slot(*base));
            }
            let (addr, off) = pointer_operand(enc, t0, *offset as i32, scratch);
            match (*size, *signed) {
                (1, false) => enc.lbu(t1, addr, off),
                (1, true) => enc.lb(t1, addr, off),
                (2, false) => enc.lhu(t1, addr, off),
                (2, true) => enc.lh(t1, addr, off),
                _ => return Err(LowerError::Unsupported),
            }
            slot_store(enc, t1, slot(result));
        }
        Inst::FieldStoreNarrow {
            base,
            offset,
            value,
            size,
        } => {
            if is_pointer(value_types, *base) {
                slot_load(enc, t0, slot(*base));
                emit_null_test(enc, value_types, *base, t0, stubs);
            } else {
                slot_addr(enc, t0, slot(*base));
            }
            slot_load(enc, t1, slot(*value));
            let (addr, off) = pointer_operand(enc, t0, *offset as i32, scratch);
            match *size {
                1 => enc.sb(t1, addr, off),
                2 => enc.sh(t1, addr, off),
                _ => return Err(LowerError::Unsupported),
            }
        }
        Inst::FieldAddr { base, offset } => {
            if is_pointer(value_types, *base) {
                slot_load(enc, t0, slot(*base));
                emit_null_test(enc, value_types, *base, t0, stubs);
                let (addr, off) = pointer_operand(enc, t0, *offset as i32, scratch);
                enc.addi(t1, addr, off);
            } else {
                slot_addr(enc, t1, slot(*base) + *offset as i32);
            }
            slot_store(enc, t1, slot(result));
        }
        Inst::InitStruct => {
            let words = slot_words(value_types, result);
            enc.li(t0, 0);
            for w in 0..words {
                slot_store(enc, t0, slot(result) + (w * 4) as i32);
            }
        }
        Inst::CopyStruct { src } => {
            let words = slot_words(value_types, result);
            for w in 0..words {
                let off = (w * 4) as i32;
                slot_load(enc, t0, slot(*src) + off);
                slot_store(enc, t0, slot(result) + off);
            }
        }
        Inst::ArrayLoad {
            array,
            index,
            element_size,
            signed,
        } => {
            if !matches!(*element_size, 1 | 2 | 4 | 8) {
                return Err(LowerError::Unsupported);
            }
            slot_load(enc, t0, slot(*array));
            slot_load(enc, t1, slot(*index));
            emit_element_address(enc, t0, t1, *element_size, profile, stubs);
            match (*element_size, *signed) {
                (1, true) => enc.lb(t2, scratch, 4),
                (1, false) => enc.lbu(t2, scratch, 4),
                (2, true) => enc.lh(t2, scratch, 4),
                (2, false) => enc.lhu(t2, scratch, 4),
                (8, _) => {
                    enc.lw(t2, scratch, 4);
                    slot_store(enc, t2, slot(result));
                    enc.lw(t2, scratch, 8);
                    slot_store(enc, t2, slot(result) + 4);
                    return Ok(());
                }
                _ => enc.lw(t2, scratch, 4),
            }
            slot_store(enc, t2, slot(result));
        }
        Inst::ArrayStore {
            array,
            index,
            value,
            element_size,
        } => {
            if !matches!(*element_size, 1 | 2 | 4 | 8) {
                return Err(LowerError::Unsupported);
            }
            slot_load(enc, t0, slot(*array));
            slot_load(enc, t1, slot(*index));
            emit_element_address(enc, t0, t1, *element_size, profile, stubs);
            if *element_size == 8 {
                slot_load(enc, t2, slot(*value));
                enc.sw(t2, scratch, 4);
                slot_load(enc, t2, slot(*value) + 4);
                enc.sw(t2, scratch, 8);
                return Ok(());
            }
            slot_load(enc, t2, slot(*value));
            match *element_size {
                1 => enc.sb(t2, scratch, 4),
                2 => enc.sh(t2, scratch, 4),
                _ => enc.sw(t2, scratch, 4),
            }
        }
        Inst::ArrayElemAddr {
            array,
            index,
            element_size,
        } => {
            slot_load(enc, t0, slot(*array));
            slot_load(enc, t1, slot(*index));
            emit_element_address(enc, t0, t1, *element_size, profile, stubs);
            enc.addi(t2, scratch, 4);
            slot_store(enc, t2, slot(result));
        }
        Inst::Alloc {
            handle,
            payload_size,
            ref_offsets,
        } => {
            let desc_label = descriptor_label(
                enc,
                *handle,
                descriptors,
                *payload_size,
                ref_offsets,
                type_descs,
                type_desc_labels,
                externs,
            );
            enc.li(Reg::A0, *payload_size as i32);
            emit_desc_words_addr(enc, Reg::A1, t0, *handle, desc_label, desc_ptr_pool, relocate);
            emit_alloc_call(enc, alloc, func_labels, relocs, relocate, stubs, exhausted)?;
            slot_store(enc, Reg::A0, slot(result));
        }
        Inst::AllocLike {
            proto,
            payload_size,
        } => {
            slot_load(enc, t0, slot(*proto));
            enc.lw(Reg::A1, t0, -4);
            enc.li(Reg::A0, *payload_size as i32);
            emit_alloc_call(enc, alloc, func_labels, relocs, relocate, stubs, exhausted)?;
            slot_store(enc, Reg::A0, slot(result));
        }
        Inst::AllocDescribed {
            descriptor,
            payload_size,
        } => {
            slot_load(enc, Reg::A1, slot(*descriptor));
            slot_load(enc, Reg::A0, slot(*payload_size));
            emit_alloc_call(enc, alloc, func_labels, relocs, relocate, stubs, exhausted)?;
            slot_store(enc, Reg::A0, slot(result));
        }
        Inst::AllocArray {
            handle,
            element,
            length,
            element_size,
            element_kind,
            element_cast_class,
        } => {
            let desc_label = match type_desc_labels.iter().find(|(h, _)| h == handle) {
                Some((_, l)) => *l,
                None => {
                    let l = enc.new_label();
                    type_descs.push(DescEmit {
                        label: l,
                        vtable: descriptor_vtable(descriptors, *handle, externs),
                        words: alloc::vec![
                            ARRAY_DESC_MARK | 1,
                            *element_kind,
                            element.map_or(0, |e| descriptor_tag(descriptors, e)),
                            0,
                            0,
                            *element_cast_class,
                        ],
                        itable: descriptor_itable(descriptors, *handle, externs),
                        base: descriptors
                            .iter()
                            .find(|m| m.handle == *handle)
                            .and_then(TypeMeta::descriptor_link),
                        element: *element,
                    });
                    type_desc_labels.push((*handle, l));
                    l
                }
            };
            slot_load(enc, t0, slot(*length));
            if element_size.is_power_of_two() {
                enc.slli(t0, t0, element_size.trailing_zeros());
            } else {
                enc.li(t1, *element_size as i32);
                enc.mul(t0, t0, t1);
            }
            enc.addi(Reg::A0, t0, 4);
            emit_desc_words_addr(enc, Reg::A1, t0, *handle, desc_label, desc_ptr_pool, relocate);
            emit_alloc_call(enc, alloc, func_labels, relocs, relocate, stubs, exhausted)?;
            slot_load(enc, t0, slot(*length));
            enc.sw(t0, Reg::A0, 0);
            slot_store(enc, Reg::A0, slot(result));
        }
        Inst::Call { callee, args } => {
            let first = emit_sret_arg(enc, slot, value_types, result);
            marshal_call_args(enc, slot, value_types, args, first, profile, spilled_scratch(profile))?;
            emit_call(enc, func_labels, relocs, relocate, *callee)?;
            if first == 0 {
                store_call_result(enc, slot, value_types, result);
            }
        }
        Inst::CallNative { symbol, args } => {
            if !relocate {
                return Err(LowerError::Unsupported);
            }
            let first = emit_sret_arg(enc, slot, value_types, result);
            marshal_call_args(enc, slot, value_types, args, first, profile, spilled_scratch(profile))?;
            emit_call(
                enc,
                func_labels,
                relocs,
                relocate,
                EXTERN_SYMBOL_FLAG | *symbol,
            )?;
            if exhausted.is_some() || matches!(alloc, AllocSite::Extern(id) if id == *symbol) {
                check_allocation_result(enc, stubs, exhausted);
            }
            if first == 0 {
                store_call_result(enc, slot, value_types, result);
            }
        }
        Inst::FuncAddr { func } => {
            if relocate {
                let word = match func_ptr_pool.iter().find(|(f, _)| f == func) {
                    Some((_, l)) => *l,
                    None => {
                        let l = enc.new_label();
                        func_ptr_pool.push((*func, l));
                        l
                    }
                };
                enc.la(t0, word);
                enc.lw(t1, t0, 0);
                enc.add(t0, t0, t1);
            } else {
                let label = *func_labels
                    .get(*func as usize)
                    .ok_or(LowerError::ControlFlowUnsupported)?;
                enc.la(t0, label);
            }
            slot_store(enc, t0, slot(result));
        }
        Inst::CallIndirect { target, args, .. } => {
            slot_load(enc, scratch, slot(*target));
            marshal_call_args(enc, slot, value_types, args, 0, profile, t0)?;
            enc.jalr(Reg::RA, scratch, 0);
            store_call_result(enc, slot, value_types, result);
        }
        Inst::InvokeDelegate { delegate, args, .. } => {
            let mloop = enc.new_label();
            let multi = enc.new_label();
            let dispatch = enc.new_label();
            let static_call = enc.new_label();
            let do_call = enc.new_label();
            let mdone = enc.new_label();
            let wide = value_words(value_types, result) >= 2;
            slot_store(enc, Reg::ZERO, mc_off);
            emit_static_addr(
                enc,
                t0,
                t1,
                &StaticOwner::Own,
                crate::cil::G_EXCEPTION_TAG_OFFSET,
                statics_ptr_pool,
                relocate,
            )?;
            enc.lw(t1, t0, 0);
            slot_store(enc, t1, mc_off + 8);
            slot_load(enc, t2, slot(*delegate));
            enc.branch(BranchCond::Ne, t2, Reg::ZERO, mloop);
            enc.li(t1, InlineCheck::NullReference.tag() as i32);
            enc.sw(t1, t0, 0);
            enc.sw(Reg::ZERO, t0, crate::cil::G_EXCEPTION_MESSAGE_OFFSET as i32);
            slot_store(enc, Reg::ZERO, mc_off + 4);
            if wide {
                slot_store(enc, Reg::ZERO, mc_off + 12);
            }
            enc.j(mdone);
            enc.bind_label(mloop);
            slot_load(enc, t0, slot(*delegate));
            enc.lw(t1, t0, 8);
            enc.branch(BranchCond::Ne, t1, Reg::ZERO, multi);
            slot_load(enc, t2, mc_off);
            enc.branch(BranchCond::Ne, t2, Reg::ZERO, mdone);
            enc.j(dispatch);
            enc.bind_label(multi);
            enc.lw(t2, t1, 0);
            slot_load(enc, t0, mc_off);
            enc.branch(BranchCond::GeU, t0, t2, mdone);
            enc.slli(t0, t0, 2);
            enc.add(t0, t1, t0);
            enc.lw(t0, t0, 4);
            enc.bind_label(dispatch);
            enc.lw(scratch, t0, 4);
            enc.lw(t1, t0, 0);
            enc.branch(BranchCond::Eq, t1, Reg::ZERO, static_call);
            enc.mv(Reg::A0, t1);
            marshal_call_args(enc, slot, value_types, args, 1, profile, t0)?;
            enc.j(do_call);
            enc.bind_label(static_call);
            marshal_call_args(enc, slot, value_types, args, 0, profile, t0)?;
            enc.bind_label(do_call);
            enc.jalr(Reg::RA, scratch, 0);
            slot_store(enc, Reg::A0, mc_off + 4);
            if wide {
                slot_store(enc, Reg::A1, mc_off + 12);
            }
            emit_static_addr(
                enc,
                t0,
                t1,
                &StaticOwner::Own,
                crate::cil::G_EXCEPTION_TAG_OFFSET,
                statics_ptr_pool,
                relocate,
            )?;
            enc.lw(t0, t0, 0);
            slot_load(enc, t1, mc_off + 8);
            enc.branch(BranchCond::Ne, t0, t1, mdone);
            slot_load(enc, t0, mc_off);
            enc.addi(t0, t0, 1);
            slot_store(enc, t0, mc_off);
            enc.j(mloop);
            enc.bind_label(mdone);
            slot_load(enc, Reg::A0, mc_off + 4);
            if wide {
                slot_load(enc, Reg::A1, mc_off + 12);
            }
            store_call_result(enc, slot, value_types, result);
        }
        Inst::CallVirtual {
            slot: vslot, args, ..
        } => {
            let receiver = *args.first().ok_or(LowerError::ControlFlowUnsupported)?;
            let entry_off = vslot
                .checked_mul(4)
                .and_then(|x| x.checked_add(4))
                .filter(|&o| o <= 2047)
                .ok_or(LowerError::Unsupported)?;
            slot_load(enc, t0, slot(receiver));
            enc.lw(t0, t0, -4);
            enc.lw(t1, t0, -(entry_off as i32));
            enc.add(scratch, t0, t1);
            marshal_call_args(enc, slot, value_types, args, 0, profile, t0)?;
            enc.jalr(Reg::RA, scratch, 0);
            store_call_result(enc, slot, value_types, result);
        }
        Inst::CallInterface { tag, args, .. } => {
            let receiver = *args.first().ok_or(LowerError::ControlFlowUnsupported)?;
            emit_interface_target(enc, slot(receiver), *tag, scratch);
            marshal_call_args(enc, slot, value_types, args, 0, profile, t0)?;
            enc.jalr(Reg::RA, scratch, 0);
            store_call_result(enc, slot, value_types, result);
        }
        Inst::VirtualFuncAddr {
            object,
            slot: vslot,
            ..
        } => {
            let entry_off = vslot
                .checked_mul(4)
                .and_then(|x| x.checked_add(4))
                .filter(|&o| o <= 2047)
                .ok_or(LowerError::Unsupported)?;
            slot_load(enc, t0, slot(*object));
            enc.lw(t0, t0, -4);
            enc.lw(t1, t0, -(entry_off as i32));
            enc.add(t0, t0, t1);
            slot_store(enc, t0, slot(result));
        }
        Inst::InterfaceFuncAddr { object, tag } => {
            emit_interface_target(enc, slot(*object), *tag, scratch);
            slot_store(enc, scratch, slot(result));
        }
        Inst::LoadTypeDesc { object } => {
            let not_null = enc.new_label();
            slot_load(enc, t0, slot(*object));
            enc.branch(BranchCond::Eq, t0, Reg::ZERO, not_null);
            enc.lw(t0, t0, -4);
            enc.bind_label(not_null);
            slot_store(enc, t0, slot(result));
        }
        Inst::TypeDescAddr { handle } => {
            let desc_label = descriptor_label(
                enc,
                *handle,
                descriptors,
                0,
                &[],
                type_descs,
                type_desc_labels,
                externs,
            );
            emit_desc_words_addr(enc, t0, t1, *handle, desc_label, desc_ptr_pool, relocate);
            slot_store(enc, t0, slot(result));
        }
        Inst::CastClassScan { args } => {
            let start = *args.first().ok_or(LowerError::ControlFlowUnsupported)?;
            let target = *args.get(1).ok_or(LowerError::ControlFlowUnsupported)?;
            slot_load(enc, t0, slot(start));
            slot_load(enc, t1, slot(target));
            let search = enc.new_label();
            let found = enc.new_label();
            let miss = enc.new_label();
            let done = enc.new_label();
            enc.branch(BranchCond::Eq, t0, Reg::ZERO, miss);
            enc.bind_label(search);
            enc.branch(BranchCond::Eq, t0, t1, found);
            enc.lw(t2, t0, 12);
            enc.branch(BranchCond::Eq, t2, Reg::ZERO, miss);
            enc.add(t0, t0, t2);
            enc.j(search);
            enc.bind_label(found);
            enc.li(t0, 1);
            enc.j(done);
            enc.bind_label(miss);
            enc.li(t0, 0);
            enc.bind_label(done);
            slot_store(enc, t0, slot(result));
        }
        Inst::TypeName { descriptor } => {
            let class = enc.new_label();
            let walk = enc.new_label();
            let miss = enc.new_label();
            let done = enc.new_label();
            slot_load(enc, t0, slot(*descriptor));
            enc.branch(BranchCond::Eq, t0, Reg::ZERO, miss);
            enc.lw(t1, t0, 0);
            enc.srli(t1, t1, 24);
            enc.li(t2, (ARRAY_DESC_MARK >> 24) as i32);
            enc.branch(BranchCond::Ne, t1, t2, class);
            enc.addi(t1, t0, crate::resolver::ARRAY_ITABLE_OFFSET as i32);
            enc.j(walk);
            enc.bind_label(class);
            enc.lw(t1, t0, 4);
            enc.slli(t1, t1, 2);
            enc.addi(t1, t1, 16);
            enc.add(t1, t0, t1);
            enc.bind_label(walk);
            enc.lw(t2, t1, 0);
            enc.slli(t2, t2, 3);
            enc.add(t1, t1, t2);
            enc.lw(t2, t1, 4);
            enc.branch(BranchCond::Eq, t2, Reg::ZERO, miss);
            enc.add(t0, t0, t2);
            enc.j(done);
            enc.bind_label(miss);
            enc.li(t0, 0);
            enc.bind_label(done);
            slot_store(enc, t0, slot(result));
        }
        Inst::TypeObject { descriptor } => {
            if !relocate {
                return Err(LowerError::Unsupported);
            }
            let class = enc.new_label();
            let walk = enc.new_label();
            let done = enc.new_label();
            slot_load(enc, t0, slot(*descriptor));
            enc.branch(BranchCond::Eq, t0, Reg::ZERO, done);
            enc.lw(t1, t0, 0);
            enc.srli(t1, t1, 24);
            enc.li(t2, (ARRAY_DESC_MARK >> 24) as i32);
            enc.branch(BranchCond::Ne, t1, t2, class);
            enc.addi(t1, t0, crate::resolver::ARRAY_ITABLE_OFFSET as i32);
            enc.j(walk);
            enc.bind_label(class);
            enc.lw(t1, t0, 4);
            enc.slli(t1, t1, 2);
            enc.addi(t1, t1, 16);
            enc.add(t1, t0, t1);
            enc.bind_label(walk);
            enc.lw(t2, t1, 0);
            enc.slli(t2, t2, 3);
            enc.add(t0, t1, t2);
            enc.addi(t0, t0, 12);
            enc.bind_label(done);
            slot_store(enc, t0, slot(result));
        }
        Inst::InterfaceHasTag { descriptor, tag } => {
            emit_interface_type_test(enc, slot(*descriptor), scratch, |enc| {
                enc.li(scratch, *tag as i32);
            });
            slot_store(enc, t0, slot(result));
        }
        Inst::InterfaceHasArrayElementTag {
            descriptor,
            array_descriptor,
        } => {
            emit_interface_type_test(enc, slot(*descriptor), scratch, |enc| {
                slot_load(enc, scratch, slot(*array_descriptor));
                enc.lw(scratch, scratch, crate::resolver::ARRAY_CAST_CLASS_OFFSET as i32);
            });
            slot_store(enc, t0, slot(result));
        }
        Inst::DescriptorWord { descriptor, offset } => {
            let done = enc.new_label();
            slot_load(enc, t0, slot(*descriptor));
            enc.branch(BranchCond::Eq, t0, Reg::ZERO, done);
            enc.lw(t0, t0, *offset as i32);
            enc.bind_label(done);
            slot_store(enc, t0, slot(result));
        }
        Inst::StringLiteral { utf16 } => {
            let (id, label) = literals.intern(utf16, || enc.new_label()).map_err(|e| {
                LowerError::UnencodableStringUnit {
                    unit: e.unit,
                    index: e.index,
                }
            })?;
            if relocate {
                // The linker can move the object independently of this
                // method. Add the relocated difference to the word's address.
                let word = *literal_words.entry(id).or_insert_with(|| enc.new_label());
                enc.la(t0, word);
                enc.lw(t1, t0, 0);
                enc.add(t0, t0, t1);
            } else {
                enc.la(t0, label);
            }
            slot_store(enc, t0, slot(result));
        }
        Inst::DataAddr { bytes } => {
            let label = match byte_blobs.iter().find(|(_, b)| b.as_slice() == bytes.as_ref()) {
                Some((l, _)) => *l,
                None => {
                    let l = enc.new_label();
                    byte_blobs.push((l, bytes.to_vec()));
                    l
                }
            };
            enc.la(t0, label);
            slot_store(enc, t0, slot(result));
        }
        Inst::PInvoke { .. }
        | Inst::ArrayStoreTypeTest { .. }
        | Inst::StringEquals { .. }
        | Inst::StringConcat { .. }
        | Inst::IntToString { .. } => return Err(LowerError::Unsupported),
        Inst::TypeDescLiteral { handle, words, element, .. } => {
            let (_, _, _) = crate::resolver::array_header(words).ok_or(LowerError::Unsupported)?;
            let handle = TypeHandle(*handle);
            let element = element.map(TypeHandle);
            // A pointer named only by an array literal still needs its
            // entire pointee chain. Stage it before lay_base_chains runs.
            if crate::resolver::is_reflected_array(handle)
                && let Some(ty) = element
                && descriptors.iter().any(|m| m.handle == ty && m.pointee.is_some())
            {
                descriptor_label(enc, ty, descriptors, 0, &[], type_descs, type_desc_labels, externs);
            }
            let label = descriptor_label(
                enc, handle, descriptors, 0, &[], type_descs, type_desc_labels, externs,
            );
            let index = type_desc_labels.iter().position(|(h, _)| *h == handle).unwrap();
            let desc = &mut type_descs[index];
            desc.words = words.to_vec();
            desc.words[2] = element.map_or(0, |e| descriptor_tag(descriptors, e));
            desc.element = element;
            emit_desc_words_addr(enc, t0, t1, handle, label, desc_ptr_pool, relocate);
            slot_store(enc, t0, slot(result));
        }
        Inst::SemihostWrite { text } => {
            if !relocate {
                return Err(LowerError::Unsupported);
            }
            let bytes: &[u8] = match text.split_last() {
                Some((0, head)) => head,
                _ => text,
            };
            let label = match byte_blobs.iter().find(|(_, b)| b.as_slice() == bytes) {
                Some((l, _)) => *l,
                None => {
                    let l = enc.new_label();
                    byte_blobs.push((l, bytes.to_vec()));
                    l
                }
            };
            enc.la(Reg::A0, label);
            enc.li(Reg::A1, bytes.len() as i32);
            let symbol = intern_extern(externs, CONSOLE_WRITE_BYTES);
            emit_call(
                enc,
                func_labels,
                relocs,
                relocate,
                EXTERN_SYMBOL_FLAG | symbol,
            )?;
        }
        Inst::WriteInt { .. } => return Err(LowerError::Unsupported),
        Inst::PyIntrinsic { .. } | Inst::LocalAlloc { .. } => return Err(LowerError::Unsupported),
    }
    Ok(())
}

/// Emits an int64 (two-word) arithmetic/bitwise op over slot pairs: the lo word at `slot(v)`, the hi
/// at `slot(v)+4`. Add/Sub propagate the carry/borrow via `sltu`; And/Or/Xor are per-word. Mul (needs
/// `mulhu` + cross terms), the shifts (a barrel across words), and div/rem (a soft `__divdi3`) are
/// deferred -- an int64 form of those rejects as `Unsupported`.
fn emit_i64_binary(
    enc: &mut Encoder,
    slot: &impl Fn(ValueId) -> i32,
    op: BinOp,
    result: ValueId,
    lhs: ValueId,
    rhs: ValueId,
    profile: RiscvProfile,
) -> Result<(), LowerError> {
    let (t0, t1, t2, carry) = (Reg::T0, Reg::T1, Reg::T2, spilled_scratch(profile));
    match op {
        BinOp::Add => {
            slot_load(enc, t0, slot(lhs));
            slot_load(enc, t1, slot(rhs));
            enc.add(t2, t0, t1);
            enc.sltu(carry, t2, t0);
            slot_store(enc, t2, slot(result));
            slot_load(enc, t0, slot(lhs) + 4);
            slot_load(enc, t1, slot(rhs) + 4);
            enc.add(t0, t0, t1);
            enc.add(t0, t0, carry);
            slot_store(enc, t0, slot(result) + 4);
        }
        BinOp::Sub => {
            slot_load(enc, t0, slot(lhs));
            slot_load(enc, t1, slot(rhs));
            enc.sltu(carry, t0, t1);
            enc.sub(t2, t0, t1);
            slot_store(enc, t2, slot(result));
            slot_load(enc, t0, slot(lhs) + 4);
            slot_load(enc, t1, slot(rhs) + 4);
            enc.sub(t0, t0, t1);
            enc.sub(t0, t0, carry);
            slot_store(enc, t0, slot(result) + 4);
        }
        BinOp::And | BinOp::Or | BinOp::Xor => {
            for off in [0i32, 4] {
                slot_load(enc, t0, slot(lhs) + off);
                slot_load(enc, t1, slot(rhs) + off);
                match op {
                    BinOp::And => enc.and(t0, t0, t1),
                    BinOp::Or => enc.or(t0, t0, t1),
                    _ => enc.xor(t0, t0, t1),
                }
                slot_store(enc, t0, slot(result) + off);
            }
        }
        BinOp::Mul => {
            let acc = arg_reg(0).ok_or(LowerError::ControlFlowUnsupported)?;
            slot_load(enc, t0, slot(lhs));
            slot_load(enc, t1, slot(rhs));
            enc.mul(t2, t0, t1);
            slot_store(enc, t2, slot(result));
            enc.mulhu(t2, t0, t1);
            slot_load(enc, acc, slot(rhs) + 4);
            enc.mul(acc, t0, acc);
            enc.add(t2, t2, acc);
            slot_load(enc, acc, slot(lhs) + 4);
            enc.mul(acc, acc, t1);
            enc.add(t2, t2, acc);
            slot_store(enc, t2, slot(result) + 4);
        }
        BinOp::Shl | BinOp::ShrSigned | BinOp::ShrUnsigned => {
            emit_i64_shift(enc, slot, op, result, lhs, rhs, profile)?;
        }
        _ => return Err(LowerError::Unsupported),
    }
    Ok(())
}

/// Emits an int64 (two-word) variable shift over slot pairs. The amount is the low word of `rhs`
/// (0-63). Three cases: `sh == 0` copies the input; `1 <= sh < 32` shifts each word and folds the
/// bits crossing the word boundary; `sh >= 32` shifts by `sh - 32` across the words and zero/sign
/// fills the vacated word. A left shift fills the low word with 0; a logical right the high with 0;
/// an arithmetic right the high with the sign.
fn emit_i64_shift(
    enc: &mut Encoder,
    slot: &impl Fn(ValueId) -> i32,
    op: BinOp,
    result: ValueId,
    lhs: ValueId,
    rhs: ValueId,
    profile: RiscvProfile,
) -> Result<(), LowerError> {
    let (lo, hi, sh, tmp) = (Reg::T0, Reg::T1, Reg::T2, spilled_scratch(profile));
    let lo_out = arg_reg(0).ok_or(LowerError::ControlFlowUnsupported)?;
    let hi_out = arg_reg(1).ok_or(LowerError::ControlFlowUnsupported)?;
    slot_load(enc, lo, slot(lhs));
    slot_load(enc, hi, slot(lhs) + 4);
    slot_load(enc, sh, slot(rhs));
    let ge32 = enc.new_label();
    let small = enc.new_label();
    let store = enc.new_label();
    enc.andi(tmp, sh, 32);
    enc.branch(BranchCond::Ne, tmp, Reg::ZERO, ge32);
    enc.branch(BranchCond::Ne, sh, Reg::ZERO, small);
    enc.mv(lo_out, lo);
    enc.mv(hi_out, hi);
    enc.j(store);
    enc.bind_label(small);
    enc.li(tmp, 32);
    enc.sub(tmp, tmp, sh);
    match op {
        BinOp::Shl => {
            enc.sll(hi_out, hi, sh);
            enc.srl(tmp, lo, tmp);
            enc.or(hi_out, hi_out, tmp);
            enc.sll(lo_out, lo, sh);
        }
        BinOp::ShrUnsigned => {
            enc.srl(lo_out, lo, sh);
            enc.sll(tmp, hi, tmp);
            enc.or(lo_out, lo_out, tmp);
            enc.srl(hi_out, hi, sh);
        }
        BinOp::ShrSigned => {
            enc.srl(lo_out, lo, sh);
            enc.sll(tmp, hi, tmp);
            enc.or(lo_out, lo_out, tmp);
            enc.sra(hi_out, hi, sh);
        }
        _ => return Err(LowerError::Unsupported),
    }
    enc.j(store);
    enc.bind_label(ge32);
    enc.andi(sh, sh, 31);
    match op {
        BinOp::Shl => {
            enc.sll(hi_out, lo, sh);
            enc.li(lo_out, 0);
        }
        BinOp::ShrUnsigned => {
            enc.srl(lo_out, hi, sh);
            enc.li(hi_out, 0);
        }
        BinOp::ShrSigned => {
            enc.sra(lo_out, hi, sh);
            enc.srai(hi_out, hi, 31);
        }
        _ => return Err(LowerError::Unsupported),
    }
    enc.bind_label(store);
    slot_store(enc, lo_out, slot(result));
    slot_store(enc, hi_out, slot(result) + 4);
    Ok(())
}

/// Emits an int64 comparison over slot pairs, producing an `int32` 0/1. Equality XORs both words and
/// tests the union for zero; an ordering compares the hi word (signed for a signed op, unsigned
/// otherwise) and, when the hi words are equal, the lo word unsigned -- with the operands swapped for
/// `>`/`>=` and the result negated for `<=`/`>=`.
fn emit_i64_compare(
    enc: &mut Encoder,
    slot: &impl Fn(ValueId) -> i32,
    op: CmpOp,
    result: ValueId,
    lhs: ValueId,
    rhs: ValueId,
    profile: RiscvProfile,
) -> Result<(), LowerError> {
    let (t0, t1, t2, tmp) = (Reg::T0, Reg::T1, Reg::T2, spilled_scratch(profile));
    let hi0 = arg_reg(0).ok_or(LowerError::ControlFlowUnsupported)?;
    let hi1 = arg_reg(1).ok_or(LowerError::ControlFlowUnsupported)?;
    if matches!(op, CmpOp::Eq | CmpOp::Ne) {
        slot_load(enc, t0, slot(lhs));
        slot_load(enc, t1, slot(rhs));
        enc.xor(t0, t0, t1);
        slot_load(enc, t2, slot(lhs) + 4);
        slot_load(enc, tmp, slot(rhs) + 4);
        enc.xor(t2, t2, tmp);
        enc.or(t0, t0, t2);
        match op {
            CmpOp::Eq => enc.sltiu(t0, t0, 1),
            _ => enc.sltu(t0, Reg::ZERO, t0),
        }
        slot_store(enc, t0, slot(result));
        return Ok(());
    }
    let (a, b, hi_signed, negate) = match op {
        CmpOp::SignedLt => (lhs, rhs, true, false),
        CmpOp::SignedGe => (lhs, rhs, true, true),
        CmpOp::SignedGt => (rhs, lhs, true, false),
        CmpOp::SignedLe => (rhs, lhs, true, true),
        CmpOp::UnsignedLt => (lhs, rhs, false, false),
        CmpOp::UnsignedGe => (lhs, rhs, false, true),
        CmpOp::UnsignedGt => (rhs, lhs, false, false),
        CmpOp::UnsignedLe => (rhs, lhs, false, true),
        CmpOp::Eq | CmpOp::Ne => unreachable!("handled above"),
    };
    slot_load(enc, hi0, slot(a) + 4);
    slot_load(enc, hi1, slot(b) + 4);
    if hi_signed {
        enc.slt(t2, hi0, hi1);
    } else {
        enc.sltu(t2, hi0, hi1);
    }
    slot_load(enc, t0, slot(a));
    slot_load(enc, t1, slot(b));
    enc.sltu(tmp, t0, t1);
    enc.xor(hi0, hi0, hi1);
    enc.sltiu(hi0, hi0, 1);
    enc.and(tmp, tmp, hi0);
    enc.or(t2, t2, tmp);
    if negate {
        enc.xori(t2, t2, 1);
    }
    slot_store(enc, t2, slot(result));
    Ok(())
}

/// Materializes `dest = (lhs <op> rhs) ? 1 : 0` from the `slt`/`sltu` set-less-than primitives.
fn materialize_compare(enc: &mut Encoder, dest: Reg, lhs: Reg, rhs: Reg, op: CmpOp) {
    match op {
        CmpOp::SignedLt => enc.slt(dest, lhs, rhs),
        CmpOp::SignedGt => enc.slt(dest, rhs, lhs),
        CmpOp::UnsignedLt => enc.sltu(dest, lhs, rhs),
        CmpOp::UnsignedGt => enc.sltu(dest, rhs, lhs),
        CmpOp::SignedGe => {
            enc.slt(dest, lhs, rhs);
            enc.xori(dest, dest, 1);
        }
        CmpOp::SignedLe => {
            enc.slt(dest, rhs, lhs);
            enc.xori(dest, dest, 1);
        }
        CmpOp::UnsignedGe => {
            enc.sltu(dest, lhs, rhs);
            enc.xori(dest, dest, 1);
        }
        CmpOp::UnsignedLe => {
            enc.sltu(dest, rhs, lhs);
            enc.xori(dest, dest, 1);
        }
        CmpOp::Eq => {
            enc.sub(dest, lhs, rhs);
            enc.sltiu(dest, dest, 1);
        }
        CmpOp::Ne => {
            enc.sub(dest, lhs, rhs);
            enc.sltu(dest, Reg::ZERO, dest);
        }
    }
}

/// Emits `dest = convert(src)` for a sub-word integer conversion or a single-word reinterpret. The
/// sub-word forms narrow to the low 8/16 bits and re-extend to the 32-bit stack width, signed
/// (`slli`/`srai` shift pair) or unsigned (`andi` mask / `slli`+`srli`); the reference/integer
/// reinterprets are a no-op move (both are one machine word). `dest` and `src` may be the same
/// register (the spilled path converts in `t0`). Float conversions need the soft-float helpers
/// (a `CallNative` boundary) and are not lowered yet.
fn emit_convert(enc: &mut Encoder, dest: Reg, src: Reg, kind: ConvKind) -> Result<(), LowerError> {
    match kind {
        ConvKind::SignExtend8 => {
            enc.slli(dest, src, 24);
            enc.srai(dest, dest, 24);
        }
        ConvKind::ZeroExtend8 => enc.andi(dest, src, 0xff),
        ConvKind::SignExtend16 => {
            enc.slli(dest, src, 16);
            enc.srai(dest, dest, 16);
        }
        ConvKind::ZeroExtend16 => {
            enc.slli(dest, src, 16);
            enc.srli(dest, dest, 16);
        }
        ConvKind::RefToInt | ConvKind::IntToRef | ConvKind::ToNativeInt => {
            if dest != src {
                enc.mv(dest, src);
            }
        }
        ConvKind::Float32ToInt
        | ConvKind::IntToFloat32
        | ConvKind::Float64ToInt
        | ConvKind::Float32ToUInt
        | ConvKind::Float64ToUInt
        | ConvKind::Float32ToLong
        | ConvKind::Float64ToLong
        | ConvKind::Float32ToULong
        | ConvKind::Float64ToULong
        | ConvKind::IntToFloat64
        | ConvKind::LongToFloat64
        | ConvKind::Float32ToFloat64
        | ConvKind::Float64ToFloat32
        | ConvKind::LongToFloat32
        | ConvKind::UIntToFloat64
        | ConvKind::ULongToFloat64 => return Err(LowerError::Unsupported),
    }
    Ok(())
}

/// Whether `value` is a pointer -- a heap ObjectRef, a managed pointer (`this` / `&field`) or an
/// unmanaged one. The register-only path can dereference only a pointer base; the all-spilled path
/// additionally handles a value-type base living in its own multi-word stack slot.
///
/// A `NativeInt` base IS a pointer, and the distinction is not a performance one. An UNMANAGED
/// pointer (`T*`) is CIL's `native int`: `conv.u`/`conv.i` is where a managed pointer stops being
/// tracked, and a pointer local is declared `NativeInt` outright, so `p->f` through an `S* p`
/// arrives here with a `NativeInt` base. The two answers read DIFFERENT MEMORY -- a pointer base is
/// dereferenced, anything else is taken as an instance living in the value's own slot -- so
/// classifying one as inline answers the pointer itself where the field was asked for, and stores to
/// the pointer instead of through it. Nothing else can be a field base: a base is an address or an
/// inline struct, and an inline struct is a `ValueType`.
fn is_pointer(value_types: &[MirType], value: ValueId) -> bool {
    matches!(
        value_types.get(value.index()),
        Some(MirType::ObjectRef | MirType::ManagedPtr | MirType::NativeInt)
    )
}

/// Tests the object reference in `reg` for null ahead of an access through it, branching to the
/// function's `NullReferenceException` stub entry (made on first use), which raises it as a throw with
/// no handler does. A managed or native pointer is not tested; the ARM backend's twin says why.
fn emit_null_test(
    enc: &mut Encoder,
    value_types: &[MirType],
    base: ValueId,
    reg: Reg,
    stubs: &mut CheckStubs<Label>,
) {
    if matches!(value_types.get(base.index()), Some(MirType::ObjectRef)) {
        emit_reference_null_test(enc, reg, stubs);
    }
}

/// Branches to the function's `NullReferenceException` stub entry when the object reference in `reg` is
/// null: the test ahead of a load through a reference -- a field's object, or an array ahead of its
/// length.
fn emit_reference_null_test(enc: &mut Encoder, reg: Reg, stubs: &mut CheckStubs<Label>) {
    let stub = stubs.entry(InlineCheck::NullReference, || enc.new_label());
    enc.branch(BranchCond::Eq, reg, Reg::ZERO, stub);
}

/// Lays a function's exception stubs after its last block: each entry loads its kind's tag, and the
/// shared tail stores it, then returns a zero through `epilogue`, as a throw with no handler leaves --
/// so the caller's post-call test sees the tag and routes it. None is a MIR block, so no block is split
/// and no value moves off its register. The last entry falls into the tail.
fn emit_check_stubs(
    enc: &mut Encoder,
    stubs: &CheckStubs<Label>,
    two_word_return: bool,
    statics_ptr_pool: &mut Vec<((u32, i32), Label)>,
    relocate: bool,
    epilogue: impl FnOnce(&mut Encoder),
) -> Result<(), LowerError> {
    let entries: Vec<(InlineCheck, Label)> = stubs.made().collect();
    let tail = enc.new_label();
    for (position, &(kind, entry)) in entries.iter().enumerate() {
        enc.bind_label(entry);
        enc.li(Reg::A0, kind.tag() as i32);
        if position + 1 < entries.len() {
            enc.j(tail);
        }
    }
    enc.bind_label(tail);
    emit_static_addr(
        enc,
        Reg::T0,
        Reg::T1,
        &StaticOwner::Own,
        crate::cil::G_EXCEPTION_TAG_OFFSET,
        statics_ptr_pool,
        relocate,
    )?;
    enc.sw(Reg::A0, Reg::T0, 0);
    enc.sw(Reg::ZERO, Reg::T0, crate::cil::G_EXCEPTION_MESSAGE_OFFSET as i32);
    enc.li(Reg::A0, 0);
    if two_word_return {
        enc.li(Reg::A1, 0);
    }
    epilogue(enc);
    Ok(())
}

/// The vtable of the type `handle`, as one entry per slot: a module function index (`Some`) or
/// `None` for an inherited referenced-assembly implementation the flat path cannot resolve. Empty
/// when the type has no descriptor or no virtual methods (a plain, non-dispatched object).
fn descriptor_vtable(
    descriptors: &[TypeMeta],
    handle: TypeHandle,
    externs: &mut Vec<alloc::string::String>,
) -> Vec<Option<u32>> {
    descriptors
        .iter()
        .find(|d| d.handle == handle)
        .map_or_else(Vec::new, |meta| {
            meta.vtable
                .iter()
                .map(|entry| match entry {
                    VtableEntry::Func(index) => Some(*index),
                    VtableEntry::Membership => unreachable!("marker in a vtable"),
                    VtableEntry::Extern(symbol) => {
                        Some(EXTERN_SYMBOL_FLAG | intern_extern(externs, symbol))
                    }
                })
                .collect()
        })
}

/// Emits the module's deduplicated type descriptors after all function code, one per handle
/// (`type_descs[i]` pairs with `type_desc_labels[i]`). The vtable is laid BEFORE each descriptor (slot
/// `k` at `desc - 4 - 4k`), the words next (`desc.label` binds the words start = obj-4 + the dispatch
/// base), and the itable after (`[count, (tag, method)...]`).
///
/// On the FLAT path each vtable/itable slot is an in-image `entry - desc` diff (`emit_word_diff`,
/// resolved at finish, local functions only). On the OBJECT path each is an `R_LAMELLA_REL_DESC`
/// relocation whose target is a function index, an `EXTERN_SYMBOL_FLAG`-tagged inherited library virtual,
/// or (base_ptr@12) a `DESC_SYMBOL_FLAG`-tagged base handle -- so a slot can point across the link and
/// survive `--gc-sections`; each descriptor also becomes a `__lamella_typedesc_<handle>` symbol. The
/// per-slot addend pins the slot to its descriptor so the linker's `S + A - P` reduces to `entry - desc`.
///
/// Everything that is not the descriptor list itself rides [`DescEmitCtx`]: the metadata the words
/// are built from, the three relocation sinks (descriptor-RELATIVE, ABSOLUTE -- a name's object
/// header is read from `[obj - 4]` by code holding only the pointer, so it cannot be relative -- and
/// ABSOLUTE WITHOUT KEEPING, a `Type` object's header), and the name-word inputs.
struct DescEmitCtx<'a> {
    records: &'a crate::build::reflection::Records,
    /// The per-type metadata the words, vtable, itable and NAME are read from.
    descriptors: &'a [TypeMeta],
    /// Object path: slots become relocations rather than in-image label diffs.
    relocate: bool,
    /// Descriptor-RELATIVE relocations (`S + A - P` reducing to `entry - desc`).
    desc_relocs: &'a mut Vec<DescReloc>,
    /// ABSOLUTE relocations -- only a name string's object header, which has no second term to add.
    abs_desc_relocs: &'a mut Vec<DescReloc>,
    /// ABSOLUTE relocations that do not keep their target -- only a `Type` object's header, which
    /// names the class `Type` objects dispatch as. The code that hands a `Type` object out keeps
    /// that class; an image that makes none keeps neither the class nor what only the class keeps,
    /// and its headers are 0.
    if_kept_desc_relocs: &'a mut Vec<DescReloc>,
    /// Whether names are laid at all (`strip-type-names` clears it). The WORD is laid either way.
    type_names: bool,
    /// `System.String`'s handle for a name's object header; `None` on the flat path.
    string_header: Option<u32>,
    /// `System.Type`'s handle for the header of the `Type` object each descriptor carries (laid in THIS
    /// object by the ensure-block, so its addend is 0); `None` on the flat path, where the header is 0.
    type_header: Option<u32>,
}

fn emit_descriptors(
    enc: &mut Encoder,
    type_descs: &[DescEmit],
    type_desc_labels: &[(TypeHandle, Label)],
    func_labels: &[Label],
    ctx: DescEmitCtx<'_>,
) -> Vec<DescSym> {
    let DescEmitCtx {
        descriptors,
        records,
        relocate,
        desc_relocs,
        abs_desc_relocs,
        if_kept_desc_relocs,
        type_names,
        string_header,
        type_header,
    } = ctx;
    let mut desc_syms: Vec<DescSym> = Vec::new();
    for (desc, (handle, _)) in type_descs.iter().zip(type_desc_labels) {
        let vtable_start = enc.position();
        for (k, slot) in desc.vtable.iter().enumerate().rev() {
            match slot {
                Some(target) if relocate => {
                    desc_relocs.push((enc.position(), *target, -(4 + 4 * k as i32)));
                    enc.emit_word(0);
                }
                Some(target) => enc.emit_word_diff(desc.label, func_labels[*target as usize]),
                None => enc.emit_word(0),
            }
        }
        enc.bind_label(desc.label);
        let words_bytes = desc.words.len() as i32 * 4;
        for (idx, &w) in desc.words.iter().enumerate() {
            if idx == 3 {
                let base_in_object = desc
                    .base
                    .filter(|b| type_desc_labels.iter().any(|(h, _)| h == b));
                match (base_in_object, desc.base) {
                    (Some(base), _) if relocate => {
                        desc_relocs.push((enc.position(), DESC_SYMBOL_FLAG | base.0, 12));
                        enc.emit_word(0);
                    }
                    (Some(base), _) => {
                        let label = type_desc_labels
                            .iter()
                            .find(|(h, _)| *h == base)
                            .map(|(_, l)| *l)
                            .expect("base descriptor present");
                        enc.emit_word_diff(desc.label, label);
                    }
                    (None, Some(base))
                        if relocate
                            && crate::resolver::reference_handle_parts(base).is_some() =>
                    {
                        let vtable_bytes = descriptors
                            .iter()
                            .find(|m| m.handle == base)
                            .map_or(0, |m| m.vtable.len() as i32 * 4);
                        desc_relocs.push((
                            enc.position(),
                            DESC_SYMBOL_FLAG | base.0,
                            vtable_bytes + 12,
                        ));
                        enc.emit_word(0);
                    }
                    _ => enc.emit_word(0),
                }
            } else if idx == 4 && desc.element.is_some() {
                let element = desc.element.expect("the arm tested it");
                let element_in_object = type_desc_labels.iter().any(|(h, _)| *h == element);
                match element_in_object {
                    true if relocate => {
                        desc_relocs.push((enc.position(), DESC_SYMBOL_FLAG | element.0, 16));
                        enc.emit_word(0);
                    }
                    true => {
                        let label = type_desc_labels
                            .iter()
                            .find(|(h, _)| *h == element)
                            .map(|(_, l)| *l)
                            .expect("element descriptor present");
                        enc.emit_word_diff(desc.label, label);
                    }
                    false if relocate
                        && crate::resolver::reference_handle_parts(element).is_some() =>
                    {
                        let vtable_bytes = descriptors
                            .iter()
                            .find(|m| m.handle == element)
                            .map_or(0, |m| m.vtable.len() as i32 * 4);
                        desc_relocs.push((
                            enc.position(),
                            DESC_SYMBOL_FLAG | element.0,
                            vtable_bytes + 16,
                        ));
                        enc.emit_word(0);
                    }
                    false => enc.emit_word(0),
                }
            } else {
                enc.emit_word(w);
            }
        }
        enc.emit_word(desc.itable.len() as u32);
        for (i, (tag, method)) in desc.itable.iter().enumerate() {
            enc.emit_word(*tag);
            match method {
                Some(target) if relocate => {
                    desc_relocs.push((enc.position(), *target, words_bytes + 8 + 8 * i as i32));
                    enc.emit_word(0);
                }
                Some(target) => enc.emit_word_diff(desc.label, func_labels[*target as usize]),
                None => enc.emit_word(0),
            }
        }
        let name: Option<Vec<u8>> = type_names
            .then(|| {
                descriptors
                    .iter()
                    .find(|m| m.handle == *handle)
                    .and_then(|m| m.full_name.as_deref())
                    .map(|n| n.encode_utf16().collect::<Vec<u16>>())
            })
            .flatten()
            .and_then(|units| crate::stringgen::string_blob_bytes(&units).ok());
        let name_label = name.as_ref().map(|_| enc.new_label());
        match name_label {
            Some(label) => enc.emit_word_diff(desc.label, label),
            None => enc.emit_word(0),
        }
        // The canonical Type object follows the name word. Its header names the
        // class Type objects dispatch as. Its payload holds a relative descriptor
        // link and the kind used by BaseType and unboxing. The flat image has no
        // System.Type descriptor and writes a zero header.
        //
        // The header word does not keep that class in the image. Only the code
        // that hands a Type object out keeps it, so an image that makes no Type
        // object carries neither the class nor what only the class keeps, and
        // every header in it is 0. Nothing in such an image reads one: an unbox
        // check reads only the kind.
        match type_header {
            Some(type_handle) => {
                if_kept_desc_relocs.push((enc.position(), DESC_SYMBOL_FLAG | type_handle, 0));
                enc.emit_word(0);
            }
            None => enc.emit_word(0),
        }
        let type_label = enc.new_label();
        enc.bind_label(type_label);
        enc.emit_word_diff(type_label, desc.label);
        let meta = descriptors.iter().find(|m| m.handle == *handle);
        enc.emit_word(u32::from(meta.map_or(0, |m| m.reflection_kind)));
        match (&name, name_label) {
            (Some(blob), Some(name_label)) => {
                if let Some(string_handle) = string_header {
                    abs_desc_relocs.push((enc.position(), DESC_SYMBOL_FLAG | string_handle, 0));
                    enc.emit_word(0);
                }
                enc.bind_label(name_label);
                enc.emit_bytes(blob);
                for _ in 0..((4 - (blob.len() % 4)) % 4) {
                    enc.emit_bytes(&[0]);
                }
            }
            _ => {}
        }
        enc.emit_bytes(records.bytes(*handle));
        desc_syms.push((
            handle.0,
            vtable_start,
            enc.position() - vtable_start,
            desc.vtable.len() as u32 * 4,
        ));
    }
    desc_syms
}

/// Materializes `dst = &static` for a `ldsfld`/`stsfld` slot. Flat path: the fixed
/// `STATIC_FIELD_BASE + offset` (the layout is final, and the emission is byte-identical to the
/// pre-region form). Object path (`relocate`): an indirection pool word -- `region - word` as an
/// exact-target `R_LAMELLA_REL_DESC` against the assembly's OWN `__lamella_statics_<hash>`
/// region symbol (the field's byte offset rides as the reloc addend), or the shared
/// `__lamella_eh_tag` for the reserved pair, with the tag at addend 0 and the object reference at
/// addend 4 -- reconstituted `la dst, word; lw tmp; add`, so
/// the linker's RAM-window placement and any `--gc-sections` re-layout stay authoritative.
/// A REFERENCE-owned static (`StaticOwner::Reference`) addresses the OWNER's region -- the same
/// `__lamella_statics_<ownerhash>` symbol the owner's own object defines, at the owner's dense
/// slot -- so one placed region serves both sides of the link. A constructed type's static
/// (`StaticOwner::Constructed`) addresses the type's own region, which every object that uses the type
/// names alike. Both exist only on the object path; the flat path has no second region to name, so it
/// rejects there.
/// `tmp` must differ from `dst`; both are caller-scratch at the call sites.
fn emit_static_addr(
    enc: &mut Encoder,
    dst: Reg,
    tmp: Reg,
    owner: &StaticOwner,
    offset: u32,
    statics_ptr_pool: &mut Vec<((u32, i32), Label)>,
    relocate: bool,
) -> Result<(), LowerError> {
    if !relocate {
        return match owner {
            StaticOwner::Own => {
                enc.li(dst, (STATIC_FIELD_BASE + offset) as i32);
                Ok(())
            }
            StaticOwner::Reference(_) | StaticOwner::Constructed(_) => Err(LowerError::Unsupported),
        };
    }
    let key = match owner {
        StaticOwner::Own
            if offset == crate::cil::G_EXCEPTION_TAG_OFFSET
                || offset == crate::cil::G_EXCEPTION_MESSAGE_OFFSET =>
        {
            (EH_TAG_SYMBOL_FLAG, offset as i32)
        }
        StaticOwner::Own => (STATICS_BASE_SYMBOL_FLAG, offset as i32),
        StaticOwner::Reference(ordinal) => {
            assert!(
                *ordinal < STATICS_MAX_REFERENCES,
                "statics symbol out of encoding range (reference ordinal {ordinal})"
            );
            (
                STATICS_BASE_SYMBOL_FLAG | (u32::from(*ordinal) + 1),
                offset as i32,
            )
        }
        StaticOwner::Constructed(place) => (
            STATICS_BASE_SYMBOL_FLAG | TYPE_STATICS_PAYLOAD | u32::from(*place),
            offset as i32,
        ),
    };
    let word = match statics_ptr_pool.iter().find(|(k, _)| *k == key) {
        Some((_, l)) => *l,
        None => {
            let l = enc.new_label();
            statics_ptr_pool.push((key, l));
            l
        }
    };
    enc.la(dst, word);
    enc.lw(tmp, dst, 0);
    enc.add(dst, dst, tmp);
    Ok(())
}

/// Emits `dst = &TypeDesc` (the canonical descriptor's WORDS address -- the value obj-4 holds and
/// `CallVirtual`/`castclass` compare) for `handle`, choosing a `--gc-sections`-robust reference.
///
/// A bare `la dst, <descriptor>` names the module-level descriptor via a PC-relative pair the encoder
/// resolves IN PLACE -- correct on the flat path and a non-collecting link, but it emits NO relocation,
/// so `garbage_collect` cannot see the allocating-function -> descriptor edge: it would drop the
/// descriptor, and the baked `la` would then address whatever re-layout left there. So on the OBJECT
/// path (`relocate`) the reference is INDIRECT through a per-function pool word: the word holds `words -
/// word` as an `R_LAMELLA_REL_DESC` (a relocation `garbage_collect` DOES follow to keep the descriptor,
/// and which the linker re-applies under re-layout), and `la dst,word; lw tmp,0(dst); add dst,dst,tmp`
/// reconstitutes the absolute words address position-independently. The pool word rides INSIDE this
/// function's code (deduplicated by handle), so its own local `la` survives re-layout the way a string
/// literal's does. `tmp` must differ from `dst`; both are caller-scratch at the call sites.
fn emit_desc_words_addr(
    enc: &mut Encoder,
    dst: Reg,
    tmp: Reg,
    handle: TypeHandle,
    desc_label: Label,
    desc_ptr_pool: &mut Vec<(TypeHandle, Label)>,
    relocate: bool,
) {
    if !relocate {
        enc.la(dst, desc_label);
        return;
    }
    let word = match desc_ptr_pool.iter().find(|(h, _)| *h == handle) {
        Some((_, l)) => *l,
        None => {
            let l = enc.new_label();
            desc_ptr_pool.push((handle, l));
            l
        }
    };
    enc.la(dst, word);
    enc.lw(tmp, dst, 0);
    enc.add(dst, dst, tmp);
}

/// Finds or creates the canonical descriptor label for `handle`, deduplicated so an `Alloc` and a
/// `TypeDescAddr` of the same type reference ONE descriptor (a type-identity compare is by address).
/// A freshly created descriptor carries the fixed header + the type's vtable/itable/tag from
/// `descriptors`; a cast-target-only type (never allocated) passes `payload_size = 0` and no
/// ref_offsets. The emission loop lays each entry's vtable before and itable after.
#[allow(clippy::too_many_arguments)]
/// Lays a descriptor for every base that a laid descriptor's chain names and nothing laid yet, so that a
/// `CastClassScan` can walk the whole chain. The list grows while it is walked: a new base's own base is
/// visited in turn. A base that a reference declares is left to its owner's descriptor, across the link.
///
/// An ordinary base takes a stand-in with its tag alone, because no object has such a descriptor: this runs when every
/// function is lowered, so a class that one of them makes an object of has its own. An
/// instantiation's is laid whole on the object path: its descriptor has one symbol in every object of a link,
/// and each object counts the table before the words in its own copy.
fn lay_base_chains(
    enc: &mut Encoder,
    descriptors: &[TypeMeta],
    type_descs: &mut TypeDescs,
    type_desc_labels: &mut Vec<(TypeHandle, Label)>,
    externs: &mut Vec<alloc::string::String>,
    relocate: bool,
) {
    let mut ancestor = 0;
    while ancestor < type_desc_labels.len() {
        let handle = type_desc_labels[ancestor].0;
        let meta = descriptors.iter().find(|d| d.handle == handle);
        if let Some(pointee) = meta.and_then(|m| m.pointee) {
            if crate::resolver::reference_handle_parts(pointee).is_none() {
                descriptor_label(enc, pointee, descriptors, 0, &[], type_descs, type_desc_labels, externs);
            }
        } else if let Some(base) = meta.and_then(|m| m.base) {
            if crate::resolver::reference_handle_parts(base).is_none()
                && !type_desc_labels.iter().any(|(h, _)| *h == base)
            {
                if relocate && crate::resolver::assembly_independent_handle(base) {
                    descriptor_label(enc, base, descriptors, 0, &[], type_descs, type_desc_labels, externs);
                } else {
                    let label = enc.new_label();
                    type_descs.push(DescEmit {
                        label,
                        vtable: Vec::new(),
                        words: alloc::vec![0, 0, descriptor_tag(descriptors, base), 0],
                        itable: Vec::new(),
                        base: descriptors
                            .iter()
                            .find(|d| d.handle == base)
                            .and_then(TypeMeta::descriptor_link),
                        element: None,
                    });
                    type_desc_labels.push((base, label));
                }
            }
        }
        ancestor += 1;
    }
}

fn descriptor_label(
    enc: &mut Encoder,
    handle: TypeHandle,
    descriptors: &[TypeMeta],
    payload_size: u32,
    ref_offsets: &[u32],
    type_descs: &mut TypeDescs,
    type_desc_labels: &mut Vec<(TypeHandle, Label)>,
    externs: &mut Vec<alloc::string::String>,
) -> Label {
    if let Some(at) = type_desc_labels.iter().position(|(h, _)| *h == handle) {
        let laid = &mut type_descs[at].words;
        if payload_size != 0 && laid.first() == Some(&0) {
            laid[0] = payload_size;
            laid[1] = ref_offsets.len() as u32;
            laid.truncate(DESC_HEADER_WORDS as usize);
            laid.extend_from_slice(ref_offsets);
        }
        return type_desc_labels[at].1;
    }
    let label = enc.new_label();
    if descriptors.iter().any(|d| d.handle == handle && d.laid_by_owner) {
        return label;
    }
    let known_header = descriptors
        .iter()
        .find(|d| d.handle == handle)
        .and_then(|d| d.words.as_deref())
        .filter(|_| payload_size == 0 && ref_offsets.is_empty());
    let words = match known_header {
        Some(words) => words.to_vec(),
        None => {
            let mut words = Vec::with_capacity(DESC_HEADER_WORDS as usize + ref_offsets.len());
            words.push(payload_size);
            words.push(ref_offsets.len() as u32);
            words.push(descriptor_tag(descriptors, handle));
            words.push(0);
            words.extend_from_slice(ref_offsets);
            words
        }
    };
    type_descs.push(DescEmit {
        label,
        vtable: descriptor_vtable(descriptors, handle, externs),
        words,
        itable: descriptor_itable(descriptors, handle, externs),
        base: descriptors
            .iter()
            .find(|d| d.handle == handle)
            .and_then(TypeMeta::descriptor_link),
        element: None,
    });
    type_desc_labels.push((handle, label));
    label
}

/// The itable of the type `handle` -- `(interface-method tag, implementation)` per entry, laid
/// after the descriptor for `CallInterface` to search. Empty when the type implements no interfaces.
/// Like [`descriptor_vtable`], a referenced-assembly implementation becomes an `EXTERN_SYMBOL_FLAG`-
/// tagged interned extern the linker resolves against the owning library's export -- so an interface
/// call on a PROGRAM-allocated library object dispatches ACROSS the link into the library's method.
fn descriptor_itable(
    descriptors: &[TypeMeta],
    handle: TypeHandle,
    externs: &mut Vec<alloc::string::String>,
) -> Vec<(u32, Option<u32>)> {
    descriptors
        .iter()
        .find(|d| d.handle == handle)
        .map_or_else(Vec::new, |meta| {
            meta.itable
                .iter()
                .map(|(tag, impl_)| {
                    let target = match impl_ {
                        VtableEntry::Func(index) => Some(*index),
                        VtableEntry::Membership => None,
                        VtableEntry::Extern(symbol) => {
                            Some(EXTERN_SYMBOL_FLAG | intern_extern(externs, symbol))
                        }
                    };
                    (*tag, target)
                })
                .collect()
        })
}

/// The FNV identity tag of the type `handle` (`0` when it has no descriptor), stored in the fixed
/// header at word 2 for a mixed-mode / type-identity compare.
fn descriptor_tag(descriptors: &[TypeMeta], handle: TypeHandle) -> u32 {
    descriptors
        .iter()
        .find(|d| d.handle == handle)
        .map_or(0, |meta| meta.type_tag)
}

/// Whether `value` is an `int64` -- lowered as a register/slot PAIR (lo word at the slot, hi word at
/// slot+4) on the all-spilled path.
fn is_i64(value_types: &[MirType], value: ValueId) -> bool {
    matches!(value_types.get(value.index()), Some(MirType::I64))
}

/// The whole-word count and sub-word tail (`(size / 4, size % 4)`) of `value`'s value type, or
/// `None` if it is not a value type. Used for a struct-valued field copy, which moves only the
/// struct's own bytes -- not slot padding, which could clobber an adjacent field when the base is
/// a heap object -- and moves the 1..3-byte tail of a non-word-multiple struct WIDTH-EXACT: a
/// `size / 4`-only count is zero for a sub-word struct, silently dropping its payload (the boxed
/// 1-byte `PinValue` bug the ARM backend fixed first), and a word-wide tail copy would touch
/// whatever packs after the struct.
fn value_type_copy_extent(value_types: &[MirType], value: ValueId) -> Option<(u32, u32)> {
    match value_types.get(value.index()) {
        Some(MirType::I64 | MirType::F64) => Some((2, 0)),
        Some(MirType::ValueType { size, .. }) => Some((size / 4, size % 4)),
        _ => None,
    }
}

/// The size and the alignment of a struct value whose alignment is less than a word, or `None` for any
/// other value. An instance of one may start at an address that is no multiple of four, so its copy to
/// or from memory goes by [`copy_struct_by_units`] and not by words.
fn struct_under_a_word(value_types: &[MirType], value: ValueId) -> Option<(u32, u32)> {
    match value_types.get(value.index()) {
        Some(MirType::ValueType { size, align, .. }) if *align < 4 => Some((*size, *align)),
        _ => None,
    }
}

/// The most units [`copy_struct_by_units`] copies one after the other, at eight bytes of code each. A
/// longer copy is [`emit_copy_block`]'s loop.
const INLINE_COPY_UNITS: u32 = 8;

/// Copies a struct of `size` bytes whose alignment is less than a word from `src + src_offset` to
/// `dst + dst_offset`: by halfwords when it is aligned to two bytes, else by bytes.
///
/// Such a struct may start at any multiple of its alignment, and what a RISC-V core does with a load or
/// a store at an address its width does not divide is the execution environment's to say (RISC-V
/// Unprivileged ISA, 2.6, Load and Store Instructions). The RP2350's cores raise an exception on every
/// one (RP2350 datasheet, 3.8, the MCAUSE register: "Hazard3 requires natural alignment of all
/// accesses"), so no copy here makes one.
///
/// `dst` and `src` hold scratch copies of the two addresses, which the copy may move; `data` is a third
/// scratch register.
fn copy_struct_by_units(
    enc: &mut Encoder,
    (dst, dst_offset): (Reg, u32),
    (src, src_offset): (Reg, u32),
    (size, align): (u32, u32),
    data: Reg,
    profile: RiscvProfile,
) {
    let far = spilled_scratch(profile);
    let unit = if align >= 2 && size % 2 == 0 { 2 } else { 1 };
    if size / unit <= INLINE_COPY_UNITS {
        for at in (0..size).step_by(unit as usize) {
            let (from, load) = pointer_operand(enc, src, (src_offset + at) as i32, far);
            if unit == 2 {
                enc.lhu(data, from, load);
            } else {
                enc.lbu(data, from, load);
            }
            let (to, store) = pointer_operand(enc, dst, (dst_offset + at) as i32, far);
            if unit == 2 {
                enc.sh(data, to, store);
            } else {
                enc.sb(data, to, store);
            }
        }
        return;
    }
    for (base, offset) in [(src, src_offset), (dst, dst_offset)] {
        if offset != 0 {
            enc.li(far, offset as i32);
            enc.add(base, base, far);
        }
    }
    enc.li(data, size as i32);
    emit_copy_block(enc, dst, src, data, profile);
}

/// The number of 4-byte words a value occupies in the argument/return registers: 2 for an int64 or a
/// small (<= 8-byte) value type -- a register PAIR -- and 1 for a scalar. A value type's count rounds
/// UP (`div_ceil`): a 1..3-byte struct still occupies one register and a 5..7-byte one a pair -- the
/// old `size / 4` marshalled a sub-word struct ARGUMENT as ZERO words (both sides skip it, so the
/// callee read a garbage slot) and dropped the tail word of a 5..7-byte one; 9..11 bytes now round to
/// 3 = the by-reference path instead of a tail-dropping pair. The word-padded slots make the extra
/// bytes well-defined on both sides. A value type wider than 2 words is passed/returned by reference
/// (its single pointer register), so callers test `> 2` to take that path.
fn value_words(value_types: &[MirType], value: ValueId) -> u32 {
    match value_types.get(value.index()) {
        Some(MirType::I64 | MirType::F64) => 2,
        Some(MirType::ValueType { size, .. }) => size.div_ceil(4),
        _ => 1,
    }
}

/// Marshals a call's arguments from their slots into the argument registers, starting at register index
/// `first` (0 for a static call, 1 when a0 already holds a receiver). Each value takes consecutive
/// registers per [`value_words`] -- an int64 / small value type spans a pair. Arguments PAST the profile's
/// registers (a0-a7 on RV32IM, a0-a5 on RV32E) spill to the STACK: the caller reserves an outgoing-args
/// area at the BOTTOM of its spilled frame (`sp+0..`, sized by [`call_stack_words`]), so each overflow word
/// lands at `sp + 4*k` -- exactly where the callee reads it at `sp + its_frame + 4*k`.
///
/// `scratch` is the register overflow words are shuttled through (the arguments live in memory slots,
/// so there is no register-source hazard). A direct `Call`/`CallNative` passes the spilled scratch; a
/// DISPATCH call must pass a different one, because by this point it is already holding its resolved
/// target in the spilled scratch and would otherwise marshal over its own callee address.
fn marshal_call_args(
    enc: &mut Encoder,
    slot: &impl Fn(ValueId) -> i32,
    value_types: &[MirType],
    args: &[ValueId],
    first: usize,
    profile: RiscvProfile,
    scratch: Reg,
) -> Result<(), LowerError> {
    let regs = arg_reg_count(profile);
    let mut reg = first;
    let mut stack_word = 0i32;
    for &arg in args {
        let words = value_words(value_types, arg);
        if words > 2 {
            if reg < regs {
                let target = arg_reg(reg).ok_or(LowerError::ControlFlowUnsupported)?;
                slot_addr(enc, target, slot(arg));
                reg += 1;
            } else {
                slot_addr(enc, scratch, slot(arg));
                slot_store(enc, scratch, stack_word * 4);
                stack_word += 1;
            }
            continue;
        }
        for w in 0..words {
            if reg < regs {
                let target = arg_reg(reg).ok_or(LowerError::ControlFlowUnsupported)?;
                slot_load(enc, target, slot(arg) + w as i32 * 4);
                reg += 1;
            } else {
                slot_load(enc, scratch, slot(arg) + w as i32 * 4);
                slot_store(enc, scratch, stack_word * 4);
                stack_word += 1;
            }
        }
    }
    Ok(())
}

/// Stores a call's result from the return registers a0(:a1) into its slot -- a register pair (two words)
/// for an int64 / small value type, one word otherwise.
fn store_call_result(
    enc: &mut Encoder,
    slot: &impl Fn(ValueId) -> i32,
    value_types: &[MirType],
    result: ValueId,
) {
    slot_store(enc, Reg::A0, slot(result));
    if value_words(value_types, result) >= 2 {
        slot_store(enc, Reg::A1, slot(result) + 4);
    }
}

/// For a call whose result is a value type wider than two words (returned by reference / sret): emits
/// `a0 = &result` so the callee writes the value into the result slot, and returns 1 so the explicit
/// arguments marshal from a1. Returns 0 for a register-returned result -- nothing emitted, and the caller
/// stores the returned a0(:a1) with [`store_call_result`] instead.
fn emit_sret_arg(
    enc: &mut Encoder,
    slot: &impl Fn(ValueId) -> i32,
    value_types: &[MirType],
    result: ValueId,
) -> usize {
    if value_words(value_types, result) > 2 {
        slot_addr(enc, Reg::A0, slot(result));
        1
    } else {
        0
    }
}

/// The padded slot word count of `value` (`stack_slot_bytes / 4`) -- the whole value-type slot,
/// used to zero (`initobj`) or copy (`ldobj`/`stobj`) a struct local including any tail padding.
fn slot_words(value_types: &[MirType], value: ValueId) -> u32 {
    value_types
        .get(value.index())
        .map_or(0, |t| t.stack_slot_bytes() / 4)
}

/// A static value copy addresses every byte with a signed 12-bit displacement from its first byte.
fn check_static_copy_size(size: u32) -> Result<(), LowerError> {
    if size.saturating_sub(1) <= FRAME_IMM_MAX as u32 {
        Ok(())
    } else {
        Err(LowerError::Unsupported)
    }
}

/// Emits the null and bounds checks and element-address computation for array access: branches to the
/// function's `NullReferenceException` stub entry when `array` is null, and to its
/// `IndexOutOfRangeException` entry unless `index < length` (the length at `[array+0]`, compared
/// UNSIGNED so a negative index -- a huge unsigned value -- raises too), then leaves
/// `array + index*element_size` in [`scratch`] so the caller's access at offset 4 hits the element
/// past the length word. The `[u32 length]` prefix is one word regardless of element size, so the +4
/// is element-size-independent. A power-of-two size scales with a shift; any other with a multiply.
fn emit_element_address(
    enc: &mut Encoder,
    array: Reg,
    index: Reg,
    element_size: u32,
    profile: RiscvProfile,
    stubs: &mut CheckStubs<Label>,
) {
    let s = spilled_scratch(profile);
    emit_reference_null_test(enc, array, stubs);
    enc.lw(s, array, 0);
    let out_of_range = stubs.entry(InlineCheck::IndexOutOfRange, || enc.new_label());
    enc.branch(BranchCond::GeU, index, s, out_of_range);
    if element_size.is_power_of_two() {
        enc.slli(s, index, element_size.trailing_zeros());
    } else {
        enc.li(s, element_size as i32);
        enc.mul(s, index, s);
    }
    enc.add(s, array, s);
}

/// Emits the two per-dimension bounds checks and element-address computation for a 2-D rectangular
/// array `[u32 dim0][u32 dim1][elements...]`: branches to the function's `IndexOutOfRangeException` stub
/// entry unless `index0 < dim0` (`[array+0]`) and `index1 < dim1` (`[array+4]`), both UNSIGNED (a
/// negative index fails too), then leaves
/// `array + 8 + (index0*dim1 + index1)*element_size` in [`scratch`] so the caller accesses the
/// element at offset 0. `array`/`index0`/`index1` are read-only; `ta`/`tb` are caller-supplied temps
/// distinct from those and from `t6` (the register path passes t0/t1, the spilled path a0/a1).
#[allow(clippy::too_many_arguments)]
fn emit_2d_element_address(
    enc: &mut Encoder,
    array: Reg,
    index0: Reg,
    index1: Reg,
    element_size: u32,
    ta: Reg,
    tb: Reg,
    profile: RiscvProfile,
    stubs: &mut CheckStubs<Label>,
) {
    let s = spilled_scratch(profile);
    let out_of_range = stubs.entry(InlineCheck::IndexOutOfRange, || enc.new_label());
    emit_reference_null_test(enc, array, stubs);
    enc.lw(ta, array, 0);
    enc.branch(BranchCond::GeU, index0, ta, out_of_range);
    enc.lw(tb, array, 4);
    enc.branch(BranchCond::GeU, index1, tb, out_of_range);
    emit_soft_mul32(enc, s, index0, tb, ta, profile);
    enc.add(s, s, index1);
    if element_size.is_power_of_two() {
        enc.slli(s, s, element_size.trailing_zeros());
    } else {
        enc.li(ta, element_size as i32);
        enc.mul(s, s, ta);
    }
    enc.add(s, array, s);
    enc.addi(s, s, 8);
}

/// Emits the rank-N (row-major) element address into `out`, with a per-dimension bounds check (each
/// `indices[k] < dim_k`, `dim_k` read from `[base + 4*k]`; an index out of range branches to the
/// function's `IndexOutOfRangeException` stub entry). The flat index is
/// the Horner fold `((...(i0*dim1 + i1)*dim2 + i2)...) + i(N-1)`, then `* element_size`, then `+ base +
/// 4*N` (past the N dimension words). `base` is preserved; `tmp`/`tmp2` are scratch. RV32IM only (uses
/// `mul`); `base`/`out`/`tmp`/`tmp2` must be four distinct registers.
#[allow(clippy::too_many_arguments)]
fn emit_md_element_address(
    enc: &mut Encoder,
    base: Reg,
    out: Reg,
    tmp: Reg,
    tmp2: Reg,
    slot: &impl Fn(ValueId) -> i32,
    indices: &[ValueId],
    element_size: u32,
    stubs: &mut CheckStubs<Label>,
) {
    let n = indices.len();
    let out_of_range = stubs.entry(InlineCheck::IndexOutOfRange, || enc.new_label());
    emit_reference_null_test(enc, base, stubs);
    slot_load(enc, out, slot(indices[0]));
    enc.lw(tmp, base, 0);
    enc.branch(BranchCond::GeU, out, tmp, out_of_range);
    for (k, &idx) in indices.iter().enumerate().skip(1) {
        enc.lw(tmp, base, 4 * k as i32);
        enc.mul(out, out, tmp);
        slot_load(enc, tmp2, slot(idx));
        enc.branch(BranchCond::GeU, tmp2, tmp, out_of_range);
        enc.add(out, out, tmp2);
    }
    if element_size.is_power_of_two() {
        enc.slli(out, out, element_size.trailing_zeros());
    } else {
        enc.li(tmp, element_size as i32);
        enc.mul(out, out, tmp);
    }
    enc.add(out, base, out);
    enc.addi(out, out, 4 * n as i32);
}

/// Emits a byte-copy loop (`cpblk`): copies `size` bytes from `src` to `dst`, using `t6` (the array
/// scratch, free outside an array op) as the transfer register. `dst`/`src`/`size` are scratch
/// registers the loop mutates; it is test-first, so a zero size copies nothing.
fn emit_copy_block(enc: &mut Encoder, dst: Reg, src: Reg, size: Reg, profile: RiscvProfile) {
    let s = spilled_scratch(profile);
    let body = enc.new_label();
    let done = enc.new_label();
    enc.branch(BranchCond::Eq, size, Reg::ZERO, done);
    enc.bind_label(body);
    enc.lbu(s, src, 0);
    enc.sb(s, dst, 0);
    enc.addi(dst, dst, 1);
    enc.addi(src, src, 1);
    enc.addi(size, size, -1);
    enc.branch(BranchCond::Ne, size, Reg::ZERO, body);
    enc.bind_label(done);
}

/// Emits a byte-fill loop (`initblk`): writes the low byte of `value` to `size` bytes at `dst`.
/// `dst`/`size` are scratch registers the loop mutates; `value` is read each iteration, not mutated.
fn emit_fill_block(enc: &mut Encoder, dst: Reg, value: Reg, size: Reg) {
    let body = enc.new_label();
    let done = enc.new_label();
    enc.branch(BranchCond::Eq, size, Reg::ZERO, done);
    enc.bind_label(body);
    enc.sb(value, dst, 0);
    enc.addi(dst, dst, 1);
    enc.addi(size, size, -1);
    enc.branch(BranchCond::Ne, size, Reg::ZERO, body);
    enc.bind_label(done);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stackmaps::{STACKMAP_KIND_MANAGED_PTR, STACKMAP_KIND_OBJECT_REF, STACKMAP_KIND_PINNED};
    use lamella_ir::{BasicBlock, BlockId};

    #[test]
    fn an_array_descriptor_lays_a_full_four_word_header() {
        let func = Function {
            params: Vec::new(),
            ret: None,
            value_types: vec![MirType::I32, MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: MirType::I32,
                            value: 3,
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::AllocArray {
                            handle: lamella_ir::synthetic_array_handle(8),
                            element: None,
                            length: ValueId(0),
                            element_size: 8,
                            element_kind: 8,
                            element_cast_class: 0,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(None)),
            }],
        };
        let bytes = lower_module_gc(&[func], 0x2000_0000)
            .expect("the riscv GC path lowers an AllocArray");
        let at = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
        let words: Vec<u32> = (0..bytes.len() / 4).map(|i| at(i * 4)).collect();
        assert!(
            words
                .windows(4)
                .any(|w| w[0] == ARRAY_DESC_MARK | 1 && w[1] == 8 && w[3] == 0),
            "no array descriptor with the ratified header [MARK|rank@0][element_kind@4][tag@8][base_ptr@12]"
        );
        let mark = words
            .iter()
            .position(|&w| w == ARRAY_DESC_MARK | 1)
            .expect("the array descriptor is present");
        assert!(
            mark + 3 < words.len(),
            "the header must be followed by its full four words, not truncated at the stream's end"
        );
        assert_eq!(words[mark + 1], 8, "element_kind@4");
        assert_eq!(words[mark + 3], 0, "base_ptr@12 is 0 for a base-less array");
    }

    #[test]
    fn an_array_descriptor_lays_element_desc_at_offset_16() {
        let handle = lamella_ir::TypeHandle(0x0200_0004);
        let func = Function {
            params: Vec::new(),
            ret: None,
            value_types: vec![MirType::I32, MirType::ObjectRef, MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: MirType::I32,
                            value: 3,
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::Alloc {
                            handle,
                            payload_size: 12,
                            ref_offsets: alloc::vec![].into_boxed_slice(),
                        },
                    ),
                    (
                        ValueId(2),
                        Inst::AllocArray {
                            handle: lamella_ir::array_handle(handle),
                            element: Some(handle),
                            length: ValueId(0),
                            element_size: 4,
                            element_kind: crate::resolver::ELEMENT_KIND_REFERENCE,
                            element_cast_class: 0,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(None)),
            }],
        };
        let bytes = lower_module_gc(&[func], 0x2000_0000)
            .expect("the riscv GC path lowers an Alloc beside an AllocArray");
        let at = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
        let words: Vec<u32> = (0..bytes.len() / 4).map(|i| at(i * 4)).collect();
        let mark = words
            .iter()
            .position(|&w| w == ARRAY_DESC_MARK | 1)
            .expect("the array descriptor is present");
        let edge = words[mark + 4];
        assert_ne!(edge, 0, "element_desc@16 must name the element, not read absent");
        let element = (mark as i32 * 4).wrapping_add(edge as i32) as usize / 4;
        assert_eq!(
            words[element], 12,
            "element_desc must land on the element type's WORDS -- its payload size"
        );
        assert_eq!(words[element + 1], 0, "and its nrefs, the word after");
    }

    /// One instruction, encoded, as the word the hardware reads.
    fn encoded(emit: impl FnOnce(&mut Encoder)) -> u32 {
        let mut enc = Encoder::new();
        emit(&mut enc);
        let bytes = enc.finish().expect("one instruction encodes").bytes;
        assert_eq!(bytes.len(), 4, "one 32-bit instruction");
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    /// The allocator calls in a flat GC image, which reaches the allocator through `t0`. Each is the
    /// instruction that last wrote `a0` before the call -- the size it asks for -- and the
    /// instructions from the call's return up to the store of the pointer it returned.
    fn allocator_calls(code: &[u8]) -> Vec<(u32, Vec<u32>)> {
        let words: Vec<u32> = code
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let call = encoded(|e| e.jalr(Reg::RA, Reg::T0, 0));
        let writes_a0 = |w: u32| {
            matches!(w & 0x7f, 0x03 | 0x13 | 0x17 | 0x33 | 0x37 | 0x67 | 0x6f) && (w >> 7) & 0x1f == 10
        };
        let stores_the_result =
            |w: u32| w & 0x707f == 0x2023 && (w >> 15) & 0x1f == 2 && (w >> 20) & 0x1f == 10;
        words
            .iter()
            .enumerate()
            .filter(|&(_, &w)| w == call)
            .map(|(at, _)| {
                let size = words[..at]
                    .iter()
                    .rev()
                    .copied()
                    .find(|&w| writes_a0(w))
                    .expect("the size is set before the call");
                let stored = words[at + 1..]
                    .iter()
                    .position(|&w| stores_the_result(w))
                    .expect("the returned pointer is stored into the result's slot");
                (size, words[at + 1..at + 1 + stored].to_vec())
            })
            .collect()
    }

    /// Every allocation hands `lamella_gc_alloc` the PAYLOAD size and keeps the pointer it returns,
    /// because the allocator lays the object header: the emitted code adds no header word to the
    /// request, stores no descriptor and does not step past one. Each form is lowered for a type whose
    /// descriptor carries a vtable, so its object has a header either way and only who writes it is
    /// in question.
    #[test]
    fn every_allocation_leaves_the_header_to_the_allocator() {
        let class = TypeHandle(0x0200_0002);
        let vector = lamella_ir::synthetic_array_handle(8);
        let matrix = TypeHandle(0x1B00_0001);
        let cube = TypeHandle(0x1B00_0002);
        let dispatched = |handle: TypeHandle| TypeMeta {
            handle,
            type_tag: 0,
            vtable: vec![VtableEntry::Func(0)],
            itable: Vec::new(),
            base: None,
            words: None,
            pointee: None,
            reflection_kind: 0,
            exported: true,
            finalizer_slot: None,
            laid_by_owner: false,
            full_name: None,
        };
        let descriptors = [class, vector, matrix, cube].map(dispatched);
        let int = |value: i64| Inst::ConstInt {
            ty: MirType::I32,
            value,
        };
        let payload_12 = encoded(|e| e.addi(Reg::A0, Reg::ZERO, 12));
        let cases: Vec<(&str, Vec<MirType>, Vec<Inst>, Option<u32>, usize)> = vec![
            (
                "Alloc",
                Vec::new(),
                vec![Inst::Alloc {
                    handle: class,
                    payload_size: 12,
                    ref_offsets: Vec::new().into_boxed_slice(),
                }],
                Some(payload_12),
                0,
            ),
            (
                "AllocLike",
                vec![MirType::ObjectRef],
                vec![Inst::AllocLike {
                    proto: ValueId(0),
                    payload_size: 12,
                }],
                Some(payload_12),
                0,
            ),
            (
                "AllocDescribed",
                vec![MirType::I32, MirType::I32],
                vec![Inst::AllocDescribed {
                    descriptor: ValueId(0),
                    payload_size: ValueId(1),
                }],
                None,
                0,
            ),
            (
                "AllocArray",
                Vec::new(),
                vec![
                    int(3),
                    Inst::AllocArray {
                        handle: vector,
                        element: None,
                        length: ValueId(0),
                        element_size: 8,
                        element_kind: 8,
                        element_cast_class: 0,
                    },
                ],
                Some(encoded(|e| e.addi(Reg::A0, Reg::T0, 4))),
                1,
            ),
            (
                "AllocArray2D",
                Vec::new(),
                vec![
                    int(2),
                    int(3),
                    Inst::AllocArray2D {
                        handle: matrix,
                        dim0: ValueId(0),
                        dim1: ValueId(1),
                        element_size: 8,
                        element_kind: 8,
                        element: None,
                        element_cast_class: 0,
                    },
                ],
                Some(encoded(|e| e.addi(Reg::A0, Reg::T2, 8))),
                2,
            ),
            (
                "AllocArrayMD",
                Vec::new(),
                vec![
                    int(2),
                    int(3),
                    int(4),
                    Inst::AllocArrayMD {
                        handle: cube,
                        dims: vec![ValueId(0), ValueId(1), ValueId(2)].into_boxed_slice(),
                        element_size: 8,
                        element_kind: 8,
                        element: None,
                        element_cast_class: 0,
                    },
                ],
                Some(encoded(|e| e.addi(Reg::A0, Reg::T0, 12))),
                3,
            ),
        ];
        let mut wrong: Vec<alloc::string::String> = Vec::new();
        for (what, params, insts, size, stores) in cases {
            let first = params.len() as u32;
            let mut value_types = params.clone();
            value_types.extend(insts.iter().map(|inst| match inst {
                Inst::ConstInt { .. } => MirType::I32,
                _ => MirType::ObjectRef,
            }));
            let result = ValueId(first + insts.len() as u32 - 1);
            let func = Function {
                params: params.clone(),
                ret: Some(MirType::ObjectRef),
                value_types,
                entry: BlockId(0),
                blocks: vec![BasicBlock {
                    params: (0..first).map(ValueId).collect(),
                    insts: insts
                        .into_iter()
                        .enumerate()
                        .map(|(i, inst)| (ValueId(first + i as u32), inst))
                        .collect(),
                    terminator: Some(Terminator::Return(Some(result))),
                }],
            };
            let code = lower_module_gc_with_descriptors(&[func], 0x8000_0004, &descriptors)
                .unwrap_or_else(|e| panic!("{what} lowers on the flat GC path: {e:?}"));
            let calls = allocator_calls(&code);
            assert_eq!(calls.len(), 1, "{what}: one allocator call");
            let (asked, after) = &calls[0];
            let asked_for_payload = match size {
                Some(payload) => *asked == payload,
                None => asked & 0x7f == 0x03,
            };
            if !asked_for_payload {
                wrong.push(alloc::format!(
                    "{what}: the allocator is asked for more than the payload ({asked:#010x})"
                ));
            }
            if after.iter().any(|&w| {
                (w >> 7) & 0x1f == 10
                    && matches!(w & 0x7f, 0x03 | 0x13 | 0x17 | 0x33 | 0x37 | 0x67 | 0x6f)
            }) {
                wrong.push(alloc::format!(
                    "{what}: the code moves the pointer the allocator returned before keeping it"
                ));
            }
            let into_object = after
                .iter()
                .filter(|&&w| w & 0x7f == 0x23 && (w >> 15) & 0x1f == 10)
                .count();
            if into_object != stores {
                wrong.push(alloc::format!(
                    "{what}: the code stores {into_object} words into the new object, not its own {stores}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn rv32e_register_model_stays_within_x0_x15() {
        assert!(
            allocatable(RiscvProfile::Rv32ec).is_empty(),
            "RV32E has no callee-saved pool (x18-x27 do not exist) -> every function spills"
        );
        assert_eq!(
            spilled_scratch(RiscvProfile::Rv32ec).number(),
            9,
            "RV32E borrows s1 (x9) as scratch (RV32IM's t6/x31 does not exist)"
        );
        assert_eq!(arg_reg_count(RiscvProfile::Rv32ec), 6, "RV32E passes a0-a5");
        for i in 0..arg_reg_count(RiscvProfile::Rv32ec) {
            assert!(
                arg_reg(i).expect("RV32E argument register").number() < 16,
                "argument {i} is within x0-x15"
            );
        }
        assert_eq!(allocatable(RiscvProfile::Rv32im).len(), 12);
        assert_eq!(spilled_scratch(RiscvProfile::Rv32im).number(), 31);
    }

    #[test]
    fn rv32e_maps_int_mul_div_rem_to_soft_routines() {
        for (op, name) in [
            (BinOp::Mul, "__mulsi3"),
            (BinOp::DivSigned, "__divsi3"),
            (BinOp::DivUnsigned, "__udivsi3"),
            (BinOp::RemSigned, "__modsi3"),
            (BinOp::RemUnsigned, "__umodsi3"),
        ] {
            assert!(
                is_soft_int_binop(op),
                "{op:?} needs a soft routine on RV32E"
            );
            assert_eq!(soft_int_routine(op), name);
        }
        for op in [
            BinOp::Add,
            BinOp::Sub,
            BinOp::And,
            BinOp::Or,
            BinOp::Xor,
            BinOp::Shl,
            BinOp::ShrSigned,
            BinOp::ShrUnsigned,
        ] {
            assert!(
                !is_soft_int_binop(op),
                "{op:?} stays a native RV32I instruction"
            );
        }
    }

    /// Loads the first field, adds two, and stores the result through the address of the next field.
    fn field_function(first_offset: u32) -> Function {
        let i32t = MirType::I32;
        Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![
                MirType::ObjectRef,
                i32t,
                i32t,
                i32t,
                i32t,
                i32t,
                MirType::ManagedPtr,
                i32t,
                i32t,
            ],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: MirType::ObjectRef,
                            value: 0x8010_0000,
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::ConstInt {
                            ty: i32t,
                            value: 40,
                        },
                    ),
                    (
                        ValueId(2),
                        Inst::FieldStore {
                            base: ValueId(0),
                            offset: first_offset,
                            value: ValueId(1),
                        },
                    ),
                    (
                        ValueId(3),
                        Inst::FieldLoad {
                            base: ValueId(0),
                            offset: first_offset,
                        },
                    ),
                    (ValueId(4), Inst::ConstInt { ty: i32t, value: 2 }),
                    (
                        ValueId(5),
                        Inst::Binary {
                            op: BinOp::Add,
                            lhs: ValueId(3),
                            rhs: ValueId(4),
                        },
                    ),
                    (
                        ValueId(6),
                        Inst::FieldAddr {
                            base: ValueId(0),
                            offset: first_offset + 4,
                        },
                    ),
                    (
                        ValueId(7),
                        Inst::Store {
                            address: ValueId(6),
                            value: ValueId(5),
                            width: 4,
                        },
                    ),
                    (
                        ValueId(8),
                        Inst::Load {
                            address: ValueId(6),
                            width: 4,
                            signed: false,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(8)))),
            }],
        }
    }

    #[test]
    fn lowers_reference_field_access() {
        let func = field_function(4);
        assert!(lamella_ir::verify(&func).is_ok());
        let code = lower(&func).expect("field access lowers to RV32IM");
        assert!(!code.is_empty());
    }

    #[test]
    fn far_instance_fields_lower_on_both_register_profiles() {
        let func = field_function(2048);
        assert!(lamella_ir::verify(&func).is_ok());
        for profile in [RiscvProfile::Rv32im, RiscvProfile::Rv32ec] {
            let code = lower_module_profile(core::slice::from_ref(&func), profile)
                .expect("a field past the immediate range has a computed address");
            if profile == RiscvProfile::Rv32ec {
                assert!(memory_accesses(&code).iter().all(|&(_, base, _)| base < 16));
            }
        }
    }

    #[test]
    fn object_statics_ride_the_region_symbol() {
        let i32t = MirType::I32;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: i32t,
                            value: 42,
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::StaticStore {
                            owner: StaticOwner::Own,
                            offset: 8,
                            value: ValueId(0),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        let statics = AssemblyStatics {
            constructed: Vec::new(),
            suffix: "deadbeef".into(),
            region_bytes: 12,
            roots: Vec::new(),
            unrecorded: None,
        };
        let obj = lower_object_profile_statics(
            &[func],
            &["f0"],
            &[],
            &[],
            Some(&statics),
            RiscvProfile::Rv32im,
        )
        .expect("a statics-bearing function lowers on the object path");
        let parsed = lamella_elf::read_object(&obj).expect("read the built object");
        let (index, region) = parsed
            .symbols
            .iter()
            .enumerate()
            .find(|(_, s)| s.name == "__lamella_statics_deadbeef")
            .expect("the region symbol is referenced");
        assert!(!region.defined, "the region is UNDEFINED -- the linker places it");
        assert_eq!(region.size, 12, "the sized reference carries region_bytes");
        assert!(
            parsed
                .relocations
                .iter()
                .any(|r| r.symbol == index as u32 && r.addend == 8),
            "a pool-word relocation addresses the region at the field's byte offset"
        );
    }

    #[test]
    fn a_reference_owned_static_names_the_owners_region() {
        let i32t = MirType::I32;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::StaticLoad {
                        owner: StaticOwner::Reference(0),
                        offset: 8,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        let statics = AssemblyStatics {
            constructed: Vec::new(),
            suffix: "0badf00d".into(),
            region_bytes: 4,
            roots: Vec::new(),
            unrecorded: None,
        };
        let obj = lower_object_profile_statics_references(
            &[func],
            &["f0"],
            &[],
            &[],
            Some(&statics),
            &["__lamella_statics_beefcafe"],
            &DescQualifiers::default(),
            RiscvProfile::Rv32im,
        )
        .expect("a reference-owned static lowers");
        let parsed = lamella_elf::read_object(&obj).expect("read the built object");
        let owner = parsed
            .symbols
            .iter()
            .enumerate()
            .find(|(_, s)| s.name == "__lamella_statics_beefcafe")
            .expect("the owner's region is referenced");
        assert!(!owner.1.defined && owner.1.size == 0, "the owner region is undefined, size 0");
        assert!(
            parsed
                .relocations
                .iter()
                .any(|r| r.symbol == owner.0 as u32 && r.addend == 8),
            "the pool word addresses the owner's region at the field's byte offset"
        );
        assert!(
            !parsed.symbols.iter().any(|s| s.name == "__lamella_statics_0badf00d"),
            "this assembly's own region is not referenced when it has no own-static access"
        );
    }

    /// Decodes one encoded stack-map record -- the test-side mirror of the walker's parse (the
    /// ARM tests carry the same helper; the byte format is `crate::stackmaps`' shared layout).
    fn decode_stackmap_record(bytes: &[u8]) -> (u32, u32, u16, u16, u16, Vec<u16>) {
        let word =
            |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
        let half = |o: usize| u16::from_le_bytes([bytes[o], bytes[o + 1]]);
        let count = half(14) as usize;
        let roots = (0..count).map(|i| half(16 + 2 * i)).collect();
        (word(0), word(4), half(8), half(10), half(12), roots)
    }

    /// A leaf callee for the record fixtures: no safepoint, so it must get NO record.
    fn record_leaf() -> Function {
        Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value: 7,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        }
    }

    #[test]
    fn a_slot_just_stored_is_not_reloaded_into_the_same_register() {
        let main = Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::ObjectRef, MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::Alloc {
                            handle: TypeHandle(0),
                            payload_size: 4,
                            ref_offsets: Vec::new().into_boxed_slice(),
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::Call {
                            callee: 1,
                            args: Vec::new(),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        let obj = lamella_elf::read_object(
            &lower_object(&[main, record_leaf()], &["main", "g"], &[], &[]).unwrap(),
        )
        .unwrap();
        let words: Vec<u32> = obj
            .text
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let sp_store = |w: u32| {
            ((w & 0x000F_F07F) == 0x0001_2023)
                .then(|| ((w >> 20) & 31, (((w >> 25) << 5) | ((w >> 7) & 31)) & 0xFFF))
        };
        let sp_load =
            |w: u32| ((w & 0x000F_F07F) == 0x0001_2003).then(|| ((w >> 7) & 31, (w >> 20) & 0xFFF));
        let reloads = words
            .windows(2)
            .filter(|p| matches!((sp_store(p[0]), sp_load(p[1])), (Some(s), Some(l)) if s == l))
            .count();
        assert_eq!(reloads, 0, "a spill-slot load straight after its own store");
    }

    #[test]
    fn lower_object_emits_method_records_with_function_relocations() {
        let main = Function {
            params: Vec::new(),
            ret: Some(MirType::ObjectRef),
            value_types: vec![MirType::ObjectRef, MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::Alloc {
                            handle: TypeHandle(0),
                            payload_size: 4,
                            ref_offsets: Vec::new().into_boxed_slice(),
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::Call {
                            callee: 1,
                            args: Vec::new(),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let obj = lamella_elf::read_object(
            &lower_object(&[main, record_leaf()], &["main", "g"], &[], &[]).unwrap(),
        )
        .unwrap();
        let rec = obj
            .symbols
            .iter()
            .find(|s| s.name == "__lamella_smrec_main")
            .expect("main gets a method record");
        assert!(rec.defined && rec.binding == lamella_elf::Binding::Weak);
        assert!(
            !obj.symbols.iter().any(|s| s.name == "__lamella_smrec_g"),
            "a leaf (no safepoint) gets no record -- it can never appear mid-walk"
        );
        let bytes = &obj.text[rec.value as usize..(rec.value + rec.size) as usize];
        let (_, code_size, mode, frame_words, ret_ra_word, roots) = decode_stackmap_record(bytes);
        assert_eq!(mode, STACKMAP_MODE_METHOD_SLOTS);
        assert!(code_size > 0);
        assert_eq!(frame_words, 4);
        assert_eq!(ret_ra_word, 2, "ra is saved just past the two value slots");
        assert_eq!(roots, vec![STACKMAP_KIND_OBJECT_REF << 14]);
        let main_index = obj
            .symbols
            .iter()
            .position(|s| s.name == "main")
            .expect("main symbol") as u32;
        assert!(
            obj.relocations.iter().any(|r| r.offset == rec.value
                && r.symbol == main_index
                && r.kind == lamella_elf::riscv::R_RISCV_32),
            "the func_addr word carries an R_RISCV_32 to the function symbol"
        );
        let mut z = Encoder::new();
        z.sw(Reg::ZERO, Reg::SP, 0);
        let zero_store = z.finish().unwrap().bytes;
        assert!(
            obj.text.windows(zero_store.len()).any(|w| w == &zero_store[..]),
            "the spilled prologue zeroes the never-written ref slot"
        );
    }

    #[test]
    fn a_reference_cell_is_recorded_as_an_object_ref_root() {
        let main = Function {
            params: Vec::new(),
            ret: None,
            value_types: vec![
                MirType::ValueType {
                    handle: crate::stackmaps::REF_CELL_HANDLE,
                    size: 4,
                    refs: lamella_ir::RefWords::at_word(0),
                    align: 4,
                },
                MirType::I32,
            ],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (ValueId(0), Inst::InitStruct),
                    (
                        ValueId(1),
                        Inst::Call {
                            callee: 1,
                            args: Vec::new(),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(None)),
            }],
        };
        let obj = lamella_elf::read_object(
            &lower_object(&[main, record_leaf()], &["main", "g"], &[], &[]).unwrap(),
        )
        .unwrap();
        let rec = obj
            .symbols
            .iter()
            .find(|s| s.name == "__lamella_smrec_main")
            .expect("main gets a method record");
        let bytes = &obj.text[rec.value as usize..(rec.value + rec.size) as usize];
        let (_, _, mode, _, _, roots) = decode_stackmap_record(bytes);
        assert_eq!(mode, STACKMAP_MODE_METHOD_SLOTS);
        assert_eq!(roots.len(), 1, "the ref cell is the only reference-bearing slot");
        assert_eq!(
            roots[0] >> 14,
            STACKMAP_KIND_OBJECT_REF,
            "the REF_CELL_HANDLE cell must be enumerated as an ObjectRef root, not skipped"
        );
    }

    /// The MEMORY-HOMING gate, pinned: an ObjectRef LIVE ACROSS a call must take the all-spilled
    /// path (its record then enumerates the slot); the SAME shape with the ref DEAD across the
    /// call keeps the register path and gets a HOP-ONLY record (no roots, `ra` at word 0). A ref
    /// surviving a safepoint in a callee-saved register would be invisible to the collector --
    /// this is the tripwire should `any_ref_live_across_safepoint` routing ever loosen.
    #[test]
    fn a_ref_live_across_a_call_takes_the_spilled_path() {
        let build = |live_across: bool| {
            let insts = if live_across {
                vec![
                    (
                        ValueId(1),
                        Inst::Call {
                            callee: 1,
                            args: Vec::new(),
                        },
                    ),
                    (
                        ValueId(2),
                        Inst::Convert {
                            value: ValueId(0),
                            kind: ConvKind::RefToInt,
                        },
                    ),
                ]
            } else {
                vec![
                    (
                        ValueId(2),
                        Inst::Convert {
                            value: ValueId(0),
                            kind: ConvKind::RefToInt,
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::Call {
                            callee: 1,
                            args: Vec::new(),
                        },
                    ),
                ]
            };
            let main = Function {
                params: vec![MirType::ObjectRef],
                ret: Some(MirType::I32),
                value_types: vec![MirType::ObjectRef, MirType::I32, MirType::I32],
                entry: BlockId(0),
                blocks: vec![BasicBlock {
                    params: vec![ValueId(0)],
                    insts,
                    terminator: Some(Terminator::Return(Some(ValueId(2)))),
                }],
            };
            assert!(lamella_ir::verify(&main).is_ok());
            let obj = lamella_elf::read_object(
                &lower_object(&[main, record_leaf()], &["main", "g"], &[], &[]).unwrap(),
            )
            .unwrap();
            let rec = obj
                .symbols
                .iter()
                .find(|s| s.name == "__lamella_smrec_main")
                .expect("a call-bearing function gets a record")
                .clone();
            let bytes = &obj.text[rec.value as usize..(rec.value + rec.size) as usize];
            decode_stackmap_record(bytes)
        };
        let (_, _, _, _, ret_ra_word, roots) = build(true);
        assert_eq!(
            roots,
            vec![STACKMAP_KIND_OBJECT_REF << 14],
            "live-across: the spilled path homes the ref in slot 0 and the record names it"
        );
        assert_eq!(ret_ra_word, 3, "spilled: ra sits past the three value slots");
        let (_, _, _, _, ret_ra_word, roots) = build(false);
        assert!(
            roots.is_empty(),
            "dead-across: the register path's record is hop-only (no live ref is observable)"
        );
        assert_eq!(ret_ra_word, 0, "register path: ra is the first word stored");
    }

    /// WELD: every live root the target-agnostic per-safepoint analysis reports must appear among
    /// the METHOD_SLOTS record's slots at the same offset -- the record enumerates a superset
    /// (all ref slots), and this keeps `method_record_roots` from drifting from
    /// `regalloc::safepoint_roots` (the ARM twin's obligation).
    #[test]
    fn method_record_roots_cover_every_per_site_live_root() {
        let func = Function {
            params: Vec::new(),
            ret: Some(MirType::ObjectRef),
            value_types: vec![MirType::ObjectRef, MirType::I32, MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::Alloc {
                            handle: TypeHandle(0),
                            payload_size: 4,
                            ref_offsets: Vec::new().into_boxed_slice(),
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::Call {
                            callee: 1,
                            args: Vec::new(),
                        },
                    ),
                    (
                        ValueId(2),
                        Inst::Alloc {
                            handle: TypeHandle(0),
                            payload_size: 4,
                            ref_offsets: Vec::new().into_boxed_slice(),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let (offsets, _) = spilled_slot_offsets(&func, 0);
        let record_slots: Vec<i32> = method_record_roots(&func, &[], &offsets)
            .iter()
            .map(|r| i32::from(r & 0x3FFF) * 4)
            .collect();
        let per_site = crate::regalloc::safepoint_roots(&func, &func.value_types);
        let mut live_sites = 0;
        for block_roots in &per_site {
            for roots in block_roots.iter().flatten() {
                for v in roots {
                    live_sites += 1;
                    assert!(
                        record_slots.contains(&offsets[v.index()]),
                        "live root v{} (slot {}) missing from the method record {record_slots:?}",
                        v.index(),
                        offsets[v.index()]
                    );
                }
            }
        }
        assert!(live_sites > 0, "the fixture must exercise live roots");
    }

    #[test]
    fn a_seam_shaped_function_pins_its_reftoint_source() {
        let seam = Function {
            params: vec![MirType::ObjectRef],
            ret: Some(MirType::I32),
            value_types: vec![MirType::ObjectRef, MirType::I32, MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![
                    (
                        ValueId(1),
                        Inst::Convert {
                            value: ValueId(0),
                            kind: ConvKind::RefToInt,
                        },
                    ),
                    (
                        ValueId(2),
                        Inst::CallNative {
                            symbol: 0,
                            args: vec![ValueId(1)],
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(2)))),
            }],
        };
        let (offsets, _) = spilled_slot_offsets(&seam, 0);
        let externs = [alloc::string::String::from("lamella_thread_recv_poll")];
        let roots = method_record_roots(&seam, &externs, &offsets);
        assert_eq!(roots, vec![STACKMAP_KIND_PINNED << 14]);
        let externs = [alloc::string::String::from("lamella_console_write")];
        let roots = method_record_roots(&seam, &externs, &offsets);
        assert_eq!(roots, vec![STACKMAP_KIND_OBJECT_REF << 14]);
    }

    #[test]
    fn statics_rows_emit_the_mode2_record() {
        let statics = AssemblyStatics {
            constructed: Vec::new(),
            suffix: alloc::string::String::from("0badf00d"),
            region_bytes: 12,
            roots: vec![
                STACKMAP_KIND_MANAGED_PTR << 14,
                2 | (STACKMAP_KIND_OBJECT_REF << 14),
            ],
            unrecorded: None,
        };
        let obj = lamella_elf::read_object(
            &lower_object_profile_statics(
                &[record_leaf()],
                &["main"],
                &[],
                &[],
                Some(&statics),
                RiscvProfile::Rv32im,
            )
            .unwrap(),
        )
        .unwrap();
        let rec = obj
            .symbols
            .iter()
            .find(|s| s.name == "__lamella_smstat_0badf00d")
            .expect("the statics record is emitted under the assembly's suffix");
        let bytes = &obj.text[rec.value as usize..(rec.value + rec.size) as usize];
        let (base, region, mode, _, _, roots) = decode_stackmap_record(bytes);
        assert_eq!(mode, STACKMAP_MODE_STATICS);
        assert_eq!(base, 0, "the base word is emitted 0 and patched by relocation");
        assert_eq!(region, 12);
        assert_eq!(roots, statics.roots);
        let reloc = obj
            .relocations
            .iter()
            .find(|r| r.offset == rec.value)
            .expect("the record's base word carries a relocation");
        let target = &obj.symbols[reloc.symbol as usize];
        assert_eq!(target.name, "__lamella_statics_0badf00d");
        assert!(!target.defined, "the region is linker-placed");
        assert_eq!(target.size, 12, "the sized reference drives the RAM layout");
    }

    /// The N-reference descriptor-identity scheme on riscv (the ARM twin, same shared
    /// `descriptor_symbol`): a LIBRARY's own descriptor and a PROGRAM's reference-owned emission
    /// of the SAME type produce ONE symbol (`__lamella_typedesc_<ownerhash>_<token>`, weak in the
    /// library, strong in the program -- the dedupe that preserves identity-by-address), and the
    /// unqualified raw-token name appears in NEITHER object.
    #[test]
    fn descriptor_symbols_qualify_by_owner_across_the_link() {
        let alloc_fn = |handle: u32| Function {
            params: Vec::new(),
            ret: Some(MirType::ObjectRef),
            value_types: vec![MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::Alloc {
                        handle: TypeHandle(handle),
                        payload_size: 4,
                        ref_offsets: Vec::new().into_boxed_slice(),
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let lib_qualifiers = DescQualifiers {
            string: None,
            type_object_class: None,
            own: Some("0bd4d82a".into()),
            references: Vec::new(),
        };
        let lib = lamella_elf::read_object(
            &lower_object_library_statics(
                &[alloc_fn(0x0200_0005)],
                &["L0bd4d82a.f1"],
                &[],
                &[],
                None,
                &[],
                &lib_qualifiers,
            )
            .expect("the library lowers"),
        )
        .expect("read the library object");
        let reference_handle = (crate::resolver::REFERENCE_HANDLE_TABLE << 24) | (1 << 20) | 5;
        let prog_qualifiers = DescQualifiers {
            string: None,
            type_object_class: None,
            own: None,
            references: vec!["aaaaaaaa".into(), "0bd4d82a".into()],
        };
        let prog = lamella_elf::read_object(
            &lower_object_profile_statics_references(
                &[alloc_fn(reference_handle)],
                &["f0"],
                &[],
                &[],
                None,
                &[],
                &prog_qualifiers,
                RiscvProfile::Rv32im,
            )
            .expect("the program lowers"),
        )
        .expect("read the program object");
        let qualified = "__lamella_typedesc_0bd4d82a_33554437";
        let lib_desc = lib
            .symbols
            .iter()
            .find(|s| s.name == qualified)
            .expect("the library's own descriptor takes the owner-qualified name");
        assert_eq!(lib_desc.binding, lamella_elf::Binding::Weak, "library copies are weak");
        let prog_desc = prog
            .symbols
            .iter()
            .find(|s| s.name == qualified)
            .expect("the program's reference-owned descriptor takes the SAME name");
        assert_eq!(
            prog_desc.binding,
            lamella_elf::Binding::Global,
            "the program's copy is strong, so the link dedupes to it"
        );
        for obj in [&lib, &prog] {
            assert!(
                !obj.symbols.iter().any(|s| s.name == "__lamella_typedesc_33554437"),
                "the unqualified raw-token name (the collision surface) must not appear"
            );
        }
    }

    /// No function's symbol spans a descriptor or the ambient `String` word, the LAST function's
    /// included: it ends where the code does, as ARM's ends at its `code_end_label`. Run to the end of
    /// the text, the last function's span held every descriptor laid after it, so a dead-strip that
    /// kept the function followed each one's vtable and itable entries, called or not: a corlib whose
    /// last function a boxed corlib enum's `ToString` reaches kept `Environment.TickCount`, and the
    /// image failed to link on the clock seam no RISC-V archive defines.
    #[test]
    fn no_function_symbol_spans_a_descriptor() {
        let alloc_fn = |handle: u32| Function {
            params: Vec::new(),
            ret: Some(MirType::ObjectRef),
            value_types: vec![MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::Alloc {
                        handle: TypeHandle(handle),
                        payload_size: 4,
                        ref_offsets: Vec::new().into_boxed_slice(),
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let leaf = Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(ValueId(0), Inst::ConstInt { ty: MirType::I32, value: 7 })],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let library = lamella_elf::read_object(
            &lower_object_library_statics(
                &[alloc_fn(0x0200_0005), leaf.clone()],
                &["L0bd4d82a.f1", "L0bd4d82a.f2"],
                &[],
                &[],
                None,
                &[],
                &DescQualifiers {
                    string: None,
                    type_object_class: None,
                    own: Some("0bd4d82a".into()),
                    references: Vec::new(),
                },
            )
            .expect("the library lowers"),
        )
        .expect("read the library object");
        let program = lamella_elf::read_object(
            &lower_object_profile_statics_references(
                &[alloc_fn(0x0200_0005), leaf],
                &["f0", "f1"],
                &[],
                &[],
                None,
                &[],
                &DescQualifiers {
                    string: None,
                    type_object_class: None,
                    own: None,
                    references: Vec::new(),
                },
                RiscvProfile::Rv32im,
            )
            .expect("the program lowers"),
        )
        .expect("read the program object");
        for (what, obj) in [("library", &library), ("program", &program)] {
            let laid: Vec<&lamella_elf::ParsedSymbol> = obj
                .symbols
                .iter()
                .filter(|s| {
                    s.defined
                        && (s.name.starts_with(lamella_elf::TYPE_DESC_PREFIX)
                            || s.name == STRING_TYPEDESC_SYMBOL)
                })
                .collect();
            assert!(
                laid.iter().any(|s| s.name.starts_with(lamella_elf::TYPE_DESC_PREFIX)),
                "the {what}'s allocation lays a descriptor"
            );
            for function in obj
                .symbols
                .iter()
                .filter(|s| s.defined && s.kind == lamella_elf::SymbolType::Func)
            {
                let span = function.value..function.value + function.size;
                for data in &laid {
                    assert!(
                        !span.contains(&data.value),
                        "the {what}'s {} ({span:#x?}) spans {} at {:#x}",
                        function.name,
                        data.name,
                        data.value
                    );
                }
            }
        }
    }

    fn branch_to_the_next_block(true_edge_next: bool) -> Function {
        let i32t = MirType::I32;
        let (if_true, if_false) = if true_edge_next {
            (BlockId(1), BlockId(2))
        } else {
            (BlockId(2), BlockId(1))
        };
        Function {
            params: vec![i32t],
            ret: Some(i32t),
            value_types: vec![i32t, i32t, i32t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![
                BasicBlock {
                    params: vec![ValueId(0)],
                    insts: vec![
                        (ValueId(1), Inst::ConstInt { ty: i32t, value: 0 }),
                        (
                            ValueId(2),
                            Inst::Compare {
                                op: CmpOp::Eq,
                                lhs: ValueId(0),
                                rhs: ValueId(1),
                            },
                        ),
                    ],
                    terminator: Some(Terminator::Branch {
                        cond: ValueId(2),
                        if_true,
                        true_args: Vec::new(),
                        if_false,
                        false_args: Vec::new(),
                    }),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![(ValueId(3), Inst::ConstInt { ty: i32t, value: 1 })],
                    terminator: Some(Terminator::Return(Some(ValueId(3)))),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![(ValueId(4), Inst::ConstInt { ty: i32t, value: 0 })],
                    terminator: Some(Terminator::Return(Some(ValueId(4)))),
                },
            ],
        }
    }

    #[test]
    fn an_edge_to_the_next_block_falls_through() {
        let is_branch = |w: u32| (w & 0x7F) == 0x63;
        let offset_is = |w: u32, imm4_1: u32| (w & 0xFE00_0F80) == (imm4_1 << 8);
        let is_jump = |w: u32| (w & 0xFFF) == 0x06F;
        let shapes: Vec<(usize, usize, usize)> = [false, true]
            .into_iter()
            .map(|true_edge_next| {
                let func = branch_to_the_next_block(true_edge_next);
                assert!(lamella_ir::verify(&func).is_ok());
                let words: Vec<u32> = lower(&func)
                    .expect("a two-way branch lowers")
                    .chunks_exact(4)
                    .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
                let to_next = words
                    .iter()
                    .filter(|&&w| w == 0x0040_006F || (is_branch(w) && offset_is(w, 2)))
                    .count();
                let over_a_jump = words
                    .windows(2)
                    .filter(|p| is_branch(p[0]) && offset_is(p[0], 4) && is_jump(p[1]))
                    .count();
                let branches = words.iter().filter(|&&w| is_branch(w)).count();
                (to_next, over_a_jump, branches)
            })
            .collect();
        assert_eq!(
            shapes,
            [(0, 0, 1), (0, 0, 1)],
            "(jumps that go nowhere, branches over one, conditional branches) per layout"
        );
    }

    #[test]
    fn a_compare_reused_by_a_later_block_branch_materializes() {
        let i32t = MirType::I32;
        let func = Function {
            params: vec![i32t],
            ret: Some(i32t),
            value_types: vec![i32t, i32t, i32t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![
                BasicBlock {
                    params: vec![ValueId(0)],
                    insts: vec![
                        (ValueId(1), Inst::ConstInt { ty: i32t, value: 0 }),
                        (
                            ValueId(2),
                            Inst::Compare {
                                op: CmpOp::Eq,
                                lhs: ValueId(0),
                                rhs: ValueId(1),
                            },
                        ),
                    ],
                    terminator: Some(Terminator::Branch {
                        cond: ValueId(2),
                        if_true: BlockId(1),
                        true_args: Vec::new(),
                        if_false: BlockId(1),
                        false_args: Vec::new(),
                    }),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: Vec::new(),
                    terminator: Some(Terminator::Branch {
                        cond: ValueId(2),
                        if_true: BlockId(2),
                        true_args: Vec::new(),
                        if_false: BlockId(3),
                        false_args: Vec::new(),
                    }),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![(ValueId(3), Inst::ConstInt { ty: i32t, value: 1 })],
                    terminator: Some(Terminator::Return(Some(ValueId(3)))),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![(ValueId(4), Inst::ConstInt { ty: i32t, value: 0 })],
                    terminator: Some(Terminator::Return(Some(ValueId(4)))),
                },
            ],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        let code = lower(&func).expect("a reused compare lowers");
        let words: Vec<u32> = code
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert!(
            words
                .iter()
                .any(|w| w & 0x0000_707F == 0x0000_3013 && (w >> 20) == 1),
            "the Eq compare materializes its 0/1 via SLTIU ..., 1"
        );
        let branch_on_value = words
            .iter()
            .filter(|w| *w & 0x0000_607F == 0x0000_0063 && ((*w >> 20) & 31) == 0)
            .count();
        assert!(
            branch_on_value >= 2,
            "both branch sites test the materialized compare against zero (found {branch_on_value})"
        );
    }

    #[test]
    fn value_type_call_words_round_up() {
        let types = |size| {
            vec![MirType::ValueType {
                handle: lamella_ir::TypeHandle(0),
                size,
                refs: lamella_ir::RefWords::NONE,
                align: 4,
            }]
        };
        assert_eq!(value_words(&types(1), ValueId(0)), 1);
        assert_eq!(value_words(&types(3), ValueId(0)), 1);
        assert_eq!(value_words(&types(4), ValueId(0)), 1);
        assert_eq!(value_words(&types(5), ValueId(0)), 2);
        assert_eq!(value_words(&types(8), ValueId(0)), 2);
        assert_eq!(
            value_words(&types(9), ValueId(0)),
            3,
            "9..11 bytes go by reference (> 2)"
        );
    }

    #[test]
    fn a_merge_moves_every_word_of_a_multi_word_parameter() {
        let i64t = MirType::I64;
        let func = Function {
            params: Vec::new(),
            ret: Some(i64t),
            value_types: vec![i64t, i64t],
            entry: BlockId(0),
            blocks: vec![
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![(
                        ValueId(0),
                        Inst::ConstInt {
                            ty: i64t,
                            value: 9_000_000_000,
                        },
                    )],
                    terminator: Some(Terminator::Jump {
                        target: BlockId(1),
                        args: vec![ValueId(0)],
                    }),
                },
                BasicBlock {
                    params: vec![ValueId(1)],
                    insts: Vec::new(),
                    terminator: Some(Terminator::Return(Some(ValueId(1)))),
                },
            ],
        };
        let bytes = lower(&func).expect("an i64 through a merge lowers");
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let lw_t0_sp = |w: u32| w & 0x7F == 0x03 && (w >> 12) & 7 == 2 && (w >> 15) & 0x1F == 2 && (w >> 7) & 0x1F == 5;
        let sw_t0_sp = |w: u32| w & 0x7F == 0x23 && (w >> 12) & 7 == 2 && (w >> 15) & 0x1F == 2 && (w >> 20) & 0x1F == 5;
        let i_imm = |w: u32| (w as i32) >> 20;
        let s_imm = |w: u32| {
            let imm = (((w >> 25) & 0x7F) << 5) | ((w >> 7) & 0x1F);
            ((imm as i32) << 20) >> 20
        };
        let moves: Vec<(i32, i32)> = words
            .windows(2)
            .filter(|p| lw_t0_sp(p[0]) && sw_t0_sp(p[1]))
            .map(|p| (i_imm(p[0]), s_imm(p[1])))
            .collect();
        assert!(
            !moves.is_empty(),
            "the merge must move its argument into the parameter's slot"
        );
        assert!(
            moves
                .iter()
                .any(|&(src, dst)| moves.contains(&(src + 4, dst + 4))),
            "the SAME move must repeat one word up -- the high half of the i64. saw {moves:?}"
        );
    }

    /// `lw t1, imm(t0)` -- the load a field/indirect read issues once the base address is in t0.
    fn lw_t1_from_t0(w: u32) -> bool {
        w & 0x7F == 0x03 && (w >> 12) & 7 == 2 && (w >> 15) & 0x1F == 5 && (w >> 7) & 0x1F == 6
    }

    /// `sw t1, imm(sp)` -- the store that lands one loaded word in a frame slot.
    fn sw_t1_to_sp(w: u32) -> bool {
        w & 0x7F == 0x23 && (w >> 12) & 7 == 2 && (w >> 15) & 0x1F == 2 && (w >> 20) & 0x1F == 6
    }

    /// Every (load offset from t0, store offset into the frame) COUPLE in the image. Following the
    /// couples is what distinguishes moving two words from moving one word twice, or from the
    /// adjacent pair a 64-bit literal writes by itself.
    fn word_moves_through_t0(bytes: &[u8]) -> Vec<(i32, i32)> {
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let i_imm = |w: u32| (w as i32) >> 20;
        let s_imm = |w: u32| {
            let imm = (((w >> 25) & 0x7F) << 5) | ((w >> 7) & 0x1F);
            ((imm as i32) << 20) >> 20
        };
        words
            .windows(2)
            .filter(|p| lw_t1_from_t0(p[0]) && sw_t1_to_sp(p[1]))
            .map(|p| (i_imm(p[0]), s_imm(p[1])))
            .collect()
    }

    #[test]
    fn a_64_bit_indirect_load_reads_the_word_pair() {
        let func = Function {
            params: Vec::new(),
            ret: Some(MirType::I64),
            value_types: vec![MirType::NativeInt, MirType::I64],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: MirType::NativeInt,
                            value: 0x2000_1000,
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::Load {
                            address: ValueId(0),
                            width: 8,
                            signed: false,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        let moves = word_moves_through_t0(&lower(&func).expect("a 64-bit ldind lowers"));
        let low = moves
            .iter()
            .find(|&&(src, _)| src == 0)
            .copied()
            .expect("the low word is read from the address");
        assert!(
            moves.contains(&(4, low.1 + 4)),
            "the HIGH word must be read from address+4 into the next slot word. saw {moves:?}"
        );
    }

    #[test]
    fn a_64_bit_field_moves_both_words() {
        let func = Function {
            params: vec![MirType::ObjectRef],
            ret: Some(MirType::I64),
            value_types: vec![MirType::ObjectRef, MirType::I64],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![(
                    ValueId(1),
                    Inst::FieldLoad {
                        base: ValueId(0),
                        offset: 8,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        let moves = word_moves_through_t0(&lower(&func).expect("a 64-bit field load lowers"));
        let low = moves
            .iter()
            .find(|&&(src, _)| src == 8)
            .copied()
            .expect("the low word is read from the field offset");
        assert!(
            moves.contains(&(12, low.1 + 4)),
            "the HIGH word must be read from offset+4 into the next slot word. saw {moves:?}"
        );
    }

    #[test]
    fn a_type_name_walks_the_descriptor_instead_of_answering_null() {
        let func = Function {
            params: vec![MirType::NativeInt],
            ret: Some(MirType::ObjectRef),
            value_types: vec![MirType::NativeInt, MirType::ObjectRef, MirType::I64],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![
                    (
                        ValueId(2),
                        Inst::ConstInt {
                            ty: MirType::I64,
                            value: 1,
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::TypeName {
                            descriptor: ValueId(0),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        let bytes = lower(&func).expect("a type-name read lowers");
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let i_imm = |w: u32| (w as i32) >> 20;
        let reads_from_t0_at = |off: i32| {
            words
                .iter()
                .any(|&w| lw_t1_from_t0(w) && i_imm(w) == off)
        };
        assert!(
            reads_from_t0_at(0),
            "the walk must read the descriptor's mark word, to tell an array-form descriptor"
        );
        let addi = |w: u32, imm: i32| w & 0x7f == 0x13 && (w >> 12) & 0x7 == 0 && i_imm(w) == imm;
        assert!(
            words.iter().any(|&w| addi(w, crate::resolver::ARRAY_ITABLE_OFFSET as i32)),
            "an array-form descriptor's itable is walked from its fixed offset, not refused"
        );
        assert!(
            reads_from_t0_at(4),
            "the walk must read the reference count at desc+4, which locates the itable"
        );
    }

    #[test]
    fn a_type_object_walks_to_the_name_word_and_answers_past_its_header() {
        let func = Function {
            params: vec![MirType::NativeInt],
            ret: Some(MirType::ObjectRef),
            value_types: vec![MirType::NativeInt, MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![(
                    ValueId(1),
                    Inst::TypeObject {
                        descriptor: ValueId(0),
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        assert!(matches!(lower(&func), Err(LowerError::Unsupported)), "no Type object on the flat path");
        let bytes = lower_object(&[func], &["m"], &[], &[]).expect("a type-object read lowers");
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let i_imm = |w: u32| (w as i32) >> 20;
        let reads_from_t0_at = |off: i32| words.iter().any(|&w| lw_t1_from_t0(w) && i_imm(w) == off);
        assert!(reads_from_t0_at(0), "the walk must read the descriptor's mark word");
        assert!(reads_from_t0_at(4), "the walk must read a class's reference count at desc+4");
        let addi = |w: u32, imm: i32| w & 0x7f == 0x13 && (w >> 12) & 0x7 == 0 && i_imm(w) == imm;
        assert!(
            words.iter().any(|&w| addi(w, 12)),
            "the object is 12 bytes past the last itable entry: the count, the name word and its header"
        );
        assert!(
            words.iter().any(|&w| addi(w, crate::resolver::ARRAY_ITABLE_OFFSET as i32)),
            "an array-form descriptor's itable is found at its fixed offset"
        );
    }

    #[test]
    fn a_sub_word_struct_field_copies_width_exact() {
        let flag = MirType::ValueType {
            handle: lamella_ir::TypeHandle(0),
            size: 1,
            refs: lamella_ir::RefWords::NONE,
            align: 1,
        };
        let func = Function {
            params: vec![MirType::ObjectRef],
            ret: Some(MirType::I32),
            value_types: vec![MirType::ObjectRef, flag, MirType::I32, MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![
                    (
                        ValueId(1),
                        Inst::FieldLoad {
                            base: ValueId(0),
                            offset: 0,
                        },
                    ),
                    (
                        ValueId(2),
                        Inst::FieldStore {
                            base: ValueId(0),
                            offset: 0,
                            value: ValueId(1),
                        },
                    ),
                    (
                        ValueId(3),
                        Inst::ConstInt {
                            ty: MirType::I32,
                            value: 0,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(3)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        let code = lower(&func).expect("a sub-word struct field copy lowers");
        let words: Vec<u32> = code
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert!(
            words.iter().any(|w| w & 0x0000_707F == 0x0000_4003),
            "the sub-word field load goes through LBU"
        );
        assert!(
            words.iter().any(|w| w & 0x0000_707F == 0x0000_0023),
            "the sub-word field store goes through SB"
        );
    }

    /// Every load and store in `code` as `(word index, base register, signed immediate)`, decoded
    /// from the instruction bits the way the hardware reads them.
    fn memory_accesses(code: &[u8]) -> Vec<(usize, u32, i32)> {
        code.chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .enumerate()
            .filter_map(|(i, w)| {
                let rs1 = (w >> 15) & 0x1f;
                match w & 0x7f {
                    0x03 => Some((i, rs1, (w as i32) >> 20)),
                    0x23 => Some((i, rs1, (((w as i32) >> 25) << 5) | ((w >> 7) & 0x1f) as i32)),
                    _ => None,
                }
            })
            .collect()
    }

    /// `let x = base.field; base.field = x;`, where the field is a struct of `size` bytes aligned to
    /// `align` at `offset`, and `base` a pointer or a struct in its own stack slot.
    fn struct_field_round_trip(base: MirType, size: u32, align: u32, offset: u32) -> Function {
        let field = MirType::ValueType {
            handle: lamella_ir::TypeHandle(0),
            size,
            refs: lamella_ir::RefWords::NONE,
            align,
        };
        let local = matches!(base, MirType::ValueType { .. });
        let copies = [
            (ValueId(1), Inst::FieldLoad { base: ValueId(0), offset }),
            (ValueId(2), Inst::FieldStore { base: ValueId(0), offset, value: ValueId(1) }),
            (ValueId(3), Inst::ConstInt { ty: MirType::I32, value: 0 }),
        ];
        let zeroed = local.then_some((ValueId(0), Inst::InitStruct));
        Function {
            params: if local { Vec::new() } else { vec![base] },
            ret: Some(MirType::I32),
            value_types: vec![base, field, MirType::I32, MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: if local { Vec::new() } else { vec![ValueId(0)] },
                insts: zeroed.into_iter().chain(copies).collect(),
                terminator: Some(Terminator::Return(Some(ValueId(3)))),
            }],
        }
    }

    /// The structs a program declares with fields under a word, as `(size, align)`, on both sides of
    /// the number of units that is copied without a loop.
    const UNDER_A_WORD: [(u32, u32); 10] =
        [(1, 1), (4, 1), (5, 1), (6, 2), (7, 1), (8, 1), (12, 1), (18, 2), (44, 2), (300, 1)];

    /// Each of [`UNDER_A_WORD`] as a field reached through a pointer, near it and far from it, and as
    /// one of a struct in its own slot, at offsets that its alignment allows and a word's would not.
    fn struct_fields_under_a_word() -> Vec<(String, u32, Function)> {
        let mut cases = Vec::new();
        for (size, align) in UNDER_A_WORD {
            for offset in [0, align, 28 + 3 * align, 1000 + align] {
                let function = struct_field_round_trip(MirType::ManagedPtr, size, align, offset);
                cases.push((format!("{size} bytes aligned to {align}, at {offset} of a pointer"), align, function));
            }
            let holder = MirType::ValueType {
                handle: lamella_ir::TypeHandle(1),
                size: (size + 40).next_multiple_of(4),
                refs: lamella_ir::RefWords::NONE,
                align: 4,
            };
            for offset in [0, align, 28 + 3 * align] {
                let function = struct_field_round_trip(holder, size, align, offset);
                cases.push((format!("{size} bytes aligned to {align}, at {offset} of a local struct"), align, function));
            }
        }
        cases
    }

    #[test]
    fn a_struct_aligned_to_less_than_a_word_is_copied_by_no_wider_unit() {
        for (what, align, function) in struct_fields_under_a_word() {
            assert!(lamella_ir::verify(&function).is_ok(), "{what}");
            let code = lower(&function).unwrap_or_else(|e| panic!("{what}: {e:?}"));
            for (at, base, offset) in memory_accesses(&code) {
                let word = u32::from_le_bytes(code[at * 4..at * 4 + 4].try_into().expect("four bytes"));
                let width = 1u32 << ((word >> 12) & 3);
                if base == 2 {
                    assert!(offset as u32 % width == 0, "{what}: {width} bytes at {offset} of the frame");
                } else {
                    assert!(width <= align, "{what}: {width} bytes at once through x{base}");
                }
            }
        }
    }

    #[test]
    fn a_sub_word_tail_past_the_frame_immediate_stays_inside_the_frame() {
        let pair = MirType::ValueType {
            handle: lamella_ir::TypeHandle(0),
            size: 2,
            refs: lamella_ir::RefWords::NONE,
            align: 1,
        };
        let cell = MirType::ValueType {
            handle: lamella_ir::TypeHandle(1),
            size: 3,
            refs: lamella_ir::RefWords::NONE,
            align: 1,
        };
        let fillers = 600u32;
        let mut value_types = vec![MirType::ObjectRef];
        let mut insts: Vec<(ValueId, Inst)> = (1..=fillers)
            .map(|i| {
                value_types.push(MirType::I32);
                (
                    ValueId(i),
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value: i64::from(i),
                    },
                )
            })
            .collect();
        let v = |k: u32| ValueId(fillers + k);
        let body = [
            (
                v(1),
                pair,
                Inst::FieldLoad {
                    base: ValueId(0),
                    offset: 0,
                },
            ),
            (
                v(2),
                MirType::I32,
                Inst::FieldStore {
                    base: ValueId(0),
                    offset: 0,
                    value: v(1),
                },
            ),
            (
                v(3),
                cell,
                Inst::FieldLoad {
                    base: ValueId(0),
                    offset: 0,
                },
            ),
            (
                v(4),
                pair,
                Inst::FieldLoad {
                    base: v(3),
                    offset: 0,
                },
            ),
            (
                v(5),
                MirType::I32,
                Inst::FieldStore {
                    base: v(3),
                    offset: 0,
                    value: v(4),
                },
            ),
            (
                v(6),
                MirType::I32,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: 0,
                },
            ),
        ];
        for (id, ty, inst) in body {
            value_types.push(ty);
            insts.push((id, inst));
        }
        let func = Function {
            params: vec![MirType::ObjectRef],
            ret: Some(MirType::I32),
            value_types,
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts,
                terminator: Some(Terminator::Return(Some(v(6)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        let code = lower(&func).expect("a far sub-word copy lowers");
        let below_sp: Vec<_> = memory_accesses(&code)
            .into_iter()
            .filter(|&(_, base, imm)| base == 2 && imm < 0)
            .collect();
        assert!(
            below_sp.is_empty(),
            "sp-relative accesses below the frame, as (word, base, offset): {below_sp:?}"
        );
    }

    #[test]
    fn a_value_type_past_two_kilobytes_copies_through_its_pointer_at_every_offset() {
        let big = MirType::ValueType {
            handle: lamella_ir::TypeHandle(0),
            size: 2052,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let func = Function {
            params: vec![big],
            ret: Some(big),
            value_types: vec![big],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: Vec::new(),
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        let code = lower(&func).expect("a struct past 2 KB passes and returns by reference");
        let negative: Vec<_> = memory_accesses(&code)
            .into_iter()
            .filter(|&(_, _, imm)| imm < 0)
            .collect();
        assert!(
            negative.is_empty(),
            "accesses before their base, as (word, base, offset): {negative:?}"
        );
    }

    #[test]
    fn classifies_pointer_bases() {
        let types = [
            MirType::ObjectRef,
            MirType::ManagedPtr,
            MirType::I32,
            MirType::ValueType {
                handle: lamella_ir::TypeHandle(0),
                size: 8,
                refs: lamella_ir::RefWords::NONE,
                align: 4,
            },
            MirType::NativeInt,
        ];
        assert!(is_pointer(&types, ValueId(0)));
        assert!(is_pointer(&types, ValueId(1)));
        assert!(!is_pointer(&types, ValueId(2)));
        assert!(!is_pointer(&types, ValueId(3)));
        assert!(is_pointer(&types, ValueId(4)));
    }

    /// A two-element `int[]` hand-laid in RAM: set the length, store a[0]=20 and a[1]=22, load
    /// them back and sum -> 42. Exercises ArrayStore/ArrayLoad (with the bounds check) over a
    /// pointer base; the length word at offset 0 is set with a FieldStore.
    fn array_function() -> Function {
        let i32t = MirType::I32;
        let cint = |v: i64| Inst::ConstInt { ty: i32t, value: v };
        Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![
                MirType::ObjectRef,
                i32t,
                i32t,
                i32t,
                i32t,
                i32t,
                i32t,
                i32t,
                i32t,
                i32t,
                i32t,
                i32t,
            ],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: MirType::ObjectRef,
                            value: 0x8010_0000,
                        },
                    ),
                    (ValueId(1), cint(2)),
                    (
                        ValueId(2),
                        Inst::FieldStore {
                            base: ValueId(0),
                            offset: 0,
                            value: ValueId(1),
                        },
                    ),
                    (ValueId(3), cint(20)),
                    (ValueId(4), cint(0)),
                    (
                        ValueId(5),
                        Inst::ArrayStore {
                            array: ValueId(0),
                            index: ValueId(4),
                            value: ValueId(3),
                            element_size: 4,
                        },
                    ),
                    (ValueId(6), cint(22)),
                    (ValueId(7), cint(1)),
                    (
                        ValueId(8),
                        Inst::ArrayStore {
                            array: ValueId(0),
                            index: ValueId(7),
                            value: ValueId(6),
                            element_size: 4,
                        },
                    ),
                    (
                        ValueId(9),
                        Inst::ArrayLoad {
                            array: ValueId(0),
                            index: ValueId(4),
                            element_size: 4,
                            signed: false,
                        },
                    ),
                    (
                        ValueId(10),
                        Inst::ArrayLoad {
                            array: ValueId(0),
                            index: ValueId(7),
                            element_size: 4,
                            signed: false,
                        },
                    ),
                    (
                        ValueId(11),
                        Inst::Binary {
                            op: BinOp::Add,
                            lhs: ValueId(9),
                            rhs: ValueId(10),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(11)))),
            }],
        }
    }

    #[test]
    fn lowers_word_array_access() {
        let func = array_function();
        assert!(lamella_ir::verify(&func).is_ok());
        let code = lower(&func).expect("word array access lowers to RV32IM");
        assert!(!code.is_empty());
    }

    #[test]
    fn lowers_sub_word_array_elements() {
        for size in [1u32, 2] {
            let mut func = array_function();
            for (_, inst) in &mut func.blocks[0].insts {
                match inst {
                    Inst::ArrayStore { element_size, .. }
                    | Inst::ArrayLoad { element_size, .. } => *element_size = size,
                    _ => {}
                }
            }
            assert!(lamella_ir::verify(&func).is_ok());
            assert!(lower(&func).is_ok(), "element_size {size} lowers");
        }
    }

    #[test]
    fn register_path_rejects_eight_byte_array_elements() {
        let mut func = array_function();
        if let Inst::ArrayStore { element_size, .. } = &mut func.blocks[0].insts[5].1 {
            *element_size = 8;
        }
        assert_eq!(lower(&func), Err(LowerError::Unsupported));
    }

    #[test]
    fn lowers_array_element_address() {
        let i32t = MirType::I32;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![MirType::ObjectRef, i32t, MirType::ManagedPtr, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: MirType::ObjectRef,
                            value: 0x8010_0000,
                        },
                    ),
                    (ValueId(1), Inst::ConstInt { ty: i32t, value: 1 }),
                    (
                        ValueId(2),
                        Inst::ArrayElemAddr {
                            array: ValueId(0),
                            index: ValueId(1),
                            element_size: 4,
                        },
                    ),
                    (
                        ValueId(3),
                        Inst::Load {
                            address: ValueId(2),
                            width: 4,
                            signed: false,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(3)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(lower(&func).is_ok(), "ldelema lowers to RV32IM");
    }

    #[test]
    fn lowers_a_call() {
        let i32t = MirType::I32;
        let main = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: i32t,
                            value: 40,
                        },
                    ),
                    (ValueId(1), Inst::ConstInt { ty: i32t, value: 2 }),
                    (
                        ValueId(2),
                        Inst::Call {
                            callee: 1,
                            args: vec![ValueId(0), ValueId(1)],
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(2)))),
            }],
        };
        let add = Function {
            params: vec![i32t, i32t],
            ret: Some(i32t),
            value_types: vec![i32t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0), ValueId(1)],
                insts: vec![(
                    ValueId(2),
                    Inst::Binary {
                        op: BinOp::Add,
                        lhs: ValueId(0),
                        rhs: ValueId(1),
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(2)))),
            }],
        };
        let code = lower_module(&[main, add]).expect("a module with a call lowers");
        assert!(!code.is_empty());
    }

    /// A one-conversion function typed by the kind's own result and input: `RefToInt` reads an
    /// ObjectRef, the rest read an int; the result carries `kind.result_type()`. The sub-word and
    /// reinterpret forms lower; a float conversion, which needs the soft-float helpers, is rejected.
    fn convert_function(kind: ConvKind) -> Function {
        let result_ty = kind.result_type();
        let input_ty = match kind {
            ConvKind::RefToInt => MirType::ObjectRef,
            _ => MirType::I32,
        };
        Function {
            params: Vec::new(),
            ret: Some(result_ty),
            value_types: vec![input_ty, result_ty],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: input_ty,
                            value: 0xAA,
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::Convert {
                            value: ValueId(0),
                            kind,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        }
    }

    #[test]
    fn lowers_sub_word_and_reinterpret_conversions() {
        for kind in [
            ConvKind::SignExtend8,
            ConvKind::ZeroExtend8,
            ConvKind::SignExtend16,
            ConvKind::ZeroExtend16,
            ConvKind::RefToInt,
            ConvKind::IntToRef,
            ConvKind::ToNativeInt,
        ] {
            let func = convert_function(kind);
            assert!(lamella_ir::verify(&func).is_ok(), "{kind:?} must verify");
            assert!(lower(&func).is_ok(), "{kind:?} must lower");
        }
    }

    #[test]
    fn the_flat_path_rejects_float_conversion() {
        let func = convert_function(ConvKind::IntToFloat32);
        assert_eq!(lower(&func), Err(LowerError::Unsupported));
    }

    #[test]
    fn the_object_path_lowers_a_float_remainder_to_fmod() {
        let n = ValueId;
        let rem = |lhs, rhs| Inst::Binary {
            op: BinOp::RemSigned,
            lhs,
            rhs,
        };
        let func = Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![
                MirType::F32,
                MirType::F32,
                MirType::F32,
                MirType::F64,
                MirType::F64,
                MirType::F64,
                MirType::I32,
            ],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::ConstInt {
                            ty: MirType::F32,
                            value: i64::from(7.5f32.to_bits()),
                        },
                    ),
                    (
                        n(1),
                        Inst::ConstInt {
                            ty: MirType::F32,
                            value: i64::from(2.0f32.to_bits()),
                        },
                    ),
                    (n(2), rem(n(0), n(1))),
                    (
                        n(3),
                        Inst::ConstInt {
                            ty: MirType::F64,
                            value: 7.5f64.to_bits() as i64,
                        },
                    ),
                    (
                        n(4),
                        Inst::ConstInt {
                            ty: MirType::F64,
                            value: 2.0f64.to_bits() as i64,
                        },
                    ),
                    (n(5), rem(n(3), n(4))),
                    (
                        n(6),
                        Inst::ConstInt {
                            ty: MirType::I32,
                            value: 0,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(6)))),
            }],
        };
        let bytes = lower_object(&[func], &["f0"], &[], &[]).expect("a float remainder lowers");
        let obj = lamella_elf::read_object(&bytes).unwrap();
        let has = |name: &str| obj.symbols.iter().any(|s| s.name == name && !s.defined);
        assert!(has("fmodf"), "f32 % -> fmodf");
        assert!(has("fmod"), "f64 % -> fmod");
    }

    #[test]
    fn the_object_path_lowers_float_ops() {
        let f64t = MirType::F64;
        let i32t = MirType::I32;
        let n = ValueId;
        let f64c = |bits: f64| Inst::ConstInt {
            ty: f64t,
            value: bits.to_bits() as i64,
        };
        let arith = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![f64t, f64t, f64t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (n(0), f64c(6.0)),
                    (n(1), f64c(7.0)),
                    (
                        n(2),
                        Inst::Binary {
                            op: BinOp::Mul,
                            lhs: n(0),
                            rhs: n(1),
                        },
                    ),
                    (
                        n(3),
                        Inst::Convert {
                            value: n(2),
                            kind: ConvKind::Float64ToInt,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(3)))),
            }],
        };
        let cmp = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![f64t, f64t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (n(0), f64c(6.0)),
                    (n(1), f64c(7.0)),
                    (
                        n(2),
                        Inst::Compare {
                            op: CmpOp::SignedLt,
                            lhs: n(0),
                            rhs: n(1),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(2)))),
            }],
        };
        assert!(
            lower_object(&[arith], &["f0"], &[], &[]).is_ok(),
            "float arithmetic + conversion lower on the object path"
        );
        assert!(
            lower_object(&[cmp], &["f0"], &[], &[]).is_ok(),
            "a float compare lowers on the object path"
        );
    }

    #[test]
    fn lowers_wide_value_types_by_reference_and_sret() {
        let n = ValueId;
        let s = MirType::ValueType {
            handle: TypeHandle(1),
            size: 12,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let make = Function {
            params: Vec::new(),
            ret: Some(s),
            value_types: vec![s, MirType::I32, MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (n(0), Inst::InitStruct),
                    (n(1), Inst::ConstInt { ty: MirType::I32, value: 42 }),
                    (
                        n(2),
                        Inst::FieldStore {
                            base: n(0),
                            offset: 0,
                            value: n(1),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(0)))),
            }],
        };
        let take = Function {
            params: vec![s],
            ret: Some(MirType::I32),
            value_types: vec![s, MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![n(0)],
                insts: vec![(n(1), Inst::FieldLoad { base: n(0), offset: 0 })],
                terminator: Some(Terminator::Return(Some(n(1)))),
            }],
        };
        assert!(
            lower_module(&[make]).is_ok(),
            "a 3-word sret return lowers"
        );
        assert!(
            lower_module(&[take]).is_ok(),
            "a 3-word by-value parameter lowers"
        );
    }

    #[test]
    fn lowers_value_type_struct_locals() {
        let i32t = MirType::I32;
        let point = MirType::ValueType {
            handle: TypeHandle(1),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![point, i32t, i32t, point, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (n(0), Inst::InitStruct),
                    (
                        n(1),
                        Inst::ConstInt {
                            ty: i32t,
                            value: 42,
                        },
                    ),
                    (
                        n(2),
                        Inst::FieldStore {
                            base: n(0),
                            offset: 0,
                            value: n(1),
                        },
                    ),
                    (n(3), Inst::CopyStruct { src: n(0) }),
                    (
                        n(4),
                        Inst::FieldLoad {
                            base: n(3),
                            offset: 0,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(4)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(lower(&func).is_ok(), "struct local lowers to RV32IM");
    }

    #[test]
    fn lowers_small_value_type_call_return() {
        let i32t = MirType::I32;
        let point = MirType::ValueType {
            handle: TypeHandle(1),
            size: 8,
            refs: lamella_ir::RefWords::NONE,
            align: 4,
        };
        let n = ValueId;
        let make = Function {
            params: Vec::new(),
            ret: Some(point),
            value_types: vec![point],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(n(0), Inst::InitStruct)],
                terminator: Some(Terminator::Return(Some(n(0)))),
            }],
        };
        let main = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![point, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::Call {
                            callee: 1,
                            args: Vec::new(),
                        },
                    ),
                    (
                        n(1),
                        Inst::FieldLoad {
                            base: n(0),
                            offset: 0,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(1)))),
            }],
        };
        assert!(
            lower_module(&[main, make]).is_ok(),
            "a small value-type call return rides a0:a1"
        );
    }

    #[test]
    fn lowers_block_copy_and_fill() {
        let i32t = MirType::I32;
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: None,
            value_types: vec![MirType::ObjectRef, MirType::ObjectRef, i32t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::ConstInt {
                            ty: MirType::ObjectRef,
                            value: 0x8010_0000,
                        },
                    ),
                    (
                        n(1),
                        Inst::ConstInt {
                            ty: MirType::ObjectRef,
                            value: 0x8010_0100,
                        },
                    ),
                    (n(2), Inst::ConstInt { ty: i32t, value: 8 }),
                    (
                        n(3),
                        Inst::CopyBlock {
                            dst: n(1),
                            src: n(0),
                            size: n(2),
                        },
                    ),
                    (
                        n(4),
                        Inst::FillBlock {
                            dst: n(0),
                            value: n(2),
                            size: n(2),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(None)),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(lower(&func).is_ok(), "cpblk/initblk lower to RV32IM");
    }

    #[test]
    fn lowers_static_field_access() {
        let i32t = MirType::I32;
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::ConstInt {
                            ty: i32t,
                            value: 42,
                        },
                    ),
                    (
                        n(1),
                        Inst::StaticStore {
                            owner: lamella_ir::StaticOwner::Own,
                            offset: 8,
                            value: n(0),
                        },
                    ),
                    (
                        n(2),
                        Inst::StaticLoad {
                            owner: lamella_ir::StaticOwner::Own,
                            offset: 8,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(2)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(lower(&func).is_ok(), "static field access lowers to RV32IM");
    }

    #[test]
    fn lowers_2d_array_access() {
        let i32t = MirType::I32;
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t, i32t, MirType::ObjectRef, i32t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (n(0), Inst::ConstInt { ty: i32t, value: 2 }),
                    (n(1), Inst::ConstInt { ty: i32t, value: 2 }),
                    (
                        n(2),
                        Inst::AllocArray2D {
                            handle: TypeHandle(3),
                            dim0: n(0),
                            dim1: n(1),
                            element_size: 4,
                            element_kind: 5,
                            element: None,
                            element_cast_class: 0,
                        },
                    ),
                    (
                        n(3),
                        Inst::ConstInt {
                            ty: i32t,
                            value: 42,
                        },
                    ),
                    (
                        n(4),
                        Inst::Array2DStore {
                            array: n(2),
                            index0: n(0),
                            index1: n(0),
                            value: n(3),
                            element_size: 4,
                        },
                    ),
                    (
                        n(5),
                        Inst::Array2DLoad {
                            array: n(2),
                            index0: n(0),
                            index1: n(0),
                            element_size: 4,
                            signed: false,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(5)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            lower_module_gc(core::slice::from_ref(&func), 0x8000_0004).is_ok(),
            "2-D array access lowers to RV32IM"
        );
    }

    #[test]
    fn lowers_func_addr_and_indirect_call() {
        let i32t = MirType::I32;
        let n = ValueId;
        let main = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t; 4],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (n(0), Inst::FuncAddr { func: 1 }),
                    (
                        n(1),
                        Inst::ConstInt {
                            ty: i32t,
                            value: 40,
                        },
                    ),
                    (n(2), Inst::ConstInt { ty: i32t, value: 2 }),
                    (
                        n(3),
                        Inst::CallIndirect {
                            target: n(0),
                            args: vec![n(1), n(2)],
                            returns_value: true,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(3)))),
            }],
        };
        let add = Function {
            params: vec![i32t, i32t],
            ret: Some(i32t),
            value_types: vec![i32t; 3],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![n(0), n(1)],
                insts: vec![(
                    n(2),
                    Inst::Binary {
                        op: BinOp::Add,
                        lhs: n(0),
                        rhs: n(1),
                    },
                )],
                terminator: Some(Terminator::Return(Some(n(2)))),
            }],
        };
        assert!(lower_module(&[main, add]).is_ok(), "ldftn/calli lowers");
    }

    #[test]
    fn lowers_delegate_invoke() {
        let i32t = MirType::I32;
        let n = ValueId;
        let main = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t, MirType::ObjectRef, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (n(0), Inst::FuncAddr { func: 1 }),
                    (
                        n(1),
                        Inst::ConstInt {
                            ty: MirType::ObjectRef,
                            value: 0x8010_0000,
                        },
                    ),
                    (
                        n(2),
                        Inst::FieldStore {
                            base: n(1),
                            offset: 4,
                            value: n(0),
                        },
                    ),
                    (
                        n(3),
                        Inst::InvokeDelegate {
                            delegate: n(1),
                            args: Vec::new(),
                            returns_value: true,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(3)))),
            }],
        };
        let add = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    n(0),
                    Inst::ConstInt {
                        ty: i32t,
                        value: 42,
                    },
                )],
                terminator: Some(Terminator::Return(Some(n(0)))),
            }],
        };
        assert!(lower_module(&[main, add]).is_ok(), "delegate invoke lowers");
    }

    #[test]
    fn call_stack_words_measures_every_call_kind_at_its_own_start_register() {
        let i32t = MirType::I32;
        let n = ValueId;
        let types = vec![i32t; 12];
        let args: Vec<ValueId> = (0..8).map(n).collect();
        let words = |inst: &Inst, profile| call_stack_words(inst, n(9), &types, profile);
        let virtual_call = Inst::CallVirtual {
            slot: 0,
            declaring_type: None,
            args: args.clone(),
            returns_value: true,
        };
        let interface_call = Inst::CallInterface {
            tag: 1,
            args: args.clone(),
            returns_value: true,
        };
        let delegate = Inst::InvokeDelegate {
            delegate: n(0),
            args: args.clone(),
            returns_value: true,
        };
        assert_eq!(
            words(&virtual_call, RiscvProfile::Rv32im),
            0,
            "a virtual call's eight words (receiver included) fill a0-a7 exactly"
        );
        assert_eq!(words(&interface_call, RiscvProfile::Rv32im), 0);
        assert_eq!(
            words(&delegate, RiscvProfile::Rv32im),
            1,
            "an instance delegate reserves a0 for `this`, so its eighth argument spills"
        );
        assert_eq!(
            words(&delegate, RiscvProfile::Rv32ec),
            3,
            "RV32E: a0 = this and a1-a5 take five, so three of the eight spill"
        );
        assert_eq!(words(&virtual_call, RiscvProfile::Rv32ec), 2);
    }

    #[test]
    fn a_function_declaring_more_params_than_argument_registers_lowers() {
        let i32t = MirType::I32;
        let n = ValueId;
        let params: Vec<ValueId> = (0..9).map(n).collect();
        let sum = Function {
            params: vec![i32t; 9],
            ret: Some(i32t),
            value_types: vec![i32t; 11],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: params.clone(),
                insts: vec![(
                    n(9),
                    Inst::Binary {
                        op: BinOp::Add,
                        lhs: n(0),
                        rhs: n(8),
                    },
                )],
                terminator: Some(Terminator::Return(Some(n(9)))),
            }],
        };
        assert!(
            lower_module(&[sum]).is_ok(),
            "a nine-parameter function lowers, reading its overflow from the caller's frame"
        );
    }

    #[test]
    fn lowers_virtual_dispatch_with_a_vtable() {
        let i32t = MirType::I32;
        let n = ValueId;
        let main = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![MirType::ObjectRef, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::Alloc {
                            handle: TypeHandle(2),
                            payload_size: 4,
                            ref_offsets: Vec::new().into_boxed_slice(),
                        },
                    ),
                    (
                        n(1),
                        Inst::CallVirtual {
                            slot: 0,
                            declaring_type: None,
                            args: vec![n(0)],
                            returns_value: true,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(1)))),
            }],
        };
        let leaf = |v: i64| Function {
            params: vec![MirType::ObjectRef],
            ret: Some(i32t),
            value_types: vec![MirType::ObjectRef, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![n(0)],
                insts: vec![(n(1), Inst::ConstInt { ty: i32t, value: v })],
                terminator: Some(Terminator::Return(Some(n(1)))),
            }],
        };
        let descriptors = vec![
            TypeMeta {
                handle: TypeHandle(1),
                type_tag: 0,
                vtable: vec![VtableEntry::Func(1)],
                itable: Vec::new(),
                base: None,
                words: None,
                pointee: None,
                reflection_kind: 0,
                exported: true,
                finalizer_slot: None,
                laid_by_owner: false,
                full_name: None,
            },
            TypeMeta {
                handle: TypeHandle(2),
                type_tag: 0,
                vtable: vec![VtableEntry::Func(2)],
                itable: Vec::new(),
                base: Some(TypeHandle(1)),
                words: None,
                pointee: None,
                reflection_kind: 0,
                exported: true,
                finalizer_slot: None,
                laid_by_owner: false,
                full_name: None,
            },
        ];
        let funcs = [main, leaf(4), leaf(2)];
        assert!(
            lower_module_gc_with_descriptors(&funcs, 0x8000_0004, &descriptors).is_ok(),
            "virtual dispatch with a vtable lowers to RV32IM"
        );
    }

    #[test]
    fn library_descriptors_are_weak_program_descriptors_global() {
        let allocates = || Function {
            params: Vec::new(),
            ret: Some(MirType::ObjectRef),
            value_types: vec![MirType::ObjectRef],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::Alloc {
                        handle: TypeHandle(7),
                        payload_size: 12,
                        ref_offsets: Vec::new().into_boxed_slice(),
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let descriptors = vec![TypeMeta {
            handle: TypeHandle(7),
            type_tag: 0,
            vtable: Vec::new(),
            itable: Vec::new(),
            base: None,
            words: None,
            pointee: None,
            reflection_kind: 0,
            exported: true,
            finalizer_slot: None,
            laid_by_owner: false,
            full_name: None,
        }];
        let name = alloc::format!("{}7", lamella_elf::TYPE_DESC_PREFIX);
        let binding_of = |object: &[u8]| {
            lamella_elf::read_object(object)
                .expect("parse the emitted object")
                .symbols
                .iter()
                .find(|s| s.name == name)
                .expect("the descriptor symbol is emitted")
                .binding
        };
        let library = lower_object_library(&[allocates()], &["m"], &[], &descriptors)
            .expect("library lowers");
        let program =
            lower_object(&[allocates()], &["m"], &[], &descriptors).expect("program lowers");
        assert_eq!(binding_of(&library), lamella_elf::Binding::Weak);
        assert_eq!(binding_of(&program), lamella_elf::Binding::Global);
    }

    #[test]
    fn lowers_interface_dispatch_with_an_itable() {
        let i32t = MirType::I32;
        let n = ValueId;
        let tag = 0x8000_1234u32;
        let main = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![MirType::ObjectRef, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::Alloc {
                            handle: TypeHandle(1),
                            payload_size: 4,
                            ref_offsets: Vec::new().into_boxed_slice(),
                        },
                    ),
                    (
                        n(1),
                        Inst::CallInterface {
                            tag,
                            args: vec![n(0)],
                            returns_value: true,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(1)))),
            }],
        };
        let area = Function {
            params: vec![MirType::ObjectRef],
            ret: Some(i32t),
            value_types: vec![MirType::ObjectRef, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![n(0)],
                insts: vec![(
                    n(1),
                    Inst::ConstInt {
                        ty: i32t,
                        value: 42,
                    },
                )],
                terminator: Some(Terminator::Return(Some(n(1)))),
            }],
        };
        let descriptors = vec![TypeMeta {
            handle: TypeHandle(1),
            type_tag: 0,
            vtable: Vec::new(),
            itable: vec![(tag, VtableEntry::Func(1))],
            base: None,
            words: None,
            pointee: None,
            reflection_kind: 0,
            exported: true,
            finalizer_slot: None,
            laid_by_owner: false,
            full_name: None,
        }];
        assert!(
            lower_module_gc_with_descriptors(&[main, area], 0x8000_0004, &descriptors).is_ok(),
            "interface dispatch with an itable lowers to RV32IM"
        );
    }

    #[test]
    fn lowers_type_identity_compare() {
        let i32t = MirType::I32;
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![MirType::ObjectRef, i32t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::Alloc {
                            handle: TypeHandle(1),
                            payload_size: 4,
                            ref_offsets: Vec::new().into_boxed_slice(),
                        },
                    ),
                    (n(1), Inst::LoadTypeDesc { object: n(0) }),
                    (
                        n(2),
                        Inst::TypeDescAddr {
                            handle: TypeHandle(2),
                        },
                    ),
                    (
                        n(3),
                        Inst::Compare {
                            op: CmpOp::Eq,
                            lhs: n(1),
                            rhs: n(2),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(3)))),
            }],
        };
        assert!(
            lower_module_gc_with_descriptors(core::slice::from_ref(&func), 0x8000_0004, &[])
                .is_ok(),
            "LoadTypeDesc/TypeDescAddr identity compare lowers to RV32IM"
        );
    }

    #[test]
    fn lowers_castclass_chain_scan_with_synthesized_ancestor() {
        let i32t = MirType::I32;
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![MirType::ObjectRef, i32t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::Alloc {
                            handle: TypeHandle(3),
                            payload_size: 4,
                            ref_offsets: Vec::new().into_boxed_slice(),
                        },
                    ),
                    (n(1), Inst::LoadTypeDesc { object: n(0) }),
                    (
                        n(2),
                        Inst::TypeDescAddr {
                            handle: TypeHandle(1),
                        },
                    ),
                    (
                        n(3),
                        Inst::CastClassScan {
                            args: vec![n(1), n(2)],
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(3)))),
            }],
        };
        let descriptors = vec![
            TypeMeta {
                handle: TypeHandle(1),
                type_tag: 0,
                vtable: Vec::new(),
                itable: Vec::new(),
                base: None,
                words: None,
                pointee: None,
                reflection_kind: 0,
                exported: true,
                finalizer_slot: None,
                laid_by_owner: false,
                full_name: None,
            },
            TypeMeta {
                handle: TypeHandle(2),
                type_tag: 0,
                vtable: Vec::new(),
                itable: Vec::new(),
                base: Some(TypeHandle(1)),
                words: None,
                pointee: None,
                reflection_kind: 0,
                exported: true,
                finalizer_slot: None,
                laid_by_owner: false,
                full_name: None,
            },
            TypeMeta {
                handle: TypeHandle(3),
                type_tag: 0,
                vtable: Vec::new(),
                itable: Vec::new(),
                base: Some(TypeHandle(2)),
                words: None,
                pointee: None,
                reflection_kind: 0,
                exported: true,
                finalizer_slot: None,
                laid_by_owner: false,
                full_name: None,
            },
        ];
        assert!(
            lower_module_gc_with_descriptors(
                core::slice::from_ref(&func),
                0x8000_0004,
                &descriptors
            )
            .is_ok(),
            "castclass base-pointer chain scan + synthesized ancestor lowers to RV32IM"
        );
    }

    #[test]
    fn lower_object_emits_a_callnative_extern_reloc() {
        let i32t = MirType::I32;
        let n = ValueId;
        let main = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::ConstInt {
                            ty: i32t,
                            value: 14,
                        },
                    ),
                    (
                        n(1),
                        Inst::CallNative {
                            symbol: 0,
                            args: vec![n(0)],
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(1)))),
            }],
        };
        let bytes =
            lower_object(&[main], &["main"], &["triple"], &[]).expect("lower_object with extern");
        let obj = lamella_elf::read_object(&bytes).expect("read the object back");
        let triple = obj
            .symbols
            .iter()
            .find(|s| s.name == "triple")
            .expect("the extern `triple` symbol is present");
        assert!(
            !triple.defined,
            "`triple` is an undefined extern the linker resolves"
        );
        assert!(
            obj.relocations.iter().any(|r| {
                r.kind == lamella_elf::riscv::R_RISCV_CALL_PLT
                    && obj.symbols.get(r.symbol as usize).map(|s| s.name.as_str()) == Some("triple")
            }),
            "an R_RISCV_CALL_PLT relocation names `triple`"
        );
    }

    /// A function with `n` I32 values -- `n * 4` bytes of frame, so it crosses the 12-bit `lw`/`sw`
    /// immediate somewhere past 512 values.
    fn wide_frame_func(n: usize) -> Function {
        let insts = (0..n)
            .map(|i| {
                (
                    ValueId(i as u32),
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value: i as i64,
                    },
                )
            })
            .collect();
        Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32; n],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts,
                terminator: Some(Terminator::Return(Some(ValueId(n as u32 - 1)))),
            }],
        }
    }

    #[test]
    fn lowers_eight_byte_two_d_and_rank_n_elements() {
        let i64t = MirType::I64;
        let i32t = MirType::I32;
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: Some(i64t),
            value_types: vec![i32t, MirType::ObjectRef, i64t, i64t, MirType::ObjectRef, i64t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (n(0), Inst::ConstInt { ty: i32t, value: 2 }),
                    (
                        n(1),
                        Inst::AllocArray2D {
                            handle: TypeHandle(0),
                            dim0: n(0),
                            dim1: n(0),
                            element_size: 8,
                            element_kind: 5,
                            element: None,
                            element_cast_class: 0,
                        },
                    ),
                    (
                        n(2),
                        Inst::ConstInt {
                            ty: i64t,
                            value: 0x1122_3344_5566_7788,
                        },
                    ),
                    (
                        n(3),
                        Inst::Array2DStore {
                            array: n(1),
                            index0: n(0),
                            index1: n(0),
                            value: n(2),
                            element_size: 8,
                        },
                    ),
                    (
                        n(5),
                        Inst::Array2DLoad {
                            array: n(1),
                            index0: n(0),
                            index1: n(0),
                            element_size: 8,
                            signed: true,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(5)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            lower_object(&[func], &["m"], &[], &[]).is_ok(),
            "an 8-byte 2D element lowers"
        );
    }

    #[test]
    fn rv32im_lowers_a_frame_past_the_load_store_immediate() {
        let func = wide_frame_func(600);
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(
            lower_object(&[func], &["wide"], &[], &[]).is_ok(),
            "a frame past the immediate lowers via the far-access path"
        );
    }

    #[test]
    fn a_large_async_step_keeps_its_argument_until_the_first_call() {
        // The last call can reuse the slot of the first call's argument.
        // The collector reads both as one root. Clearing the slot in the
        // prologue would turn the argument into null.
        let mut func = wide_frame_func(600);
        func.params = vec![MirType::ObjectRef];
        func.ret = Some(MirType::ObjectRef);
        func.value_types[0] = MirType::ObjectRef;
        func.value_types[599] = MirType::ObjectRef;
        let body = &mut func.blocks[0];
        body.params.push(ValueId(0));
        body.insts.remove(0);
        body.insts[0].1 = Inst::CallNative { symbol: 0, args: vec![ValueId(0)] };
        body.insts[598].1 = Inst::CallNative { symbol: 1, args: Vec::new() };
        let module = lower_module_to_image(
            &[func], AllocSite::None, &[], &mut vec!["first".into(), "last".into()],
            RiscvProfile::Rv32im, true, false, None, None, None, &Default::default(), None, &[0],
        ).unwrap();
        let record = module.7[0].as_ref().unwrap();
        assert_eq!(record.roots, vec![STACKMAP_KIND_OBJECT_REF << 14]);
        assert_eq!(record.frame_words, 4);
        let mut expected = Encoder::new();
        slot_store(&mut expected, Reg::A0, 0);
        slot_load(&mut expected, Reg::A0, 0);
        let save_then_read = expected.finish().unwrap().bytes;
        assert!(module.0.windows(save_then_read.len()).any(|w| w == save_then_read));
    }

    #[test]
    fn a_small_frame_stays_on_the_bare_immediate() {
        let func = wide_frame_func(8);
        let bytes = lower_object(&[func], &["narrow"], &[], &[]).expect("lowers");
        let obj = lamella_elf::read_object(&bytes).expect("read back");
        let has_sp_add = obj.text.chunks(4).any(|w| {
            w.len() == 4 && {
                let inst = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
                inst & 0x7f == 0x33 && (inst >> 12) & 7 == 0 && (inst >> 20) & 0x1f == 2
                    && (inst >> 25) == 0
            }
        });
        assert!(!has_sp_add, "a small frame emits no far-access fixup");
    }

    #[test]
    fn rv32e_keeps_the_immediate_sized_frame_cap() {
        let func = wide_frame_func(600);
        assert!(
            lower_object_profile(&[func], &["wide"], &[], &[], RiscvProfile::Rv32ec).is_err(),
            "RV32E still refuses a frame past the immediate"
        );
    }

    #[test]
    fn library_stub_report_names_the_demoted_method() {
        let good = Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value: 42,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let bad = Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: Vec::new(),
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        assert!(lamella_ir::verify(&bad).is_err(), "the fixture is malformed");
        let (bytes, report) = lower_object_library_statics_report(
            &[good, bad],
            &["good", "bad"],
            &[],
            &[],
            None,
            &[],
            &DescQualifiers::default(),
        )
        .expect("a library build TOLERATES an un-lowerable method");
        assert!(!bytes.is_empty(), "the object still builds");
        assert_eq!(
            report.len(),
            1,
            "exactly one method demoted -- the good one is not reported"
        );
        assert_eq!(report[0].0, 1, "the report names the stubbed method's index");
        assert!(matches!(report[0].1, LowerError::NotWellFormed { .. }));
    }

    #[test]
    fn a_program_build_reports_no_stubs() {
        let main = Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value: 1,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        assert!(lower_object(&[main], &["main"], &[], &[]).is_ok());
    }

    #[test]
    fn semihost_write_calls_the_console_seam() {
        let main = Function {
            params: Vec::new(),
            ret: None,
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::SemihostWrite {
                        text: b"hi\n\0".to_vec().into_boxed_slice(),
                    },
                )],
                terminator: Some(Terminator::Return(None)),
            }],
        };
        assert!(lamella_ir::verify(&main).is_ok());
        let bytes = lower_object(&[main], &["main"], &[], &[]).expect("the semihost write lowers");
        let obj = lamella_elf::read_object(&bytes).expect("read the object back");
        let seam = obj
            .symbols
            .iter()
            .find(|s| s.name == "lamella_console_write_bytes")
            .expect("the console seam symbol is present");
        assert!(
            !seam.defined,
            "the seam is an undefined extern the linker resolves against runtime-support"
        );
        assert!(
            obj.relocations.iter().any(|r| {
                r.kind == lamella_elf::riscv::R_RISCV_CALL_PLT
                    && obj.symbols.get(r.symbol as usize).map(|s| s.name.as_str())
                        == Some("lamella_console_write_bytes")
            }),
            "an R_RISCV_CALL_PLT relocation names the console seam"
        );
        let text = &obj.text;
        assert!(
            text.windows(3).any(|w| w == b"hi\n"),
            "the byte blob is laid after the code"
        );
        let li_a1_3 = 0x0030_0593u32;
        assert!(
            text.chunks(4).any(|w| w.len() == 4
                && u32::from_le_bytes([w[0], w[1], w[2], w[3]]) == li_a1_3),
            "the seam is passed length 3 (\"hi\\n\"), the NUL terminator stripped"
        );
    }

    #[test]
    fn repeated_semihost_writes_lay_one_blob_per_distinct_text() {
        let write = |t: &[u8]| Inst::SemihostWrite {
            text: t.to_vec().into_boxed_slice(),
        };
        let main = Function {
            params: Vec::new(),
            ret: None,
            value_types: vec![MirType::I32; 3],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (ValueId(0), write(b"aa\0")),
                    (ValueId(1), write(b"bb\0")),
                    (ValueId(2), write(b"aa\0")),
                ],
                terminator: Some(Terminator::Return(None)),
            }],
        };
        let bytes = lower_object(&[main], &["main"], &[], &[]).expect("lowers");
        let obj = lamella_elf::read_object(&bytes).expect("read the object back");
        let text = &obj.text;
        assert!(text.windows(2).any(|w| w == b"aa"), "the first blob is laid");
        assert!(text.windows(2).any(|w| w == b"bb"), "the second blob is laid");
        assert_eq!(
            text.windows(2).filter(|w| *w == b"aa").count(),
            1,
            "the repeated text is deduplicated to ONE blob"
        );
        let seam_relocs = obj
            .relocations
            .iter()
            .filter(|r| {
                obj.symbols.get(r.symbol as usize).map(|s| s.name.as_str())
                    == Some("lamella_console_write_bytes")
            })
            .count();
        assert_eq!(seam_relocs, 3, "all three writes call the seam");
    }

    /// The emitted OBJECT must carry the literal in THIS BUILD's storage encoding. Asserting on the
    /// shared blob builder alone would not catch what this is here for: a backend that packed UTF-16
    /// units two per word right here would accept `--features riscv32,string-utf8` and silently
    /// produce a UTF-16 image. The check has to be on the bytes the backend emits.
    #[test]
    fn the_emitted_object_carries_the_literal_in_this_builds_storage_tier() {
        let main = Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::ObjectRef, MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        ValueId(0),
                        Inst::StringLiteral {
                            utf16: vec![0x48u16, 0x69].into_boxed_slice(),
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::FieldLoad {
                            base: ValueId(0),
                            offset: 0,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        let bytes = lower_object(&[main], &["main"], &[], &[]).expect("a string literal lowers");
        let obj = lamella_elf::read_object(&bytes).expect("read the object back");
        let expected = crate::stringgen::string_blob_bytes(&[0x48, 0x69])
            .expect("\"Hi\" encodes in every tier");
        assert!(
            obj.text
                .windows(expected.len())
                .any(|w| w == expected.as_slice()),
            "the object must contain the literal blob for this tier ({expected:02x?})"
        );
    }

    /// A string LITERAL must carry the object header every consumer reads at `[obj - 4]`, and this
    /// pins the three things that make the word mean what it says -- each of which fails SILENTLY.
    ///
    /// It is a unit test rather than a QEMU run because what can go wrong here is an ADDRESS, not a
    /// control flow: the s28 rule says the addend turns on whether the descriptor has a local copy,
    /// and getting it wrong lands the word on the descriptor's VTABLE instead of its WORDS -- which
    /// reads as a plausible descriptor and is not one. So the assertions are: the relocation is
    /// ABSOLUTE (`R_RISCV_32`, not the relative `R_LAMELLA_REL_DESC` every other descriptor reference
    /// here uses -- `[obj - 4]` is read by code holding only the object pointer, with no second term
    /// to add a delta to); its addend is 0; and the descriptor it names is DEFINED IN THIS OBJECT,
    /// which is the premise that makes an addend of 0 correct rather than accidentally right.
    #[test]
    fn a_string_literal_carries_an_absolute_header_naming_the_string_descriptor() {
        let handle = 7u32;
        let descriptors = vec![TypeMeta {
            handle: TypeHandle(handle),
            type_tag: 0x5151_5151,
            vtable: Vec::new(),
            itable: Vec::new(),
            base: None,
            words: Some(alloc::vec![8, 0, 0x5151_5151, 0].into_boxed_slice()),
            pointee: None,
            reflection_kind: 0,
            exported: true,
            finalizer_slot: None,
            laid_by_owner: false,
            full_name: None,
        }];
        let qualifiers = DescQualifiers {
            string: Some(handle),
            ..DescQualifiers::default()
        };
        let main = Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: alloc::vec![MirType::ObjectRef, MirType::I32],
            entry: BlockId(0),
            blocks: alloc::vec![BasicBlock {
                params: Vec::new(),
                insts: alloc::vec![
                    (
                        ValueId(0),
                        Inst::StringLiteral {
                            utf16: alloc::vec![0x48u16, 0x69].into_boxed_slice(),
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::FieldLoad {
                            base: ValueId(0),
                            offset: 0,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        let bytes = lower_object_profile_statics_references(
            &[main],
            &["main"],
            &[],
            &descriptors,
            None,
            &[],
            &qualifiers,
            RiscvProfile::Rv32im,
        )
        .expect("a string literal lowers");
        let obj = lamella_elf::read_object(&bytes).expect("read the object back");
        let name = alloc::format!("{}{}", lamella_elf::TYPE_DESC_PREFIX, handle);
        let index = obj
            .symbols
            .iter()
            .position(|s| s.name == name)
            .expect("the literal's header names System.String's descriptor, so it must be emitted");
        assert!(
            obj.symbols[index].defined,
            "the descriptor must be DEFINED here -- an undefined one would need the owner's vtable \
             span in the addend instead of 0"
        );
        let header = obj
            .relocations
            .iter()
            .find(|r| r.symbol == index as u32 && r.kind == lamella_elf::riscv::R_RISCV_32)
            .expect("the header word carries an ABSOLUTE reference to the descriptor");
        assert_eq!(
            header.addend, 0,
            "a locally laid descriptor resolves through desc_index, which adds its own vtable span"
        );
        let blob =
            crate::stringgen::string_blob_bytes(&[0x48, 0x69]).expect("\"Hi\" encodes in every tier");
        let at = obj
            .text
            .windows(blob.len())
            .position(|w| w == blob.as_slice())
            .expect("the literal blob is in the object");
        assert_eq!(
            header.offset as usize + 4,
            at,
            "the header is the word IMMEDIATELY before the payload -- that is what `[obj - 4]` means"
        );
    }

    /// The header of the `Type` object every descriptor carries names the class `Type` objects
    /// dispatch as through a word that does NOT KEEP it (`R_LAMELLA_ABS32_IF_KEPT`), against the copy
    /// of the class laid in this object, so its addend is 0. Nothing else here names the class, so an
    /// image keeps it only beside code that makes a `Type` object, which names it itself.
    #[test]
    fn a_type_object_header_names_its_class_without_keeping_it() {
        let foo = TypeHandle(0x0200_0005);
        let class = TypeHandle(0x0200_0009);
        let meta = |handle: TypeHandle, tag: u32| TypeMeta {
            handle,
            type_tag: tag,
            vtable: Vec::new(),
            itable: Vec::new(),
            base: None,
            words: Some(alloc::vec![8, 0, tag, 0].into_boxed_slice()),
            pointee: None,
            reflection_kind: 0,
            exported: true,
            finalizer_slot: None,
            laid_by_owner: false,
            full_name: None,
        };
        let descriptors = vec![meta(foo, 0x5151_5151), meta(class, 0x6262_6262)];
        let qualifiers = DescQualifiers {
            type_object_class: Some(class.0),
            ..DescQualifiers::default()
        };
        let main = Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: alloc::vec![MirType::I32],
            entry: BlockId(0),
            blocks: alloc::vec![BasicBlock {
                params: Vec::new(),
                insts: alloc::vec![(ValueId(0), Inst::TypeDescAddr { handle: foo })],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let bytes = lower_object_profile_statics_references(
            &[main],
            &["main"],
            &[],
            &descriptors,
            None,
            &[],
            &qualifiers,
            RiscvProfile::Rv32im,
        )
        .expect("a descriptor reference lowers");
        let obj = lamella_elf::read_object(&bytes).expect("read the object back");
        let named = |handle: TypeHandle| alloc::format!("{}{}", lamella_elf::TYPE_DESC_PREFIX, handle.0);
        let class_index = obj
            .symbols
            .iter()
            .position(|s| s.name == named(class) && s.defined)
            .expect("the class is laid in this object");
        let foo_symbol = obj
            .symbols
            .iter()
            .find(|s| s.name == named(foo) && s.defined)
            .expect("foo's descriptor is laid");
        let naming: Vec<_> = obj.relocations.iter().filter(|r| r.symbol == class_index as u32).collect();
        assert!(
            naming
                .iter()
                .any(|r| r.offset >= foo_symbol.value && r.offset < foo_symbol.value + foo_symbol.size),
            "foo's Type object names the class in its header: {naming:?}"
        );
        assert!(
            naming
                .iter()
                .all(|r| r.kind == lamella_elf::riscv::R_LAMELLA_ABS32_IF_KEPT && r.addend == 0),
            "every reference to the class is a header that keeps nothing, against this copy: {naming:?}"
        );
    }

    /// A `TypeMeta` for `System.String` rich enough for the ensure-block to lay a descriptor from.
    /// `full_name: None` on purpose: a build that carries type NAMES already forces the descriptor
    /// for a different reason, so a named one would let these tests pass without the ambient word's
    /// own condition ever being the thing that fired.
    fn string_meta(handle: u32) -> TypeMeta {
        TypeMeta {
            handle: TypeHandle(handle),
            type_tag: 0x5151_5151,
            vtable: Vec::new(),
            itable: Vec::new(),
            base: None,
            words: Some(alloc::vec![8, 0, 0x5151_5151, 0].into_boxed_slice()),
            pointee: None,
            reflection_kind: 0,
            exported: true,
            finalizer_slot: None,
            laid_by_owner: false,
            full_name: None,
        }
    }

    /// A body whose only content is a call to `seam` -- the shape a corlib `[RuntimeProvided]` string
    /// helper reaches the backend as, once `rewrite_pinvoke` has turned the import into an extern.
    fn seam_caller(seam: &str) -> Function {
        Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: alloc::vec![MirType::I32, MirType::I32],
            entry: BlockId(0),
            blocks: alloc::vec![BasicBlock {
                params: Vec::new(),
                insts: alloc::vec![
                    (
                        ValueId(0),
                        Inst::ConstInt {
                            ty: MirType::I32,
                            value: 0x41,
                        },
                    ),
                    (
                        ValueId(1),
                        Inst::PInvoke {
                            import: seam.into(),
                            args: alloc::vec![ValueId(0)],
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        }
    }

    /// THE AMBIENT `System.String` DESCRIPTOR WORD, and the assertion that earns its place is not
    /// "the symbol exists" -- a word hard-coded to 0 would pass that, and a zero word makes every
    /// string seam return null instead of the string it was asked for. What is asserted is that the
    /// word RELOCATES to `System.String`'s descriptor.
    ///
    /// The program deliberately holds NO string literal and NO type names, which is the case where
    /// nothing else lays a descriptor: an ensure-block that fired only for `abs_desc_relocs`
    /// (literals) or for name headers would leave the word naming an undefined symbol with a 0
    /// addend. That lands the reference on a descriptor's VTABLE rather than its WORDS -- a plausible
    /// descriptor that is not one. The addend and the local definition are asserted for that reason,
    /// not for tidiness.
    #[test]
    fn a_program_lays_the_ambient_string_descriptor_word_over_system_strings_descriptor() {
        let handle = 7u32;
        let qualifiers = DescQualifiers {
            string: Some(handle),
            ..DescQualifiers::default()
        };
        let bytes = lower_object_profile_statics_references(
            &[seam_caller("lamella_char_to_string")],
            &["main"],
            &[],
            &[string_meta(handle)],
            None,
            &[],
            &qualifiers,
            RiscvProfile::Rv32im,
        )
        .expect("a program reaching a string seam with a nameable System.String builds");
        let obj = lamella_elf::read_object(&bytes).expect("read the object back");
        let word = obj
            .symbols
            .iter()
            .find(|s| s.name == crate::resolver::STRING_TYPEDESC_SYMBOL)
            .expect("a PROGRAM object defines the ambient descriptor word")
            .clone();
        assert!(word.defined, "the program is where the word is DEFINED");
        assert_eq!(word.size, 4, "one word");
        let desc_name = alloc::format!("{}{}", lamella_elf::TYPE_DESC_PREFIX, handle);
        let desc = obj
            .symbols
            .iter()
            .position(|s| s.name == desc_name)
            .expect("the ambient word names System.String's descriptor, so it must be emitted");
        assert!(
            obj.symbols[desc].defined,
            "the descriptor must be DEFINED here -- an undefined one would need the owner's vtable \
             span in the addend instead of 0"
        );
        let reloc = obj
            .relocations
            .iter()
            .find(|r| r.offset == word.value)
            .expect(
                "the ambient word must RELOCATE -- a bare 0 there makes every string seam return null",
            );
        assert_eq!(
            reloc.symbol, desc as u32,
            "the word names System.String's descriptor and nothing else"
        );
        assert_eq!(
            reloc.kind,
            lamella_elf::riscv::R_RISCV_32,
            "ABSOLUTE: the archive reads the word with a plain `lw`, with no site address to add a \
             delta back to"
        );
        assert_eq!(
            reloc.addend, 0,
            "a locally laid descriptor resolves through desc_index, which adds its own vtable span"
        );
    }

    /// A LIBRARY object defines NO ambient word. Every object in a link would otherwise define the
    /// symbol and the link would fail `DuplicateSymbol`; a library's strings are described by the
    /// program's word, which is the only one there is.
    #[test]
    fn a_library_object_defines_no_ambient_string_descriptor_word() {
        let handle = 7u32;
        let qualifiers = DescQualifiers {
            string: Some(handle),
            ..DescQualifiers::default()
        };
        let bytes = lower_object_library_statics(
            &[seam_caller("lamella_char_to_string")],
            &["helper"],
            &[],
            &[string_meta(handle)],
            None,
            &[],
            &qualifiers,
        )
        .expect("a library reaching a string seam builds");
        let obj = lamella_elf::read_object(&bytes).expect("read the object back");
        assert!(
            !obj.symbols
                .iter()
                .any(|s| s.name == crate::resolver::STRING_TYPEDESC_SYMBOL && s.defined),
            "only the PROGRAM object defines the word -- two definitions is a link failure"
        );
    }

    /// AN IMAGE REACHING A STRING SEAM WITH NO NAMEABLE `System.String` IS REFUSED ON THE HOST,
    /// because the device cannot report it: the archive is `panic = "abort"` with a `loop {}` handler,
    /// so a guard there either compiles out or turns one hang into another.
    ///
    /// The CONTROLS are the point of the second half. A guard that refused every seam-calling build
    /// would pass the refusal assertion alone, and that is the failure mode worth catching -- the
    /// same shape as a lookup that answers null to everything passing a test that only asks for hits.
    #[test]
    fn a_program_reaching_a_string_seam_without_system_string_is_refused() {
        let handle = 7u32;
        let refused = lower_object_profile_statics_references(
            &[seam_caller("lamella_double_to_string")],
            &["main"],
            &[],
            &[string_meta(handle)],
            None,
            &[],
            &DescQualifiers::default(),
            RiscvProfile::Rv32im,
        );
        match refused {
            Err(LowerError::StringSeamWithoutDescriptor { seam }) => assert_eq!(
                seam, "lamella_double_to_string",
                "the refusal names the seam that forced the descriptor, not a condition"
            ),
            other => panic!(
                "an image reaching a string seam with no `System.String` must be REFUSED on the \
                 host -- the device cannot report it: {other:?}"
            ),
        }
        lower_object_profile_statics_references(
            &[seam_caller("lamella_console_newline")],
            &["main"],
            &[],
            &[string_meta(handle)],
            None,
            &[],
            &DescQualifiers::default(),
            RiscvProfile::Rv32im,
        )
        .expect("a seam that allocates no string needs no descriptor");
        lower_object(
            &[seam_caller("lamella_double_to_string")],
            &["main"],
            &[],
            &[],
        )
        .expect("a bare object lowering has no type world and is not guarded");
    }

    #[test]
    fn semihost_write_saves_the_return_address() {
        let main = Function {
            params: Vec::new(),
            ret: None,
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::SemihostWrite {
                        text: b"x\0".to_vec().into_boxed_slice(),
                    },
                )],
                terminator: Some(Terminator::Return(None)),
            }],
        };
        let bytes = lower_object(&[main], &["main"], &[], &[]).expect("lowers");
        let obj = lamella_elf::read_object(&bytes).expect("read the object back");
        let text = &obj.text;
        let saves_ra = text.chunks(4).any(|w| {
            w.len() == 4 && {
                let inst = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
                inst & 0x7f == 0x23 && (inst >> 12) & 7 == 2 && (inst >> 20) & 0x1f == 1
            }
        });
        assert!(saves_ra, "the frame saves `ra` for the console-seam call");
    }

    #[test]
    fn lowers_virtual_func_addr() {
        let i32t = MirType::I32;
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![MirType::ObjectRef, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::ConstInt {
                            ty: MirType::ObjectRef,
                            value: 0x8010_0000,
                        },
                    ),
                    (
                        n(1),
                        Inst::VirtualFuncAddr {
                            object: n(0),
                            slot: 0,
                            declaring_type: None,
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(1)))),
            }],
        };
        assert!(lower(&func).is_ok(), "ldvirtftn lowers to RV32IM");
    }

    #[test]
    fn lowers_int64_arithmetic() {
        let i64t = MirType::I64;
        let i32t = MirType::I32;
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i64t, i32t, i64t, i64t, i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (
                        n(0),
                        Inst::ConstInt {
                            ty: i64t,
                            value: 0x1_0000_0029,
                        },
                    ),
                    (n(1), Inst::ConstInt { ty: i32t, value: 1 }),
                    (
                        n(2),
                        Inst::Widen {
                            value: n(1),
                            signed: true,
                        },
                    ),
                    (
                        n(3),
                        Inst::Binary {
                            op: BinOp::Add,
                            lhs: n(0),
                            rhs: n(2),
                        },
                    ),
                    (
                        n(4),
                        Inst::Compare {
                            op: CmpOp::SignedLt,
                            lhs: n(0),
                            rhs: n(3),
                        },
                    ),
                    (n(5), Inst::Truncate { value: n(3) }),
                ],
                terminator: Some(Terminator::Return(Some(n(5)))),
            }],
        };
        assert!(lamella_ir::verify(&func).is_ok());
        assert!(lower(&func).is_ok(), "int64 arithmetic lowers to RV32IM");
    }

    #[test]
    fn the_flat_path_rejects_int64_divide() {
        let i64t = MirType::I64;
        let n = ValueId;
        let func = Function {
            params: Vec::new(),
            ret: Some(i64t),
            value_types: vec![i64t, i64t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (n(0), Inst::ConstInt { ty: i64t, value: 3 }),
                    (
                        n(1),
                        Inst::Binary {
                            op: BinOp::DivSigned,
                            lhs: n(0),
                            rhs: n(0),
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(n(1)))),
            }],
        };
        assert_eq!(lower(&func), Err(LowerError::Unsupported));
    }

    #[test]
    fn the_object_path_emits_dwarf_without_moving_a_byte_of_code() {
        let body = |v: i64| Function {
            params: Vec::new(),
            ret: Some(MirType::I32),
            value_types: vec![MirType::I32],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![(
                    ValueId(0),
                    Inst::ConstInt {
                        ty: MirType::I32,
                        value: v,
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(0)))),
            }],
        };
        let funcs = [body(1), body(2)];
        let names = ["first", "second"];
        let maps = [
            crate::cil::CilSourceMap { rows: vec![vec![7]], local_changes: vec![Vec::new()], arg_values: Vec::new(), zero_until_stored: Vec::new() },
            crate::cil::CilSourceMap { rows: vec![vec![7]], local_changes: vec![Vec::new()], arg_values: Vec::new(), zero_until_stored: Vec::new() },
        ];
        let points = [(7u32, 11u32, 5u32)];
        let sources = [
            crate::debugmap::MethodSource { name: "T.first", file: "t.cs", points: &points, locals: &[], params: &[] },
            crate::debugmap::MethodSource { name: "T.second", file: "t.cs", points: &points, locals: &[], params: &[] },
        ];
        let debug = crate::debugmap::ObjectDebug {
            source_maps: &maps,
            methods: &sources,
            unit_name: "t.cs",
            producer: "test",
        };
        let (with_debug, lines) = lower_object_profile_statics_debug(
            &funcs,
            &names,
            &[],
            &[],
            None,
            RiscvProfile::Rv32im,
            &debug,
        )
        .expect("the debug object path lowers");
        let plain =
            lower_object_profile_statics(&funcs, &names, &[], &[], None, RiscvProfile::Rv32im)
                .expect("the plain object path lowers");

        let with_obj = lamella_elf::read_object(&with_debug).unwrap();
        let plain_obj = lamella_elf::read_object(&plain).unwrap();
        assert_eq!(with_obj.text, plain_obj.text, "debug info must not move a byte of code");
        assert!(plain_obj.sections.is_empty(), "the plain build carries no debug sections");
        let emitted: Vec<&str> = with_obj.sections.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            emitted,
            [".debug_line", ".debug_info", ".debug_abbrev", ".debug_frame", ".debug_loclists"],
            "the Arm object's five sections, in its order"
        );
        assert!(
            with_obj
                .sections
                .iter()
                .any(|s| s.name == ".debug_loclists" && s.data.is_empty()),
            "RISC-V describes no homes, so its location-list section must be empty"
        );
        let info = with_obj
            .sections
            .iter()
            .find(|s| s.name == ".debug_info")
            .expect("no .debug_info");
        let blocks = |block: [u8; 2]| info.data.windows(2).filter(|w| *w == block).count();
        assert_eq!(blocks([1, 0x52]), 2, "one DW_OP_reg2 frame base per function");
        assert_eq!(blocks([1, 0x5d]), 0, "no frame base names a3");

        assert_eq!(lines.len(), 2);
        for (index, name) in names.iter().enumerate() {
            let (offset, rows) = &lines[index];
            assert!(!rows.is_empty(), "{name} has no rows");
            let sym = with_obj
                .symbols
                .iter()
                .find(|s| s.name == *name)
                .unwrap_or_else(|| panic!("no {name} symbol"));
            assert_eq!(*offset, sym.value, "{name}'s rows sit where its symbol says");
        }
        assert_ne!(lines[0].0, lines[1].0, "the two functions sit at different offsets");

        let line_section = with_obj
            .sections
            .iter()
            .find(|s| s.name == ".debug_line")
            .expect("no .debug_line");
        assert_eq!(line_section.relocations.len(), 2, "one set_address per function");
        assert!(
            line_section
                .relocations
                .iter()
                .all(|r| r.kind == lamella_elf::riscv::R_RISCV_32),
            "a carried-section relocation must be R_RISCV_32 on this target"
        );
        let frame_section = with_obj
            .sections
            .iter()
            .find(|s| s.name == ".debug_frame")
            .expect("no .debug_frame");
        let targets: Vec<(&str, u32, i32)> = frame_section
            .relocations
            .iter()
            .map(|r| (with_obj.symbols[r.symbol as usize].name.as_str(), r.kind, r.addend))
            .collect();
        assert_eq!(
            targets,
            [
                ("first", lamella_elf::riscv::R_RISCV_32, 0),
                ("second", lamella_elf::riscv::R_RISCV_32, 0)
            ],
            "one frame description per function, at its entry"
        );
    }

    /// An interface type test lowers on the spilled path, and its own presence is what sends a function
    /// there: a `LoadTypeDesc` beside it is how a function built from CIL arrives, and nothing requires one.
    #[test]
    fn an_interface_type_test_alone_takes_the_spilled_path() {
        let i32t = MirType::I32;
        for (params, inst) in [
            (
                2,
                Inst::InterfaceHasArrayElementTag {
                    descriptor: ValueId(0),
                    array_descriptor: ValueId(1),
                },
            ),
            (
                1,
                Inst::InterfaceHasTag {
                    descriptor: ValueId(0),
                    tag: 0x8000_0001,
                },
            ),
        ] {
            let result = ValueId(params);
            let func = Function {
                params: vec![i32t; params as usize],
                ret: Some(i32t),
                value_types: vec![i32t; params as usize + 1],
                entry: BlockId(0),
                blocks: vec![BasicBlock {
                    params: (0..params).map(ValueId).collect(),
                    insts: vec![(result, inst)],
                    terminator: Some(Terminator::Return(Some(result))),
                }],
            };
            let code = lower_module(&[func]).expect("the test lowers with no descriptor load beside it");
            assert!(
                !code.chunks_exact(4).any(|word| word == [0x73, 0x00, 0x10, 0x00]),
                "a type test has an answer for an array of any rank, and does not stop the machine"
            );
        }
    }


    /// One function for each frame shape the two RISC-V lowerings emit:
    /// - `frameless`: no value and no call, so no frame;
    /// - `leaf`: two values, in s0 and s1, and no call, so a frame of those two with `ra` never stored;
    /// - `caller`: the register path with a call and two returns, so `ra` at sp+0 with the
    ///   s-registers above it, and the frame freed before each `ret`;
    /// - `spilled`: an int64 sends it down the spilled path, with a call, so `ra` above the value slots;
    /// - `large`: more than 2,047 bytes of slots, so `li t5` and `sub sp` reserve the frame and `ra`
    ///   is stored through t5;
    /// - `far_branch`: its first branch jumps over more than 4 KiB of code, past a conditional
    ///   branch's reach, so the encoder relaxes it and everything after it moves.
    ///
    /// The calls go to `leaf`.
    fn frame_shapes() -> Vec<Function> {
        let i32t = MirType::I32;
        let frameless = Function {
            params: Vec::new(),
            ret: None,
            value_types: Vec::new(),
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: Vec::new(),
                terminator: Some(Terminator::Return(None)),
            }],
        };
        let leaf = Function {
            params: vec![i32t],
            ret: Some(i32t),
            value_types: vec![i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![(
                    ValueId(1),
                    Inst::Binary {
                        op: BinOp::Add,
                        lhs: ValueId(0),
                        rhs: ValueId(0),
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        let caller = Function {
            params: vec![i32t],
            ret: Some(i32t),
            value_types: vec![i32t; 5],
            entry: BlockId(0),
            blocks: vec![
                BasicBlock {
                    params: vec![ValueId(0)],
                    insts: vec![
                        (ValueId(1), Inst::ConstInt { ty: i32t, value: 0 }),
                        (
                            ValueId(2),
                            Inst::Compare {
                                op: CmpOp::SignedLt,
                                lhs: ValueId(0),
                                rhs: ValueId(1),
                            },
                        ),
                    ],
                    terminator: Some(Terminator::Branch {
                        cond: ValueId(2),
                        if_true: BlockId(1),
                        true_args: Vec::new(),
                        if_false: BlockId(2),
                        false_args: Vec::new(),
                    }),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![(
                        ValueId(3),
                        Inst::Call {
                            callee: 1,
                            args: vec![ValueId(0)],
                        },
                    )],
                    terminator: Some(Terminator::Return(Some(ValueId(3)))),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: vec![(
                        ValueId(4),
                        Inst::Binary {
                            op: BinOp::Add,
                            lhs: ValueId(0),
                            rhs: ValueId(0),
                        },
                    )],
                    terminator: Some(Terminator::Return(Some(ValueId(4)))),
                },
            ],
        };
        let spilled = Function {
            params: vec![i32t],
            ret: Some(i32t),
            value_types: vec![i32t, MirType::I64, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![
                    (
                        ValueId(1),
                        Inst::ConstInt {
                            ty: MirType::I64,
                            value: 7,
                        },
                    ),
                    (
                        ValueId(2),
                        Inst::Call {
                            callee: 1,
                            args: vec![ValueId(0)],
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(2)))),
            }],
        };
        const LARGE_VALUES: u32 = 560;
        let mut insts: Vec<(ValueId, Inst)> = (0..LARGE_VALUES)
            .map(|v| {
                (
                    ValueId(v),
                    Inst::ConstInt {
                        ty: i32t,
                        value: i64::from(v),
                    },
                )
            })
            .collect();
        insts.push((
            ValueId(LARGE_VALUES),
            Inst::Call {
                callee: 1,
                args: vec![ValueId(0)],
            },
        ));
        let large = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t; LARGE_VALUES as usize + 1],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts,
                terminator: Some(Terminator::Return(Some(ValueId(LARGE_VALUES)))),
            }],
        };
        const FAR_VALUES: u32 = 1100;
        let mut far_insts: Vec<(ValueId, Inst)> = (0..FAR_VALUES)
            .map(|v| {
                (
                    ValueId(3 + v),
                    Inst::ConstInt {
                        ty: i32t,
                        value: i64::from(v),
                    },
                )
            })
            .collect();
        far_insts.push((
            ValueId(3 + FAR_VALUES),
            Inst::Call {
                callee: 1,
                args: vec![ValueId(0)],
            },
        ));
        let far_branch = Function {
            params: vec![i32t],
            ret: Some(i32t),
            value_types: vec![i32t; 3 + FAR_VALUES as usize + 1],
            entry: BlockId(0),
            blocks: vec![
                BasicBlock {
                    params: vec![ValueId(0)],
                    insts: vec![
                        (ValueId(1), Inst::ConstInt { ty: i32t, value: 0 }),
                        (
                            ValueId(2),
                            Inst::Compare {
                                op: CmpOp::SignedLt,
                                lhs: ValueId(0),
                                rhs: ValueId(1),
                            },
                        ),
                    ],
                    terminator: Some(Terminator::Branch {
                        cond: ValueId(2),
                        if_true: BlockId(2),
                        true_args: Vec::new(),
                        if_false: BlockId(1),
                        false_args: Vec::new(),
                    }),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: far_insts,
                    terminator: Some(Terminator::Return(Some(ValueId(3 + FAR_VALUES)))),
                },
                BasicBlock {
                    params: Vec::new(),
                    insts: Vec::new(),
                    terminator: Some(Terminator::Return(Some(ValueId(0)))),
                },
            ],
        };
        vec![frameless, leaf, caller, spilled, large, far_branch]
    }

    /// The names [`frame_shapes`]'s functions are lowered under, in order.
    const FRAME_SHAPES: [&str; 6] = ["frameless", "leaf", "caller", "spilled", "large", "far_branch"];

    /// Lowers `funcs` as one object with debug information, giving source rows to the function at
    /// `described` alone, so that the object carries DWARF, and reads the object back.
    fn object_with_frames(funcs: &[Function], names: &[&str], described: usize) -> lamella_elf::Object {
        let maps: Vec<crate::cil::CilSourceMap> = funcs
            .iter()
            .enumerate()
            .map(|(index, func)| crate::cil::CilSourceMap {
                rows: if index == described {
                    func.blocks.iter().map(|b| vec![7; b.insts.len() + 1]).collect()
                } else {
                    Vec::new()
                },
                local_changes: func.blocks.iter().map(|_| Vec::new()).collect(),
                arg_values: Vec::new(),
                zero_until_stored: Vec::new(),
            })
            .collect();
        let points = [(7u32, 11u32, 5u32)];
        let sources: Vec<crate::debugmap::MethodSource> = names
            .iter()
            .map(|&name| crate::debugmap::MethodSource {
                name,
                file: "t.cs",
                points: &points,
                locals: &[],
                params: &[],
            })
            .collect();
        let debug = crate::debugmap::ObjectDebug {
            source_maps: &maps,
            methods: &sources,
            unit_name: "t.cs",
            producer: "test",
        };
        let (bytes, _) = lower_object_profile_statics_debug(
            funcs,
            names,
            &[],
            &[],
            None,
            RiscvProfile::Rv32im,
            &debug,
        )
        .expect("the functions lower with debug information");
        lamella_elf::read_object(&bytes).expect("the object reads back")
    }

    /// The object's `.debug_frame` with its relocations applied as a link that places the object's
    /// code at `base` applies them: each frame description's address becomes its function's.
    fn linked_frames(obj: &lamella_elf::Object, base: u32) -> Vec<u8> {
        let section = obj
            .sections
            .iter()
            .find(|s| s.name == ".debug_frame")
            .expect("the object carries .debug_frame");
        let mut data = section.data.clone();
        for reloc in &section.relocations {
            assert_eq!(reloc.kind, lamella_elf::riscv::R_RISCV_32, "a carried-section relocation is R_RISCV_32");
            let value = base
                .wrapping_add(obj.symbols[reloc.symbol as usize].value)
                .wrapping_add_signed(reloc.addend);
            data[reloc.offset as usize..reloc.offset as usize + 4].copy_from_slice(&value.to_le_bytes());
        }
        data
    }

    /// `(offset, size)` of the function symbol `name` in `obj`.
    fn function_symbol(obj: &lamella_elf::Object, name: &str) -> (u32, u32) {
        let symbol = obj
            .symbols
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no symbol {name}"));
        (symbol.value, symbol.size)
    }

    /// `ra`, `s0`, `s1` and `s2` to `s11` (x1, x8, x9, x18 to x27): the registers the RISC-V calling
    /// convention has a function hand back as it found them, besides `sp`.
    const PRESERVED: [u8; 13] = [1, 8, 9, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27];

    /// What a straight-line reading of one function's RV32 code finds before one of its instructions.
    ///
    /// The frames the two lowerings build move `sp` only in the prologue and just before each
    /// `ret`, so every instruction between holds the prologue's frame, and the code after a `ret`
    /// belongs to another path, which starts from that frame again. So the reading follows the code
    /// in order rather than along its branches, and models only what a frame is made of: `addi`,
    /// `lui`, `add` and `sub` building a constant or a stack address in any register, or moving `sp`
    /// by one; `sw` and `lw` of a preserved register at a stack address; a call; and `ret`. A far
    /// slot is reached through an address built in a register first (t5 for a store, the destination
    /// itself for a load), so every register's constant or stack address is followed. Any other
    /// write to `sp` fails the reading.
    #[derive(Clone, Debug, Default, PartialEq)]
    struct FrameReading {
        /// Bytes from `sp` up to the caller's `sp`.
        cfa: i64,
        /// Each preserved register stored while it still held the caller's value, with its slot's
        /// distance from the caller's `sp`.
        saved: Vec<(u8, i64)>,
        /// The preserved registers whose register no longer holds the caller's value.
        written: Vec<u8>,
        /// Where `ra` returns to, as an offset in the function, while it holds the return address of
        /// the function's own last call.
        ra_returns_to: Option<u32>,
    }

    impl FrameReading {
        fn slot(&self, register: u8) -> Option<i64> {
            self.saved.iter().find(|&&(saved, _)| saved == register).map(|&(_, slot)| slot)
        }

        fn write(&mut self, register: u8) {
            if !self.written.contains(&register) {
                self.written.push(register);
            }
            if register == 1 {
                self.ra_returns_to = None;
            }
        }
    }

    /// Reads `code`, one function's instructions: one [`FrameReading`] per instruction, as things
    /// stand before that instruction runs.
    fn read_frames(code: &[u8]) -> Vec<FrameReading> {
        #[derive(Clone, Copy, PartialEq)]
        enum Known {
            Constant(i64),
            Stack(i64),
        }
        let mut readings = Vec::new();
        let mut now = FrameReading::default();
        let mut known: [Option<Known>; 32] = [None; 32];
        let mut deepest = 0i64;
        let mut every_save: Vec<(u8, i64)> = Vec::new();
        for (index, bytes) in code.chunks_exact(4).enumerate() {
            readings.push(now.clone());
            let at = 4 * index as u32;
            let word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let opcode = word & 0x7f;
            let rd = ((word >> 7) & 0x1f) as u8;
            let funct3 = (word >> 12) & 7;
            let rs1 = ((word >> 15) & 0x1f) as u8;
            let rs2 = ((word >> 20) & 0x1f) as u8;
            let funct7 = word >> 25;
            let i_imm = i64::from((word as i32) >> 20);
            let s_imm = i64::from((((word as i32) >> 25) << 5) | ((word >> 7) & 0x1f) as i32);
            let value = |register: u8, cfa: i64| match register {
                0 => Some(Known::Constant(0)),
                2 => Some(Known::Stack(-cfa)),
                other => known[usize::from(other)],
            };
            let slot_of = |base: u8, imm: i64, cfa: i64| match value(base, cfa) {
                Some(Known::Stack(k)) => Some(k + imm),
                _ => None,
            };
            let writes_rd = matches!(opcode, 0x03 | 0x13 | 0x17 | 0x33 | 0x37 | 0x67 | 0x6f);
            let mut result: Option<Known> = None;
            match (opcode, funct3) {
                (0x13, 0) if rd == 2 => {
                    assert_eq!(rs1, 2, "+{at:#x}: sp set from another register");
                    now.cfa -= i_imm;
                }
                (0x33, 0) if rd == 2 => {
                    let (2, Some(Known::Constant(k))) = (rs1, value(rs2, now.cfa)) else {
                        panic!("+{at:#x}: sp moved by something other than a constant")
                    };
                    match funct7 {
                        0 => now.cfa -= k,
                        0x20 => now.cfa += k,
                        _ => panic!("+{at:#x}: {word:#010x} writes sp"),
                    }
                }
                (0x13, 0) => {
                    result = match value(rs1, now.cfa) {
                        Some(Known::Constant(k)) => Some(Known::Constant(k + i_imm)),
                        Some(Known::Stack(k)) => Some(Known::Stack(k + i_imm)),
                        None => None,
                    };
                }
                (0x37, _) => result = Some(Known::Constant(i64::from((word & 0xffff_f000) as i32))),
                (0x33, 0) if funct7 == 0 => {
                    result = match (value(rs1, now.cfa), value(rs2, now.cfa)) {
                        (Some(Known::Constant(a)), Some(Known::Constant(b))) => Some(Known::Constant(a + b)),
                        (Some(Known::Constant(a)), Some(Known::Stack(b)))
                        | (Some(Known::Stack(b)), Some(Known::Constant(a))) => Some(Known::Stack(a + b)),
                        _ => None,
                    };
                }
                (0x23, 2) => {
                    if let Some(slot) = slot_of(rs1, s_imm, now.cfa) {
                        if PRESERVED.contains(&rs2) && !now.written.contains(&rs2) && now.slot(rs2).is_none() {
                            now.saved.push((rs2, slot));
                            every_save.push((rs2, slot));
                        }
                    }
                }
                (0x03, 2) if PRESERVED.contains(&rd) => {
                    let slot = slot_of(rs1, i_imm, now.cfa);
                    if slot.is_some() && slot == now.slot(rd) {
                        now.written.retain(|&r| r != rd);
                        if rd == 1 {
                            now.ra_returns_to = None;
                        }
                    } else {
                        now.write(rd);
                    }
                }
                (0x67, 0) if rd == 0 && rs1 == 1 && i_imm == 0 => {
                    now = FrameReading {
                        cfa: deepest,
                        saved: every_save.clone(),
                        written: every_save.iter().map(|&(r, _)| r).collect(),
                        ra_returns_to: None,
                    };
                    known = [None; 32];
                }
                (0x67, 0) | (0x6f, _) if rd == 1 => {
                    now.write(1);
                    now.ra_returns_to = Some(at + 4);
                }
                _ => assert!(!(writes_rd && rd == 2), "+{at:#x}: {word:#010x} writes sp"),
            }
            if writes_rd && rd != 0 && rd != 2 {
                known[usize::from(rd)] = result;
                let reloaded = opcode == 0x03 && !now.written.contains(&rd);
                let called = rd == 1 && now.ra_returns_to == Some(at + 4);
                if PRESERVED.contains(&rd) && !reloaded && !called {
                    now.write(rd);
                }
            }
            deepest = deepest.max(now.cfa);
        }
        readings
    }

    /// Asserts that `row` says what `reading` found: the caller's `sp` where the code has left it, and
    /// each preserved register's caller value somewhere that holds it -- in its register only while
    /// the code has not written it, and in a slot only once the code has stored it there and while the
    /// slot is still inside the frame.
    fn assert_row_agrees(row: &lamella_dwarf::UnwindRow<'_>, reading: &FrameReading, at: &str) {
        assert_eq!(
            row.cfa,
            lamella_dwarf::CfaRule::RegisterOffset {
                register: 2,
                offset: reading.cfa
            },
            "{at}: the caller's sp"
        );
        assert!(row.truncated_at.is_none(), "{at}: a row read in part");
        assert!(row.describes_a_possible_frame(2), "{at}: an impossible row {row:?}");
        for register in PRESERVED {
            match row.register(u64::from(register)) {
                lamella_dwarf::RegisterRule::Undefined | lamella_dwarf::RegisterRule::SameValue => assert!(
                    !reading.written.contains(&register),
                    "{at}: x{register} is read from its register, which the code has written by then"
                ),
                lamella_dwarf::RegisterRule::Offset(slot) => {
                    assert_eq!(Some(slot), reading.slot(register), "{at}: x{register}'s slot");
                    assert!(slot + reading.cfa >= 0, "{at}: x{register}'s slot is below sp");
                }
                other => panic!("{at}: x{register} has the rule {other:?}"),
            }
        }
    }

    #[test]
    fn every_instruction_of_every_risc_v_frame_shape_is_described_by_the_frame_its_code_has_built() {
        let funcs = frame_shapes();
        let obj = object_with_frames(&funcs, &FRAME_SHAPES, 2);
        let base = 0x8000_0000u32;
        let frames = linked_frames(&obj, base);
        let sections = lamella_dwarf::Sections {
            debug_frame: &frames,
            ..lamella_dwarf::Sections::default()
        };
        let table = lamella_dwarf::FrameTable::parse(&sections).expect("the section parses");
        assert_eq!(table.len(), FRAME_SHAPES.len(), "a description for every function");
        let mut shapes = Vec::new();
        for name in FRAME_SHAPES {
            let (start, size) = function_symbol(&obj, name);
            let readings = read_frames(&obj.text[start as usize..(start + size) as usize]);
            for (index, reading) in readings.iter().enumerate() {
                let address = u64::from(base + start) + 4 * index as u64;
                let at = alloc::format!("{name}+{:#x}", 4 * index);
                let row = table
                    .unwind(address)
                    .expect("no error")
                    .unwrap_or_else(|| panic!("{at}: no row"));
                assert_eq!(row.function, (u64::from(base + start), u64::from(base + start + size)), "{at}");
                assert_row_agrees(&row, reading, &at);
            }
            let deepest = readings.iter().map(|r| r.cfa).max().unwrap_or(0);
            let ra = readings.last().and_then(|r| r.slot(1));
            let words: Vec<u32> = obj.text[start as usize..(start + size) as usize]
                .chunks_exact(4)
                .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                .collect();
            let rets = words.iter().filter(|&&w| w == 0x0000_8067).count();
            let relaxed = words
                .windows(2)
                .any(|pair| pair[0] & 0x7f == 0x63 && pair[0] >> 25 == 0 && (pair[0] >> 7) & 0x1f == 8 && pair[1] & 0xfff == 0x06f);
            shapes.push((name, deepest, ra, rets, relaxed));
        }
        let [frameless, leaf, caller, spilled, large, far_branch] = shapes[..] else { unreachable!() };
        assert_eq!((frameless.1, frameless.2), (0, None), "frameless: no frame");
        assert!(leaf.1 > 0 && leaf.2.is_none(), "leaf: a frame, and ra never stored: {leaf:?}");
        assert_eq!(caller.2, Some(-caller.1), "caller: ra at sp+0: {caller:?}");
        assert_eq!(caller.3, 2, "caller: two returns");
        assert!(spilled.2.is_some_and(|slot| slot > -spilled.1), "spilled: ra above the slots: {spilled:?}");
        assert!(large.1 > 2047, "large: a frame past one addi: {large:?}");
        assert!(large.2.is_some_and(|slot| slot + large.1 > 2047), "large: ra stored through t5: {large:?}");
        assert!(far_branch.4 && far_branch.3 == 2, "far_branch: a relaxed branch and two returns: {far_branch:?}");
        assert!(shapes.iter().filter(|shape| shape.0 != "far_branch").all(|shape| !shape.4), "only far_branch relaxes");
    }

    /// A three-deep call: `main` calls `outer`, which calls the leaf `inner`. `main` keeps its values
    /// in registers, `outer` holds an int64 and so spills, and `inner` keeps two values in s0 and s1.
    fn walk_program() -> Vec<Function> {
        let i32t = MirType::I32;
        let main = Function {
            params: Vec::new(),
            ret: Some(i32t),
            value_types: vec![i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: Vec::new(),
                insts: vec![
                    (ValueId(0), Inst::ConstInt { ty: i32t, value: 5 }),
                    (
                        ValueId(1),
                        Inst::Call {
                            callee: 1,
                            args: vec![ValueId(0)],
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        let outer = Function {
            params: vec![i32t],
            ret: Some(i32t),
            value_types: vec![i32t, MirType::I64, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![
                    (
                        ValueId(1),
                        Inst::ConstInt {
                            ty: MirType::I64,
                            value: 7,
                        },
                    ),
                    (
                        ValueId(2),
                        Inst::Call {
                            callee: 2,
                            args: vec![ValueId(0)],
                        },
                    ),
                ],
                terminator: Some(Terminator::Return(Some(ValueId(2)))),
            }],
        };
        let inner = Function {
            params: vec![i32t],
            ret: Some(i32t),
            value_types: vec![i32t, i32t],
            entry: BlockId(0),
            blocks: vec![BasicBlock {
                params: vec![ValueId(0)],
                insts: vec![(
                    ValueId(1),
                    Inst::Binary {
                        op: BinOp::Add,
                        lhs: ValueId(0),
                        rhs: ValueId(0),
                    },
                )],
                terminator: Some(Terminator::Return(Some(ValueId(1)))),
            }],
        };
        vec![main, outer, inner]
    }

    #[test]
    fn the_risc_v_debugger_walks_an_aot_object_from_every_instruction_of_a_three_deep_call() {
        use lamella_debug_backend::DebugBackend;
        use lamella_riscv_debug::sim::{Config, Model, RAM_BASE, Triggers};
        let names = ["main", "outer", "inner"];
        let obj = object_with_frames(&walk_program(), &names, 0);
        let base = RAM_BASE + 0x100;
        let top = RAM_BASE + 0x1f00;
        let functions: Vec<(u32, u32)> = names.iter().map(|name| function_symbol(&obj, name)).collect();
        let program = lamella_debug_device::program::DebugProgram {
            image: Vec::new(),
            image_base: base,
            lines: Vec::new(),
            names: names
                .iter()
                .zip(&functions)
                .map(|(name, &(start, size))| (start, start + size, alloc::string::String::from(*name)))
                .collect(),
            files: Vec::new(),
            entry: alloc::string::String::from("main"),
            frames: linked_frames(&obj, base),
            locals: lamella_debug_device::program::LocalSections::default(),
            unwind: lamella_debug_device::program::UnwindTables::default(),
            console: None,
        };
        let mut model = Model::new(Config {
            bus: Some(false),
            triggers: Triggers::MatchOnly(4),
            ram_len: 0x2000,
            ..Config::new()
        });
        model.halted = false;
        model.havereset = true;
        let mut backend = lamella_debug_riscv::RiscvBackend::new(
            lamella_riscv_debug::RiscvTarget::new(model),
            lamella_debug_riscv::NoHook,
            program,
        );
        backend.attach().expect("the session attaches");
        let ram = backend.target().dm().dmi_mut();
        for (index, word) in obj.text.chunks_exact(4).enumerate() {
            let word = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
            assert!(ram.store(base + 4 * index as u32, word, 4), "the code fits the model's RAM");
        }

        let readings: Vec<Vec<FrameReading>> = functions
            .iter()
            .map(|&(start, size)| read_frames(&obj.text[start as usize..(start + size) as usize]))
            .collect();
        let address = |function: usize, offset: u32| base + functions[function].0 + offset;
        let returns = |function: usize| {
            let offset = readings[function]
                .iter()
                .find_map(|r| r.ra_returns_to)
                .expect("the function calls");
            (offset, readings[function][offset as usize / 4].clone())
        };
        let (main_returns, main_at_call) = returns(0);
        let (outer_returns, outer_at_call) = returns(1);
        let outer_sp = top - main_at_call.cfa as u32;
        let inner_sp = outer_sp - outer_at_call.cfa as u32;
        let stores = |entry_sp: u32, reading: &FrameReading, caller_returns: u32| -> Vec<(u32, u32)> {
            reading
                .saved
                .iter()
                .map(|&(register, slot)| {
                    let value = if register == 1 { caller_returns } else { 0x5000_0000 | u32::from(register) };
                    (entry_sp.wrapping_add_signed(slot as i32), value)
                })
                .collect()
        };
        let ra_at = |function: usize, reading: &FrameReading, caller_returns: u32| {
            if !reading.written.contains(&1) {
                caller_returns
            } else {
                reading.ra_returns_to.map_or(0xdead_beef, |offset| address(function, offset))
            }
        };
        let main_frame = stores(top, &main_at_call, 0);
        let outer_frame = stores(outer_sp, &outer_at_call, address(0, main_returns));

        let mut walked = 0;
        for (function, (entry_sp, caller_returns, outer_frames)) in [
            (top, 0, Vec::new()),
            (outer_sp, address(0, main_returns), main_frame.clone()),
            (inner_sp, address(1, outer_returns), [main_frame.clone(), outer_frame.clone()].concat()),
        ]
        .into_iter()
        .enumerate()
        {
            for (index, reading) in readings[function].iter().enumerate() {
                let pc = address(function, 4 * index as u32);
                let ram = backend.target().dm().dmi_mut();
                for word in (RAM_BASE + 0x1000..RAM_BASE + 0x2000).step_by(4) {
                    assert!(ram.store(word, 0xdead_beef, 4));
                }
                for (at, value) in outer_frames.iter().copied().chain(stores(entry_sp, reading, caller_returns)) {
                    assert!(ram.store(at, value, 4));
                }
                ram.dpc = pc;
                ram.gprs[1] = ra_at(function, reading, caller_returns);
                ram.gprs[2] = entry_sp - reading.cfa as u32;
                let want: Vec<(&str, u32)> = match function {
                    0 => vec![("main", pc)],
                    1 => vec![("outer", pc), ("main", address(0, main_returns))],
                    _ => vec![("inner", pc), ("outer", address(1, outer_returns)), ("main", address(0, main_returns))],
                };
                let got: Vec<(alloc::string::String, u32)> =
                    backend.stack().into_iter().map(|frame| (frame.name, frame.address as u32)).collect();
                let got: Vec<(&str, u32)> = got.iter().map(|(name, at)| (name.as_str(), *at)).collect();
                assert_eq!(got, want, "halted at {}+{:#x}", names[function], 4 * index);
                walked += 1;
            }
        }
        assert!(walked > 20, "every instruction of the three functions, {walked}");
    }
}
