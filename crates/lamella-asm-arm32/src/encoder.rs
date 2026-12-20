//! The Thumb-2 instruction encoder and its relocation model.

use alloc::vec::Vec;

/// A location inside the image being built, resolved by the encoder itself.
///
/// Mint one with [`Encoder::new_label`], fix its position with
/// [`Encoder::bind_label`] when the target instruction is emitted, and reference
/// it from an instruction or data directive. Labels left unbound at
/// [`Encoder::finish`] are reported, never silently zeroed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Label(u32);

/// The shape of a patch site: how the bytes at a reference encode their target.
///
/// The absolute 32-bit data word is the one shape modelled here. The Thumb
/// branch and `MOVW`/`MOVT` forms split their immediates across the encoding,
/// so each arrives with the instruction that needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RelocKind {
    /// A full 32-bit little-endian word holding the target address.
    Abs32,
    /// A 16-bit unconditional Thumb branch (`B` encoding T2): its low 11 bits
    /// take the halfword-scaled PC-relative offset to the target (Armv6-M ARM
    /// (DDI 0419E), A6.7.10), a reach of about +/-2 KB.
    ThumbBranch11,
    /// A 16-bit conditional Thumb branch (`B<c>` encoding T1): its low 8 bits
    /// take the halfword-scaled PC-relative offset (A6.7.10), a reach of about
    /// +/-256 bytes.
    ThumbBranchCond8,
    /// A PC-relative literal load (`LDR` (literal), encoding T1): the low 8 bits
    /// take the word-scaled distance from `Align(PC, 4)` to the pool entry
    /// (Armv6-M ARM (DDI 0419E), A6.7.27), which must lie ahead within about 1 KB.
    ThumbLdrLit8,
    /// A 32-bit `BL` call (encoding T1): a 24-bit signed, halfword-scaled
    /// PC-relative offset split as S:I1:I2:imm10:imm11 with the J1/J2 swizzle
    /// (Armv6-M ARM (DDI 0419E), A6.7.13), reach about +/-16 MB.
    ThumbCall,
    /// A 32-bit data word holding `S + A - P` -- a signed relative reference to a symbol, WITHOUT the
    /// Thumb-bit forcing an absolute code pointer carries. A vtable slot uses it: the value is a
    /// method's entry relative to its type descriptor, resolved by the linker so it survives
    /// `--gc-sections` re-layout (a baked [`Encoder::data_word_diff`] would not). See
    /// [`Encoder::data_word_symbol_reldesc`].
    RelDesc32,
    /// A 32-bit `B.W` unconditional branch (encoding T4): the SAME S:I1:I2:imm10:imm11 swizzle as
    /// [`RelocKind::ThumbCall`], but hw2 bit 14 is clear (a branch, not a link) -- reach about
    /// +/-16 MB. A far [`RelocKind::ThumbBranch11`] grows into this on a Mainline (wide-Thumb-2)
    /// target, where ARMv6-M would instead need a literal-pool veneer.
    ThumbBranch24,
    /// A 32-bit `ADR.W` (`ADD`/`SUB Rd, PC, #imm12`, encoding T3/T2): the wide form of a PC-relative
    /// address, reach about +/-4 KB from `Align(PC, 4)`. A far `adr` (a string blob) grows into this
    /// on a Mainline target instead of hard-erroring at the ~1 KB [`RelocKind::ThumbLdrLit8`] reach.
    ThumbAdrWide,
    /// A full 32-bit little-endian word holding the target address IF THE LINK KEEPS THE TARGET for
    /// some other reason, and 0 if it does not: the one reference that names its target without
    /// keeping it. See [`Encoder::data_word_symbol_addend_if_kept`].
    Abs32IfKept,
}

/// A reference to an externally defined symbol, left for the link step.
///
/// The `symbol` is an opaque index the backend's link step maps to a concrete
/// address; this crate does not interpret it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reloc {
    /// Byte offset of the patch site within the finished image.
    pub at: u32,
    /// How the target address is encoded at the site.
    pub kind: RelocKind,
    /// The backend-assigned symbol the site refers to.
    pub symbol: u32,
    /// The relocation addend `A` in the link-step calculation. Zero for the call/absolute forms (whose
    /// addend a `SHT_REL`-style consumer takes from the instruction field); a [`RelocKind::RelDesc32`]
    /// carries its constant here (the slot's fixed distance from its type descriptor).
    pub addend: i32,
}

/// Why an encode could not be completed.
///
/// Every encoder either succeeds or returns one of these; none panic on a
/// request the caller can legitimately make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssembleError {
    /// A [`Label`] was referenced but never bound to a position.
    UnboundLabel(Label),
    /// An operand cannot be represented in the chosen encoding, such as a high
    /// register where a 16-bit Thumb form admits only R0-R7.
    UnencodableOperand,
    /// A reference's target is too far away, or misaligned, for its encoding -- after every
    /// relaxation and veneer this encoder can apply.
    BranchOutOfRange {
        /// Byte offset of the reference that cannot reach its target.
        at: u32,
        /// WHICH KIND of reference gave up. The remedies differ by kind and do not overlap, so a
        /// bare "out of range" leaves a caller disassembling the image to learn what it already
        /// knew here: a [`RelocKind::ThumbLdrLit8`] pool word islands beside its load, an `ADR`
        /// veneers to an unbounded computed address, and an unconditional branch veneers through
        /// the pool -- which is also how a far conditional branch ends up rescued, since widening
        /// leaves it as a plain [`RelocKind::ThumbBranch11`] the veneer can see.
        kind: RelocKind,
    },
}

/// The finished output: the machine-code bytes and any unresolved relocations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Assembled {
    /// The little-endian Thumb byte image.
    pub bytes: Vec<u8>,
    /// References to external symbols the link step must still resolve.
    pub relocs: Vec<Reloc>,
    /// Each label's FINAL bound offset (after branch relaxation), or `None` if it was never bound --
    /// so a caller that captured `Label`s (e.g. one per function) can read the post-relaxation layout.
    labels: Vec<Option<u32>>,
}

impl Assembled {
    /// The final byte offset of `label` in [`Assembled::bytes`], after relaxation; `None` if the label
    /// was never bound. A caller binds a label at each region of interest, then reads the true layout
    /// here -- correct even when relaxation grew the image (unlike an offset captured during emission).
    #[must_use]
    pub fn label_position(&self, label: Label) -> Option<u32> {
        self.labels.get(label.0 as usize).copied().flatten()
    }

    /// The final position of a label by its raw id (from [`Encoder::safepoint_label`]) -- for resolving
    /// a stack-map entry's `return_pc`, stored as a label id during lowering, after relaxation.
    #[must_use]
    pub fn label_position_by_id(&self, id: u32) -> Option<u32> {
        self.label_position(Label(id))
    }
}

/// The DWARF register number of the link register on ARM, which is what a saved return address is
/// recorded under.
const DWARF_LR: u8 = 14;

/// The stack a function builds and gives back, accumulated as the instructions that move it are
/// encoded.
///
/// # Why this is recorded here and not computed by the caller
///
/// The frame is a fact about the emitted instructions, and more than one lowering emits them.
/// Recording it where each instruction is encoded means every lowering contributes to it by
/// construction, including one written later.
///
/// It is deliberately not the safepoint records the collector uses. Those exist only where a call
/// exists to create one, so a function that calls nothing has no record at all, and the width they
/// state includes the link register whether or not this function saved it.
///
/// # Every movement, not just the prologue's
///
/// A frame recorded once is wrong from the next stack instruction onward, and functions move the
/// stack in three places: the prologue builds it, a body that spills around a call takes more and
/// gives it back, and the epilogue returns all of it. Once the epilogue has restored the stack, a
/// frame address stated from the prologue points into the caller's frame, and a saved return
/// address read through it would come from a word of the caller's.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FrameTrack {
    /// The registers the prologue pushed, in the order the pushes named them -- ascending, in DWARF
    /// numbering with 14 for the link register, which is the order a push stores them in.
    ///
    /// Their rules are stated relative to the frame address rather than the stack pointer, so they
    /// hold for as long as the registers are on the stack however far the stack pointer moves.
    pub saved: Vec<u8>,
    /// Where the caller's stack pointer stands after each instruction that moved it, as a label
    /// id and the frame in force from there: `(label, bytes above this function's stack pointer)`.
    ///
    /// # A label and not an offset, because `finish` moves code
    ///
    /// Branch relaxation and far-branch veneers both insert bytes, and a veneer is spliced into the
    /// middle of a function. A position captured while encoding is therefore stale for everything
    /// after the splice, and stale in a way with no symptom: the rows still parse, still sit in the
    /// right function, and land on ordinary instructions and on literal-pool words. Resolving a
    /// label after `finish` is the same mechanism a safepoint's return address already uses, for
    /// the same reason.
    pub transitions: Vec<(u32, u32)>,
    /// The byte offset just past the last stack-moving instruction of the opening run.
    pub prologue_end: u32,
    /// The frame the prologue built, which is what a new path through the function starts with.
    settled: u32,
    /// Where the caller's stack pointer stands right now.
    cfa: u32,
    /// The offset the function started at, so the offsets above can be made relative.
    start: u32,
    /// Whether the opening run is still running. It ends at the first instruction that is not
    /// stack movement, which is the same boundary an instruction decoder reading the emitted bytes
    /// would find -- and that agreement is what lets the two be compared.
    open: bool,
}

impl FrameTrack {
    /// The prologue's length, as an offset within the function rather than within the image.
    #[must_use]
    pub fn prologue_length(&self) -> u32 {
        self.prologue_end.saturating_sub(self.start)
    }

    /// The frame the prologue built -- the one in force through the function's body.
    #[must_use]
    pub fn cfa_offset(&self) -> u32 {
        self.settled
    }
}

/// Accumulates Thumb machine code and the references into it.
#[derive(Debug, Clone, Default)]
pub struct Encoder {
    bytes: Vec<u8>,
    /// The last `STR Rt, [SP, #imm]` emitted, as (register, offset, the position just past it);
    /// cleared when a label is bound. See [`Encoder::holds_sp_slot`].
    sp_store: Option<(Reg, u16, u32)>,
    /// What the current function's prologue has put on the stack -- see [`FrameTrack`].
    frame: FrameTrack,
    /// Set while a stack-moving instruction is being encoded, so the emit primitive it goes through
    /// does not read it as the instruction that ends the prologue.
    in_stack_op: bool,
    /// `labels[i]` is the bound byte offset of label `i`, or `None` until bound.
    labels: Vec<Option<u32>>,
    /// Internal references to patch in `finish`: `(site, kind, label index)`.
    fixups: Vec<(u32, RelocKind, u32)>,
    /// Position-independent data words to patch in `finish`: `(site, from label, to label)`, each
    /// filled with `to_offset - from_offset` -- a placement-invariant relative reference (a vtable
    /// entry relative to its type descriptor, so the image works wherever it is loaded).
    diffs: Vec<(u32, u32, u32)>,
    relocs: Vec<Reloc>,
    /// Which labels name literal-pool words emitted via [`Encoder::pool_word`] /
    /// [`Encoder::pool_word_symbol`]: `pool_literals[i]` is set for label `i` (an index past the end
    /// is unset). Each such word is a self-contained 4-byte datum a PC-relative `ldr` loads. If it
    /// ends up beyond its load's ~1 KB reach, [`Encoder::finish`] relocates a copy into a nearer
    /// branch-over island (see [`Encoder::island_far_literal`]). Other `ThumbLdrLit8` targets -- an
    /// `adr` to a string or a multi-word descriptor -- are NOT marked here and are never split this
    /// way.
    ///
    /// Indexed by label rather than listed, because relaxation asks the question once per literal
    /// load on every pass: a list made each answer a search of every pool word in the object.
    pool_literals: Vec<bool>,
    /// Marked data BLOBs: `(label id, byte length)` for each self-contained datum registered via
    /// [`Encoder::mark_blob`] -- a string laid at its function's end, referenced by an `adr`. On a
    /// Mainline target, a marked blob beyond even the widened `ADR.W`'s +/-4 KB reach relocates a
    /// copy into a nearer branch-over island (see [`Encoder::island_far_blob`]); an UNMARKED far
    /// `adr` target (a descriptor, whose interior labels a byte copy would not carry) still
    /// hard-errors in [`Encoder::finish`].
    /// `(label, prefix_bytes_before_the_label, len_after_it)` -- see [`Encoder::mark_blob_with_prefix`].
    blobs: Vec<(u32, u32, u32)>,
    /// Literal-pool veneers spliced for a far reference on a Baseline (v6-M) target, which has no wide
    /// branch or `ADR.W`: `(word label, add label, target label, thumb)`. [`Encoder::finish`] fills the
    /// word at `word label` with `target - add - 4` (`+1` when `thumb`) -- the PC-relative delta the
    /// veneer's `add rX, pc` adds to that instruction's PC (`add + 4`) to rebuild the target address.
    /// A far unconditional branch sets `thumb` (the reconstructed address feeds `pop {pc}`, which
    /// interworks on bit 0); a far `adr` clears it (a plain data address). See
    /// [`Encoder::veneer_far_unconditional_branch`] and [`Encoder::veneer_far_adr`].
    veneers: Vec<(u32, u32, u32, bool)>,
    /// Whether the target is a Mainline (wide-Thumb-2) profile -- ARMv7-M / ARMv8-M Mainline, e.g. the
    /// RP2350's Cortex-M33. When set, a far unconditional branch relaxes to `B.W` and a far `adr` to
    /// `ADR.W` (see [`Encoder::relax`]); when clear, a far unconditional branch splices the ARMv6-M
    /// literal-pool veneer instead. The object build sets it from the target's
    /// [`crate::target::Profile`]; the default `false` keeps every existing near-reference ARMv6-M path
    /// byte-identical (the veneer fires only for an out-of-reach branch).
    wide: bool,
}

use crate::cond::Cond;
use crate::register::Reg;

impl Encoder {
    /// Creates an empty encoder.
    #[must_use]
    pub fn new() -> Encoder {
        Encoder::default()
    }

    /// Marks the target as a Mainline (wide-Thumb-2) profile, so [`Encoder::finish`] relaxes a far
    /// unconditional branch to `B.W` and a far `adr` to `ADR.W` instead of hard-erroring at the
    /// ARMv6-M reach. Call before emitting; leave it off (the default) for an ARMv6-M target.
    pub fn set_wide_thumb2(&mut self, enabled: bool) {
        self.wide = enabled;
    }

    /// The current byte offset, i.e. where the next emitted byte lands.
    #[must_use]
    pub fn position(&self) -> u32 {
        self.bytes.len() as u32
    }

    /// Starts a new function's frame record at the current position.
    ///
    /// One encoder lays many functions end to end, so without this the second function's prologue
    /// would be read as more of the first one's -- which has already been closed by then, so the
    /// second would report no frame at all rather than a wrong one.
    pub fn begin_function(&mut self) {
        self.frame = FrameTrack {
            start: self.position(),
            prologue_end: self.position(),
            open: true,
            ..FrameTrack::default()
        };
        let entry = self.safepoint_label();
        self.frame.transitions.push((entry, 0));
    }

    /// What the current function's prologue built.
    #[must_use]
    pub fn frame(&self) -> &FrameTrack {
        &self.frame
    }

    /// Records a stack movement of `delta` bytes -- positive when the stack pointer goes DOWN, as
    /// a push or a reservation does -- and marks the instruction about to be encoded as one.
    ///
    /// `saved` names the registers a push put on the stack, and is recorded only while the opening
    /// run lasts: a push in the middle of a function moves the stack, which this tracks, but does
    /// not save a caller's register into the frame's saved block.
    fn stack_op(&mut self, delta: i64, saved: &[u8]) {
        if self.frame.open {
            self.frame.saved.extend_from_slice(saved);
        }
        self.frame.cfa = self.frame.cfa.saturating_add_signed(
            i32::try_from(delta).unwrap_or(if delta < 0 { i32::MIN } else { i32::MAX }),
        );
        self.in_stack_op = true;
    }

    /// Closes a stack movement: the frame just recorded is in force from the NEXT instruction, so
    /// the transition is stamped at the position after this one.
    fn end_stack_op(&mut self) {
        self.in_stack_op = false;
        if self.frame.open {
            self.frame.prologue_end = self.position();
            self.frame.settled = self.frame.cfa;
        }
        self.record_frame_here();
    }

    /// Records that control leaves here, so what follows in the layout is another path through the
    /// same function and starts with the frame the prologue built.
    ///
    /// Without this a second return's epilogue would be tracked from the first one's restored
    /// stack, and every row after it would describe a stack pointer no path ever has.
    fn returns_here(&mut self) {
        self.frame.cfa = self.frame.settled;
        self.record_frame_here();
    }

    /// Marks the current position as one where the frame changed, under a label so the position
    /// survives whatever `finish` does to the layout.
    ///
    /// Two stack instructions in a row -- a push then a reservation, or one chunked reservation --
    /// describe ONE boundary, not several. A run collapses onto its last instruction, which is both
    /// the only address anything reaches with the intermediate frames and the difference between a
    /// section that grows with the number of frames and one that grows with the length of a
    /// prologue.
    fn record_frame_here(&mut self) {
        let here = self.position();
        if let Some(&(label, _)) = self.frame.transitions.last() {
            if self.labels.get(label as usize).copied().flatten() == Some(here) {
                if let Some(last) = self.frame.transitions.last_mut() {
                    last.1 = self.frame.cfa;
                }
                return;
            }
        }
        let label = self.safepoint_label();
        self.frame.transitions.push((label, self.frame.cfa));
    }

    /// Ends the opening run at the first instruction that is not stack movement.
    fn close_prologue(&mut self) {
        if !self.in_stack_op {
            self.frame.open = false;
        }
    }

    /// The bytes emitted so far, before relocations are resolved.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Creates a fresh, unbound label.
    pub fn new_label(&mut self) -> Label {
        let id = self.labels.len() as u32;
        self.labels.push(None);
        Label(id)
    }

    /// Binds `label` to the current position. A label bound more than once keeps
    /// its latest position; a label from another encoder is ignored rather than
    /// allowed to panic.
    ///
    /// A bound label is a place a branch may arrive at with any register contents, so it ends
    /// the window in which [`Encoder::holds_sp_slot`] lets a reload be skipped. For a position
    /// that is only to be FOUND again after [`Encoder::finish`], use [`Encoder::bind_mark`].
    pub fn bind_label(&mut self, label: Label) {
        self.sp_store = None;
        self.bind_mark(label);
    }

    /// Binds `label` to the current position as a MARK: a place to find again once
    /// [`Encoder::finish`] has laid the code out, such as where a source line's code starts, that
    /// nothing branches to.
    ///
    /// A mark moves with the code exactly as a label does, and it changes nothing that is emitted.
    /// [`Encoder::bind_label`] does change what is emitted, because a reload it might skip is no
    /// longer safe to skip after a branch target; execution reaches a mark only by falling through,
    /// so the same code is right with or without it. That is what lets a build that marks every
    /// line emit the same instructions as a build that marks none.
    ///
    /// Branching to a marked label is a mistake this encoder does not catch: the code before the
    /// mark may have skipped a reload that the branch's path never performed.
    pub fn bind_mark(&mut self, label: Label) {
        let here = self.position();
        if let Some(slot) = self.labels.get_mut(label.0 as usize) {
            *slot = Some(here);
        }
    }

    /// Binds a fresh label at the current position and returns its raw id -- for recording a SAFEPOINT
    /// return address that must survive branch relaxation. The id is stored in a stack-map entry's
    /// `return_pc` during lowering and resolved to the final offset via [`Assembled::label_position`]
    /// after [`Encoder::finish`]; a bare `position()` would capture a pre-relaxation offset.
    pub fn safepoint_label(&mut self) -> u32 {
        let label = self.new_label();
        self.bind_label(label);
        label.0
    }

    /// Appends one 16-bit halfword, low byte first.
    pub fn emit_u16(&mut self, halfword: u16) {
        self.close_prologue();
        self.bytes.extend_from_slice(&halfword.to_le_bytes());
    }

    /// Appends a 32-bit Thumb instruction as its two halfwords, `hw1` (the
    /// lower address) first, each low byte first (Armv6-M ARM (DDI 0419E), A5.3).
    pub fn emit_thumb32(&mut self, hw1: u16, hw2: u16) {
        self.emit_u16(hw1);
        self.emit_u16(hw2);
    }

    /// `BX Rm` -- branch and exchange to the address in `Rm`; `BX LR` is the
    /// canonical return. 16-bit encoding T1 (Armv6-M ARM (DDI 0419E), A6.7.15).
    pub fn bx(&mut self, rm: Reg) {
        self.emit_u16(0x4700 | (u16::from(rm.number()) << 3));
        if rm.number() == 14 {
            self.returns_here();
        }
    }

    /// `NOP` -- the hint that does nothing. 16-bit encoding T1 (A6.7.47).
    pub fn nop(&mut self) {
        self.emit_u16(0xBF00);
    }

    /// `PUSH {LR}` -- the leaf-call prologue, saving the return address. 16-bit
    /// encoding T1 with the M bit set (A6.7.50).
    pub fn push_lr(&mut self) {
        self.stack_op(4, &[DWARF_LR]);
        self.emit_u16(0xB500);
        self.end_stack_op();
    }

    /// `POP {PC}` -- the matching epilogue, returning by loading the saved
    /// address into the program counter. 16-bit encoding T1 with the P bit set
    /// (A6.7.49).
    pub fn pop_pc(&mut self) {
        self.stack_op(-4, &[]);
        self.emit_u16(0xBD00);
        self.end_stack_op();
        self.returns_here();
    }

    /// `PUSH {registers}` -- push the given low registers, and LR when `lr` is set.
    /// 16-bit encoding T1 (A6.7.50); `registers` is a bitmask of R0-R7.
    pub fn push_registers(&mut self, registers: u8, lr: bool) {
        let mut pushed: Vec<u8> = (0..8u8).filter(|r| registers & (1 << r) != 0).collect();
        if lr {
            pushed.push(DWARF_LR);
        }
        self.stack_op(4 * i64::from(registers.count_ones() + u32::from(lr)), &pushed);
        self.emit_u16(0xB400 | (u16::from(lr) << 8) | u16::from(registers));
        self.end_stack_op();
    }

    /// `POP {registers}` -- pop the given low registers, and PC when `pc` is set.
    /// 16-bit encoding T1 (A6.7.49); `registers` is a bitmask of R0-R7.
    pub fn pop_registers(&mut self, registers: u8, pc: bool) {
        self.stack_op(-4 * i64::from(registers.count_ones() + u32::from(pc)), &[]);
        self.emit_u16(0xBC00 | (u16::from(pc) << 8) | u16::from(registers));
        self.end_stack_op();
        if pc {
            self.returns_here();
        }
    }

    /// `ADDS Rd, Rn, Rm` -- add two registers, setting flags. 16-bit encoding T1
    /// (A6.7.3), which admits only the low registers R0-R7; a high register
    /// yields [`AssembleError::UnencodableOperand`].
    pub fn adds(&mut self, rd: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        if !(rd.is_low() && rn.is_low() && rm.is_low()) {
            return Err(AssembleError::UnencodableOperand);
        }
        let encoding = 0x1800
            | (u16::from(rm.number()) << 6)
            | (u16::from(rn.number()) << 3)
            | u16::from(rd.number());
        self.emit_u16(encoding);
        Ok(())
    }

    /// `MOVS Rd, #imm8` -- move an 8-bit immediate into a low register, setting
    /// flags. 16-bit encoding T1 (Armv6-M ARM (DDI 0419E), A6.7.39); `Rd` is a
    /// 3-bit field, so only R0-R7 encode.
    pub fn movs_imm(&mut self, rd: Reg, imm8: u8) -> Result<(), AssembleError> {
        if !rd.is_low() {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0x2000 | (u16::from(rd.number()) << 8) | u16::from(imm8));
        Ok(())
    }

    /// `MOV Rd, Rm` -- copy a register without setting flags; either register may
    /// be high. 16-bit encoding T1 (A6.7.40), where the destination's high bit
    /// rides in bit 7 (`d = D:Rd`).
    pub fn mov_reg(&mut self, rd: Reg, rm: Reg) {
        let high = u16::from(rd.number() >> 3) & 1;
        let rd_low = u16::from(rd.number() & 0x7);
        self.emit_u16(0x4600 | (high << 7) | (u16::from(rm.number()) << 3) | rd_low);
    }

    /// `MOVS Rd, Rm` -- copy a low register and set flags. 16-bit encoding T2
    /// (A6.7.40), which shares the shift encoding (it is `LSLS Rd, Rm, #0`) and so
    /// admits only R0-R7.
    pub fn movs_reg(&mut self, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        if !(rd.is_low() && rm.is_low()) {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16((u16::from(rm.number()) << 3) | u16::from(rd.number()));
        Ok(())
    }

    /// `ADDS Rd, Rn, #imm3` -- add a 3-bit immediate, setting flags. 16-bit
    /// encoding T1 (A6.7.2); low registers only, `imm3` in 0..=7.
    pub fn adds_imm3(&mut self, rd: Reg, rn: Reg, imm3: u8) -> Result<(), AssembleError> {
        if !(rd.is_low() && rn.is_low()) || imm3 > 7 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x1C00
                | (u16::from(imm3) << 6)
                | (u16::from(rn.number()) << 3)
                | u16::from(rd.number()),
        );
        Ok(())
    }

    /// `ADDS Rdn, #imm8` -- add an 8-bit immediate to a low register, setting
    /// flags. 16-bit encoding T2 (A6.7.2); `imm8` in 0..=255.
    pub fn adds_imm8(&mut self, rdn: Reg, imm8: u8) -> Result<(), AssembleError> {
        if !rdn.is_low() {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0x3000 | (u16::from(rdn.number()) << 8) | u16::from(imm8));
        Ok(())
    }

    /// `SUBS Rd, Rn, #imm3` -- subtract a 3-bit immediate, setting flags. 16-bit
    /// encoding T1 (A6.7.65); low registers only, `imm3` in 0..=7.
    pub fn subs_imm3(&mut self, rd: Reg, rn: Reg, imm3: u8) -> Result<(), AssembleError> {
        if !(rd.is_low() && rn.is_low()) || imm3 > 7 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x1E00
                | (u16::from(imm3) << 6)
                | (u16::from(rn.number()) << 3)
                | u16::from(rd.number()),
        );
        Ok(())
    }

    /// `SUBS Rdn, #imm8` -- subtract an 8-bit immediate from a low register,
    /// setting flags. 16-bit encoding T2 (A6.7.65); `imm8` in 0..=255.
    pub fn subs_imm8(&mut self, rdn: Reg, imm8: u8) -> Result<(), AssembleError> {
        if !rdn.is_low() {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0x3800 | (u16::from(rdn.number()) << 8) | u16::from(imm8));
        Ok(())
    }

    /// `CMP Rn, #imm8` -- compare a low register with an 8-bit immediate, setting
    /// flags from `Rn - imm8` and discarding the result. 16-bit encoding T1
    /// (A6.7.17); `imm8` in 0..=255.
    pub fn cmp_imm(&mut self, rn: Reg, imm8: u8) -> Result<(), AssembleError> {
        if !rn.is_low() {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0x2800 | (u16::from(rn.number()) << 8) | u16::from(imm8));
        Ok(())
    }

    /// `CMP Rn, Rm` -- compare two low registers, setting flags from `Rn - Rm`.
    /// 16-bit encoding T1 (A6.7.18, low-register form).
    pub fn cmp_reg(&mut self, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        if !(rn.is_low() && rm.is_low()) {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0x4280 | (u16::from(rm.number()) << 3) | u16::from(rn.number()));
        Ok(())
    }

    /// `LSLS Rd, Rm, #imm5` -- logical shift left by an immediate, setting flags.
    /// 16-bit encoding T1 (A6.7.35); low registers, `imm5` in 0..=31 (a shift of
    /// 0 coincides with the `MOV (register)` encoding).
    pub fn lsls_imm(&mut self, rd: Reg, rm: Reg, imm5: u8) -> Result<(), AssembleError> {
        if !(rd.is_low() && rm.is_low()) || imm5 > 31 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            (u16::from(imm5) << 6) | (u16::from(rm.number()) << 3) | u16::from(rd.number()),
        );
        Ok(())
    }

    /// `LSRS Rd, Rm, #imm5` -- logical (zero-filling) shift right by an immediate. 16-bit
    /// encoding T1 (ARMv6-M ARM, LSR (immediate)): `0000 1 imm5 Rm Rd`, i.e. `LSLS` with bit
    /// 11 set. Low registers; `imm5` in 1..=31.
    ///
    /// A shift amount of 0 is REFUSED rather than encoded, because the ARM encoding reads 0 as a shift
    /// of THIRTY-TWO -- so `lsrs r0, r0, #0` zeroes the register instead of leaving it alone. A caller
    /// computing its shift amount (a nibble extractor stepping 28, 24, ... 0) hits that case, gets a
    /// zero where it expected the value, and cannot tell: refusing is the only answer that surfaces it.
    /// [`Self::asrs_imm`] has always refused 0 for the same reason; this is the same guard.
    pub fn lsrs_imm(&mut self, rd: Reg, rm: Reg, imm5: u8) -> Result<(), AssembleError> {
        if !(rd.is_low() && rm.is_low()) || imm5 == 0 || imm5 > 31 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x0800
                | (u16::from(imm5) << 6)
                | (u16::from(rm.number()) << 3)
                | u16::from(rd.number()),
        );
        Ok(())
    }

    /// `LDR Rt, [Rn, #imm]` -- load a word from `Rn + imm`. 16-bit encoding T1
    /// (A6.7.26); low registers, `imm` a multiple of 4 in 0..=124.
    pub fn ldr_imm(&mut self, rt: Reg, rn: Reg, imm: u16) -> Result<(), AssembleError> {
        if !(rt.is_low() && rn.is_low()) || imm % 4 != 0 || imm > 124 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x6800 | ((imm / 4) << 6) | (u16::from(rn.number()) << 3) | u16::from(rt.number()),
        );
        Ok(())
    }

    /// `STR Rt, [Rn, #imm]` -- store a word to `Rn + imm`. 16-bit encoding T1
    /// (STR (immediate); A5.2.4, the load/store group), which is `LDR` with bit 11
    /// clear. Low registers, `imm` a multiple of 4 in 0..=124.
    pub fn str_imm(&mut self, rt: Reg, rn: Reg, imm: u16) -> Result<(), AssembleError> {
        if !(rt.is_low() && rn.is_low()) || imm % 4 != 0 || imm > 124 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x6000 | ((imm / 4) << 6) | (u16::from(rn.number()) << 3) | u16::from(rt.number()),
        );
        Ok(())
    }

    /// `LDR Rt, [SP, #imm]` -- load a word relative to the stack pointer. 16-bit
    /// encoding T2 (A6.7.26); low register, `imm` a multiple of 4 in 0..=1020.
    pub fn ldr_sp(&mut self, rt: Reg, imm: u16) -> Result<(), AssembleError> {
        if !rt.is_low() || imm % 4 != 0 || imm > 1020 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0x9800 | (u16::from(rt.number()) << 8) | (imm / 4));
        Ok(())
    }

    /// `STR Rt, [SP, #imm]` -- store a word relative to the stack pointer. 16-bit
    /// encoding T2 (STR (immediate); A5.2.4), `LDR` with bit 11 clear. Low
    /// register, `imm` a multiple of 4 in 0..=1020.
    pub fn str_sp(&mut self, rt: Reg, imm: u16) -> Result<(), AssembleError> {
        if !rt.is_low() || imm % 4 != 0 || imm > 1020 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0x9000 | (u16::from(rt.number()) << 8) | (imm / 4));
        self.sp_store = Some((rt, imm, self.position()));
        Ok(())
    }

    /// Whether `rt` still holds the word at `[SP, #imm]`: the last instruction emitted is
    /// `STR rt, [SP, #imm]` and no label has been bound since, so execution reaches the current
    /// position only by falling through from that store. A load of that word here can be omitted.
    #[must_use]
    pub fn holds_sp_slot(&self, rt: Reg, imm: u16) -> bool {
        self.sp_store == Some((rt, imm, self.position()))
    }

    /// The 16-bit register-offset load/store form, `0101 opB Rm Rn Rt` (Armv6-M
    /// ARM (DDI 0419E), A5.2.4, Table A5-5). All three registers must be low.
    fn ldst_reg(&mut self, opb: u16, rt: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        if !(rt.is_low() && rn.is_low() && rm.is_low()) {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x5000
                | (opb << 9)
                | (u16::from(rm.number()) << 6)
                | (u16::from(rn.number()) << 3)
                | u16::from(rt.number()),
        );
        Ok(())
    }

    /// `STR Rt, [Rn, Rm]` -- store a word (Table A5-5, opB 000).
    pub fn str_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.ldst_reg(0b000, rt, rn, rm)
    }

    /// `STRH Rt, [Rn, Rm]` -- store a halfword (Table A5-5, opB 001).
    pub fn strh_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.ldst_reg(0b001, rt, rn, rm)
    }

    /// `STRB Rt, [Rn, Rm]` -- store a byte (Table A5-5, opB 010).
    pub fn strb_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.ldst_reg(0b010, rt, rn, rm)
    }

    /// `LDRSB Rt, [Rn, Rm]` -- load a sign-extended byte (Table A5-5, opB 011).
    pub fn ldrsb_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.ldst_reg(0b011, rt, rn, rm)
    }

    /// `LDR Rt, [Rn, Rm]` -- load a word (Table A5-5, opB 100).
    pub fn ldr_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.ldst_reg(0b100, rt, rn, rm)
    }

    /// `LDRH Rt, [Rn, Rm]` -- load a zero-extended halfword (Table A5-5, opB 101).
    pub fn ldrh_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.ldst_reg(0b101, rt, rn, rm)
    }

    /// `LDRB Rt, [Rn, Rm]` -- load a zero-extended byte (Table A5-5, opB 110).
    pub fn ldrb_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.ldst_reg(0b110, rt, rn, rm)
    }

    /// `LDRSH Rt, [Rn, Rm]` -- load a sign-extended halfword (Table A5-5, opB 111).
    pub fn ldrsh_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.ldst_reg(0b111, rt, rn, rm)
    }

    /// `STRB Rt, [Rn, #imm5]` -- store a byte. 16-bit encoding T1 (Table A5-5, opA
    /// 0111); low registers, `imm5` in 0..=31.
    pub fn strb_imm(&mut self, rt: Reg, rn: Reg, imm5: u8) -> Result<(), AssembleError> {
        if !(rt.is_low() && rn.is_low()) || imm5 > 31 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x7000
                | (u16::from(imm5) << 6)
                | (u16::from(rn.number()) << 3)
                | u16::from(rt.number()),
        );
        Ok(())
    }

    /// `LDRB Rt, [Rn, #imm5]` -- load a zero-extended byte. 16-bit encoding T1
    /// (Table A5-5, opA 0111); low registers, `imm5` in 0..=31.
    pub fn ldrb_imm(&mut self, rt: Reg, rn: Reg, imm5: u8) -> Result<(), AssembleError> {
        if !(rt.is_low() && rn.is_low()) || imm5 > 31 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x7800
                | (u16::from(imm5) << 6)
                | (u16::from(rn.number()) << 3)
                | u16::from(rt.number()),
        );
        Ok(())
    }

    /// `STRH Rt, [Rn, #imm]` -- store a halfword. 16-bit encoding T1 (Table A5-5,
    /// opA 1000); low registers, `imm` even in 0..=62.
    pub fn strh_imm(&mut self, rt: Reg, rn: Reg, imm: u8) -> Result<(), AssembleError> {
        if !(rt.is_low() && rn.is_low()) || imm % 2 != 0 || imm > 62 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x8000
                | (u16::from(imm / 2) << 6)
                | (u16::from(rn.number()) << 3)
                | u16::from(rt.number()),
        );
        Ok(())
    }

    /// `LDRH Rt, [Rn, #imm]` -- load a zero-extended halfword. 16-bit encoding T1
    /// (Table A5-5, opA 1000); low registers, `imm` even in 0..=62.
    pub fn ldrh_imm(&mut self, rt: Reg, rn: Reg, imm: u8) -> Result<(), AssembleError> {
        if !(rt.is_low() && rn.is_low()) || imm % 2 != 0 || imm > 62 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x8800
                | (u16::from(imm / 2) << 6)
                | (u16::from(rn.number()) << 3)
                | u16::from(rt.number()),
        );
        Ok(())
    }

    /// The 16-bit sign/zero-extend form, `1011 0010 op2 Rm Rd` (Armv6-M ARM
    /// (DDI 0419E), the extend instructions); low registers only.
    fn extend(&mut self, op2: u16, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        if !(rd.is_low() && rm.is_low()) {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0xB200 | (op2 << 6) | (u16::from(rm.number()) << 3) | u16::from(rd.number()));
        Ok(())
    }

    /// `SXTH Rd, Rm` -- sign-extend the low halfword to 32 bits (op2 00).
    pub fn sxth(&mut self, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.extend(0b00, rd, rm)
    }

    /// `SXTB Rd, Rm` -- sign-extend the low byte to 32 bits (op2 01).
    pub fn sxtb(&mut self, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.extend(0b01, rd, rm)
    }

    /// `UXTH Rd, Rm` -- zero-extend the low halfword to 32 bits (op2 10).
    pub fn uxth(&mut self, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.extend(0b10, rd, rm)
    }

    /// `UXTB Rd, Rm` -- zero-extend the low byte to 32 bits (op2 11).
    pub fn uxtb(&mut self, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.extend(0b11, rd, rm)
    }

    /// The 16-bit byte-reverse form, `1011 1010 op2 Rm Rd` (the REV instructions);
    /// low registers only.
    fn reverse(&mut self, op2: u16, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        if !(rd.is_low() && rm.is_low()) {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0xBA00 | (op2 << 6) | (u16::from(rm.number()) << 3) | u16::from(rd.number()));
        Ok(())
    }

    /// `REV Rd, Rm` -- reverse the byte order of a word (op2 00).
    pub fn rev(&mut self, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.reverse(0b00, rd, rm)
    }

    /// `REV16 Rd, Rm` -- reverse the byte order within each halfword (op2 01).
    pub fn rev16(&mut self, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.reverse(0b01, rd, rm)
    }

    /// `REVSH Rd, Rm` -- reverse the low halfword's bytes and sign-extend (op2 11).
    pub fn revsh(&mut self, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.reverse(0b11, rd, rm)
    }

    /// `ADD Rdn, Rm` -- add two registers without setting flags, either of which
    /// may be high. 16-bit encoding T2 (A6.7.3); the destination's high bit is DN.
    pub fn add_high(&mut self, rdn: Reg, rm: Reg) {
        let dn = u16::from(rdn.number() >> 3) & 1;
        self.emit_u16(
            0x4400 | (dn << 7) | (u16::from(rm.number()) << 3) | u16::from(rdn.number() & 7),
        );
    }

    /// `CMP Rn, Rm` -- compare two registers, either of which may be high. 16-bit
    /// encoding T2 (A6.7.18); `Rn`'s high bit is N.
    pub fn cmp_high(&mut self, rn: Reg, rm: Reg) {
        let n = u16::from(rn.number() >> 3) & 1;
        self.emit_u16(
            0x4500 | (n << 7) | (u16::from(rm.number()) << 3) | u16::from(rn.number() & 7),
        );
    }

    /// The 16-bit data-processing register form, `0100 00 op Rm Rdn` (Armv6-M ARM
    /// (DDI 0419E), A5.2.2, Table A5-3). `a` occupies bits 2..0 and `b` bits 5..3;
    /// both must be low registers.
    fn dp_reg(&mut self, opcode: u16, a: Reg, b: Reg) -> Result<(), AssembleError> {
        if !(a.is_low() && b.is_low()) {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x4000 | (opcode << 6) | (u16::from(b.number()) << 3) | u16::from(a.number()),
        );
        Ok(())
    }

    /// `ANDS Rdn, Rm` -- bitwise AND, setting flags (opcode 0000).
    pub fn ands(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b0000, rdn, rm)
    }

    /// `EORS Rdn, Rm` -- bitwise exclusive OR, setting flags (opcode 0001).
    pub fn eors(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b0001, rdn, rm)
    }

    /// `LSLS Rdn, Rm` -- logical shift left by a register, setting flags (0010).
    pub fn lsls_reg(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b0010, rdn, rm)
    }

    /// `LSRS Rdn, Rm` -- logical shift right by a register, setting flags (0011).
    pub fn lsrs_reg(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b0011, rdn, rm)
    }

    /// `ASRS Rdn, Rm` -- arithmetic shift right by a register, flags (0100).
    pub fn asrs_reg(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b0100, rdn, rm)
    }

    /// `ASRS Rd, Rm, #imm5` -- arithmetic shift right by 1-31 (used to spread the sign
    /// bit across the high word of an `int64`). 16-bit T1 (A6.7.9).
    pub fn asrs_imm(&mut self, rd: Reg, rm: Reg, imm5: u8) -> Result<(), AssembleError> {
        if !rd.is_low() || !rm.is_low() || imm5 == 0 || imm5 > 31 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x1000
                | (u16::from(imm5) << 6)
                | (u16::from(rm.number()) << 3)
                | u16::from(rd.number()),
        );
        Ok(())
    }

    /// `ADCS Rdn, Rm` -- add with carry, setting flags (opcode 0101).
    pub fn adcs(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b0101, rdn, rm)
    }

    /// `SBCS Rdn, Rm` -- subtract with carry, setting flags (opcode 0110).
    pub fn sbcs(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b0110, rdn, rm)
    }

    /// `RORS Rdn, Rm` -- rotate right by a register, setting flags (opcode 0111).
    pub fn rors(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b0111, rdn, rm)
    }

    /// `TST Rn, Rm` -- set flags on a bitwise AND, discarding the result (1000).
    pub fn tst(&mut self, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b1000, rn, rm)
    }

    /// `RSBS Rd, Rn, #0` -- negate `Rn` into `Rd`, setting flags (opcode 1001).
    pub fn rsbs(&mut self, rd: Reg, rn: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b1001, rd, rn)
    }

    /// `CMN Rn, Rm` -- compare negative, setting flags from `Rn + Rm` (1011).
    pub fn cmn(&mut self, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b1011, rn, rm)
    }

    /// `ORRS Rdn, Rm` -- bitwise OR, setting flags (opcode 1100).
    pub fn orrs(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b1100, rdn, rm)
    }

    /// `MULS Rdm, Rn, Rdm` -- multiply `Rdm` by `Rn` into `Rdm`, flags (1101).
    pub fn muls(&mut self, rdm: Reg, rn: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b1101, rdm, rn)
    }

    /// `BICS Rdn, Rm` -- bit clear (`Rdn AND NOT Rm`), setting flags (1110).
    pub fn bics(&mut self, rdn: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b1110, rdn, rm)
    }

    /// `MVNS Rd, Rm` -- bitwise NOT of `Rm` into `Rd`, setting flags (opcode 1111).
    pub fn mvns(&mut self, rd: Reg, rm: Reg) -> Result<(), AssembleError> {
        self.dp_reg(0b1111, rd, rm)
    }

    /// `SUBS Rd, Rn, Rm` -- subtract registers, setting flags. 16-bit encoding T1
    /// (A6.7.66; A5.2.1, the add/subtract group), `ADDS` register with bit 9 set.
    /// Low registers only.
    pub fn subs(&mut self, rd: Reg, rn: Reg, rm: Reg) -> Result<(), AssembleError> {
        if !(rd.is_low() && rn.is_low() && rm.is_low()) {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(
            0x1A00
                | (u16::from(rm.number()) << 6)
                | (u16::from(rn.number()) << 3)
                | u16::from(rd.number()),
        );
        Ok(())
    }

    /// `ADD Rd, SP, #imm` -- compute a stack-relative address into a low register.
    /// 16-bit encoding T1 (A6.7.4); `imm` a multiple of 4 in 0..=1020.
    pub fn add_sp_imm(&mut self, rd: Reg, imm: u16) -> Result<(), AssembleError> {
        if !rd.is_low() || imm % 4 != 0 || imm > 1020 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0xA800 | (u16::from(rd.number()) << 8) | (imm / 4));
        Ok(())
    }

    /// `ADD SP, SP, #imm` -- raise the stack pointer (release a frame). 16-bit
    /// encoding T2 (A6.7.4); `imm` a multiple of 4 in 0..=508.
    pub fn add_sp(&mut self, imm: u16) -> Result<(), AssembleError> {
        if imm % 4 != 0 || imm > 508 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.stack_op(-i64::from(imm), &[]);
        self.emit_u16(0xB000 | (imm / 4));
        self.end_stack_op();
        Ok(())
    }

    /// `ADD Rdm, SP, Rdm` -- add the stack pointer into a LOW register in place. 16-bit encoding
    /// T1 of ADD (SP plus register) (A6.7.4): `0100 0100 DM 1101 Rdm` with `Rm = SP`. The
    /// big-frame slot addressing builds a byte offset in `rdm` and rebases it onto SP with this.
    pub fn add_sp_reg(&mut self, rdm: Reg) -> Result<(), AssembleError> {
        if !rdm.is_low() {
            return Err(AssembleError::UnencodableOperand);
        }
        self.emit_u16(0x4468 | u16::from(rdm.number()));
        Ok(())
    }

    /// `SUB SP, SP, #imm` -- lower the stack pointer (reserve a frame). 16-bit
    /// encoding T1 (SUB (SP minus immediate), A6.7.67); `imm` a multiple of 4 in
    /// 0..=508.
    pub fn sub_sp(&mut self, imm: u16) -> Result<(), AssembleError> {
        if imm % 4 != 0 || imm > 508 {
            return Err(AssembleError::UnencodableOperand);
        }
        self.stack_op(i64::from(imm), &[]);
        self.emit_u16(0xB080 | (imm / 4));
        self.end_stack_op();
        Ok(())
    }

    /// Reserve a frame too large for one `SUB SP,#imm` (T1 caps at 508) by chunking into
    /// consecutive 508-byte-max decrements. `imm` a multiple of 4. Thumb-1 SP-relative
    /// slot loads/stores reach 1020, so a spilled frame stays within that; this only
    /// spans the 508..=1020 gap the single instruction cannot.
    pub fn sub_sp_far(&mut self, imm: u16) -> Result<(), AssembleError> {
        if imm % 4 != 0 {
            return Err(AssembleError::UnencodableOperand);
        }
        let mut left = imm;
        while left > 508 {
            self.sub_sp(508)?;
            left -= 508;
        }
        if left > 0 {
            self.sub_sp(left)?;
        }
        Ok(())
    }

    /// Release a frame reserved by [`Encoder::sub_sp_far`] -- the `ADD SP,#imm` counterpart,
    /// chunked the same way.
    pub fn add_sp_far(&mut self, imm: u16) -> Result<(), AssembleError> {
        if imm % 4 != 0 {
            return Err(AssembleError::UnencodableOperand);
        }
        let mut left = imm;
        while left > 508 {
            self.add_sp(508)?;
            left -= 508;
        }
        if left > 0 {
            self.add_sp(left)?;
        }
        Ok(())
    }

    /// `BKPT #imm8` -- breakpoint. With `imm8 == 0xAB` it is the semihosting
    /// request a debugger or QEMU intercepts. 16-bit encoding T1 (A6.7.12).
    pub fn bkpt(&mut self, imm8: u8) {
        self.emit_u16(0xBE00 | u16::from(imm8));
    }

    /// `UDF #imm8` -- permanently undefined instruction, used as a trap; executing
    /// it raises an undefined-instruction fault. 16-bit encoding T1 (A6.7.26 area;
    /// the conditional-branch `cond == 0b1110` slot).
    pub fn udf(&mut self, imm8: u8) {
        self.emit_u16(0xDE00 | u16::from(imm8));
    }

    /// Emits a literal 32-bit little-endian word -- a vector-table entry, an
    /// inline constant, or a literal-pool datum.
    pub fn emit_word(&mut self, value: u32) {
        self.close_prologue();
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends raw, already-encoded bytes -- for example a separately lowered
    /// function body -- to the image.
    pub fn emit_bytes(&mut self, bytes: &[u8]) {
        self.close_prologue();
        self.bytes.extend_from_slice(bytes);
    }

    /// Pads with a `NOP` if the next emission would not be 4-byte aligned, which
    /// a literal pool requires (the PC for a literal load is `Align(PC, 4)`).
    pub fn align_to_word(&mut self) {
        while self.position() % 4 != 0 {
            if self.position() % 2 == 0 {
                self.nop();
            } else {
                self.bytes.push(0);
            }
        }
    }

    /// `LDR Rt, <label>` -- load a 32-bit word from a PC-relative literal pool
    /// entry. 16-bit encoding T1 (A6.7.27); the entry must lie ahead of the load,
    /// 4-byte aligned, within about 1 KB. The offset is resolved in
    /// [`Encoder::finish`].
    pub fn ldr_literal(&mut self, rt: Reg, target: Label) -> Result<(), AssembleError> {
        if !rt.is_low() {
            return Err(AssembleError::UnencodableOperand);
        }
        let at = self.position();
        self.fixups.push((at, RelocKind::ThumbLdrLit8, target.0));
        self.emit_u16(0x4800 | (u16::from(rt.number()) << 8));
        Ok(())
    }

    /// `ADR Rd, <label>` -- form the PC-relative address of a label (`ADD Rd, PC, #imm`).
    /// 16-bit encoding T1 (A6.7.7); the label must lie ahead, 4-byte aligned, within about
    /// 1 KB. Resolved in [`Encoder::finish`], reusing the literal-pool relocation -- `ADR`
    /// and a literal `LDR` share the PC-relative form, differing only in the opcode bits.
    pub fn adr(&mut self, rd: Reg, target: Label) -> Result<(), AssembleError> {
        if !rd.is_low() {
            return Err(AssembleError::UnencodableOperand);
        }
        let at = self.position();
        self.fixups.push((at, RelocKind::ThumbLdrLit8, target.0));
        self.emit_u16(0xA000 | (u16::from(rd.number()) << 8));
        Ok(())
    }

    /// `B <label>` -- unconditional branch to a bound label. 16-bit encoding T2
    /// (A6.7.10); the PC-relative offset is resolved in [`Encoder::finish`],
    /// reaching about +/-2 KB ([`AssembleError::BranchOutOfRange`] otherwise).
    pub fn b(&mut self, target: Label) {
        let at = self.position();
        self.fixups.push((at, RelocKind::ThumbBranch11, target.0));
        self.emit_u16(0xE000);
    }

    /// `B<cond> <label>` -- conditional branch to a bound label. 16-bit encoding
    /// T1 (A6.7.10); reach about +/-256 bytes. The condition occupies bits 11..8
    /// and the offset is resolved in [`Encoder::finish`].
    pub fn b_cond(&mut self, cond: Cond, target: Label) {
        let at = self.position();
        self.fixups
            .push((at, RelocKind::ThumbBranchCond8, target.0));
        self.emit_u16(0xD000 | (u16::from(cond.encoding()) << 8));
    }

    /// `BL <label>` -- branch with link (a call to a bound label). 32-bit encoding
    /// T1 (A6.7.13); the J1/J2-swizzled, PC-relative offset (reach about +/-16 MB)
    /// is resolved in [`Encoder::finish`].
    pub fn bl(&mut self, target: Label) {
        let at = self.position();
        self.fixups.push((at, RelocKind::ThumbCall, target.0));
        self.emit_thumb32(0xF000, 0xD000);
    }

    /// `BL <external symbol>` -- a call (32-bit `BL`, encoding T1) to a symbol defined elsewhere,
    /// recorded as a [`Reloc`] ([`RelocKind::ThumbCall`]) for the link step rather than resolved
    /// here. The placeholder halfwords are overwritten by the linker (`R_ARM_THM_CALL`), so an
    /// object emitter (`arm32::lower_object`) uses this for a cross-object/intra-module call it wants
    /// the linker to see -- the BL twin of [`Encoder::data_word_symbol`].
    pub fn bl_symbol(&mut self, symbol: u32) {
        let at = self.position();
        self.relocs.push(Reloc {
            at,
            kind: RelocKind::ThumbCall,
            symbol,
            addend: 0,
        });
        self.emit_thumb32(0xF000, 0xD000);
    }

    /// `BLX Rm` -- branch with link and exchange to the address in `Rm` (an
    /// indirect call). 16-bit encoding T1 (A6.7.14).
    pub fn blx(&mut self, rm: Reg) {
        self.emit_u16(0x4780 | (u16::from(rm.number()) << 3));
    }

    /// Emits a 32-bit data word holding the address of `label`, to be patched in
    /// [`Encoder::finish`].
    pub fn data_word(&mut self, label: Label) {
        let at = self.position();
        self.fixups.push((at, RelocKind::Abs32, label.0));
        self.bytes.extend_from_slice(&[0; 4]);
    }

    /// Emits a 32-bit data word holding `to`'s offset minus `from`'s -- a placement-invariant relative
    /// reference, patched in [`Encoder::finish`]. A vtable entry uses this (the method's address
    /// relative to its type descriptor) so dispatch is correct wherever the image is loaded.
    pub fn data_word_diff(&mut self, from: Label, to: Label) {
        let at = self.position();
        self.diffs.push((at, from.0, to.0));
        self.bytes.extend_from_slice(&[0; 4]);
    }

    /// Emits a 32-bit data word referring to an external `symbol`, recorded as a
    /// [`Reloc`] for the link step.
    pub fn data_word_symbol(&mut self, symbol: u32) {
        self.data_word_symbol_addend(symbol, 0);
    }

    /// As [`Encoder::data_word_symbol`], but with an explicit `addend` -- for a reference whose target
    /// is a fixed distance INTO the named symbol. A descriptor reference needs it: the symbol spans
    /// the vtable and the words follow, so a reference to the WORDS of a descriptor this object does
    /// not lay locally must carry the owner's vtable span itself.
    pub fn data_word_symbol_addend(&mut self, symbol: u32, addend: i32) {
        let at = self.position();
        self.relocs.push(Reloc {
            at,
            kind: RelocKind::Abs32,
            symbol,
            addend,
        });
        self.bytes.extend_from_slice(&[0; 4]);
    }

    /// As [`Encoder::data_word_symbol_addend`], but the word does NOT KEEP its target
    /// ([`RelocKind::Abs32IfKept`]): the link writes `symbol + addend` when something else keeps
    /// `symbol`, and 0 when nothing does. A type descriptor's `Type` object names the class `Type`
    /// objects dispatch as through this word, so a program that never makes a `Type` object does not
    /// keep that class, its base classes and their tables for the word's sake.
    pub fn data_word_symbol_addend_if_kept(&mut self, symbol: u32, addend: i32) {
        let at = self.position();
        self.relocs.push(Reloc {
            at,
            kind: RelocKind::Abs32IfKept,
            symbol,
            addend,
        });
        self.bytes.extend_from_slice(&[0; 4]);
    }

    /// Emits a 32-bit data word holding `symbol + addend - here` -- a linker-resolved relative reference
    /// ([`RelocKind::RelDesc32`]). Unlike [`Encoder::data_word_diff`] (baked at [`Encoder::finish`], so
    /// wrong once `--gc-sections` re-lays-out the object) the offset is a real relocation the linker
    /// applies to the FINAL layout. A vtable slot uses it to point at a method relative to its type
    /// descriptor, with `addend` = the slot's fixed distance from that descriptor, so the stored value
    /// resolves to `method_entry - type_desc` wherever the two land.
    pub fn data_word_symbol_reldesc(&mut self, symbol: u32, addend: i32) {
        let at = self.position();
        self.relocs.push(Reloc {
            at,
            kind: RelocKind::RelDesc32,
            symbol,
            addend,
        });
        self.bytes.extend_from_slice(&[0; 4]);
    }

    /// Emits a 4-byte literal-pool word bound to `label` and holding `value`, marked ISLANDABLE: if
    /// `label` ends up beyond the ~1 KB reach of its PC-relative `ldr`, [`Encoder::finish`] moves a
    /// copy of the word into a nearer branch-over island and re-points the load. This is the bind +
    /// [`Encoder::emit_word`] a literal pool already does, plus the islandability record -- so a
    /// large function's early loads still reach their constants instead of hard-erroring.
    pub fn pool_word(&mut self, label: Label, value: u32) {
        self.bind_label(label);
        self.mark_pool_literal(label);
        self.emit_word(value);
    }

    /// Like [`Encoder::pool_word`] but the word holds the address of an external `symbol` (an
    /// `Abs32` reloc the link step fills), for a function-pointer or type-descriptor pool entry. The
    /// word is islandable too; islanding replicates the relocation onto the relocated copy.
    pub fn pool_word_symbol(&mut self, label: Label, symbol: u32) {
        self.pool_word_symbol_addend(label, symbol, 0);
    }

    /// Like [`Encoder::pool_word_symbol`] but the word resolves to `symbol + addend` -- a static
    /// field's slot within its assembly's region symbol, or any other offset-from-symbol datum.
    /// Islanding copies the whole relocation, addend included.
    pub fn pool_word_symbol_addend(&mut self, label: Label, symbol: u32, addend: i32) {
        self.bind_label(label);
        self.mark_pool_literal(label);
        let at = self.position();
        self.relocs.push(Reloc {
            at,
            kind: RelocKind::Abs32,
            symbol,
            addend,
        });
        self.bytes.extend_from_slice(&[0; 4]);
    }

    /// Records that `label` names an islandable literal-pool word (see [`Encoder::pool_word`]).
    fn mark_pool_literal(&mut self, label: Label) {
        let index = label.0 as usize;
        if self.pool_literals.len() <= index {
            self.pool_literals.resize(index + 1, false);
        }
        self.pool_literals[index] = true;
    }

    /// Whether the label with id `label_id` names an islandable literal-pool word.
    fn is_pool_literal(&self, label_id: u32) -> bool {
        self.pool_literals.get(label_id as usize).copied().unwrap_or(false)
    }

    /// Marks `label` as the start of a self-contained data BLOB of `len` bytes -- a string laid at
    /// its function's end -- making it islandable BY COPY: on a Mainline target, if a (widened)
    /// `adr` to it still lands beyond `ADR.W`'s +/-4 KB reach, [`Encoder::finish`] moves a copy of
    /// the whole blob into a branch-over island beside the `adr` and re-points the label (see
    /// [`Encoder::island_far_blob`]). Call after the blob's bytes are emitted, once `len` is known.
    /// An unmarked `adr` target -- a type descriptor, whose interior labels and diffs a byte copy
    /// would not carry -- is never copied and still hard-errors out of reach.
    pub fn mark_blob(&mut self, label: Label, len: u32) {
        self.mark_blob_with_prefix(label, 0, len);
    }

    /// As [`Encoder::mark_blob`], but the blob carries `prefix` bytes laid BEFORE the label that must
    /// travel with it when it is islanded.
    ///
    /// A string blob's object header is such a prefix: `[obj - 4]` holds the type descriptor, and the
    /// label is bound at the payload (the unit-count word) because that is the pointer `ldstr` hands
    /// out. Islanding a blob by copying only `[label, label + len)` would leave the copy's `-4` word
    /// as whatever preceded it in the island -- a descriptor read from a branch instruction. The
    /// prefix travels, and its relocations travel with it.
    pub fn mark_blob_with_prefix(&mut self, label: Label, prefix: u32, len: u32) {
        self.blobs.push((label.0, prefix, len));
    }

    /// Inserts `insert` bytes at byte offset `at`, shifting every later reference -- any bound
    /// label, fixup, relocation, or diff at offset >= `at` -- forward by `insert.len()`. The shared
    /// building block for growing the image mid-stream: branch relaxation splices a halfword-pair,
    /// literal islanding splices a branch-over datum, and both must move everything after the seam.
    fn splice_in(&mut self, at: u32, insert: &[u8]) {
        let grow = insert.len() as u32;
        let pos = at as usize;
        self.bytes.splice(pos..pos, insert.iter().copied());
        for slot in self.labels.iter_mut().flatten() {
            if *slot >= at {
                *slot += grow;
            }
        }
        for (fixup_at, _, _) in &mut self.fixups {
            if *fixup_at >= at {
                *fixup_at += grow;
            }
        }
        for reloc in &mut self.relocs {
            if reloc.at >= at {
                reloc.at += grow;
            }
        }
        for (diff_at, _, _) in &mut self.diffs {
            if *diff_at >= at {
                *diff_at += grow;
            }
        }
    }

    /// Runs branch relaxation and literal-pool islanding to a joint fixpoint before the fixups are
    /// resolved. Each grows the image -- a widened conditional branch splices a halfword-pair, an
    /// islanded literal splices a branch-over datum -- which shifts later references and can push
    /// another branch or load out of reach, so the steps co-iterate until nothing must move. Each
    /// conditional branch widens at most once (it then has the wider reach), each pool word islands
    /// at most once (its copy then sits a few bytes from the load), and each far blob islands at
    /// most once per referencing `adr` (its copy then sits beside the `ADR.W`), so this terminates.
    ///
    /// # One stretch at a time, in the order of one change at a time
    ///
    /// The fixpoint is the one [`Encoder::relax_one`] steps towards: relax the first out-of-reach
    /// reference of the first kind that has one, then look again from the top. Run over a whole
    /// object, that rescans every fixup and shifts every later label, fixup and relocation for each
    /// single change, so its cost grows with the square of the object's size.
    ///
    /// A change moves only what lies past it, and moves all of that alike, so it can push a
    /// reference out of reach only if the reference spans the change. The image therefore falls
    /// into stretches: runs of bytes, each covering the span of every reference in it, that no
    /// reference crosses. Nothing that happens in one stretch changes whether a reference in another
    /// is in reach, so each stretch relaxes on its own copy of its bytes, by the same rule and in
    /// the same order, at the cost of its own size per change.
    ///
    /// What the stretches cannot decide alone is the order of what their changes append -- the
    /// labels they mint, the relocations their islands copy, the fixups and veneers they add -- and
    /// that order reaches the caller, because the relocations come out in it. So each stretch
    /// records its steps, and the steps of all stretches are merged in the order the whole-image
    /// loop takes them: an earlier kind of relaxation first, then the earlier fixup. The image is
    /// then rebuilt once. The result is the whole-image loop's, byte for byte and in every list.
    ///
    /// An encoder the stretches cannot reproduce exactly -- a relaxable reference to an unbound
    /// label, or a step that fails -- is relaxed one change at a time over the whole image instead,
    /// so its error is the one that loop meets first.
    fn relax(&mut self) -> Result<(), AssembleError> {
        if self.relax_by_stretch() {
            return Ok(());
        }
        while self.relax_one()?.is_some() {}
        Ok(())
    }

    /// One step towards the fixpoint [`Encoder::relax`] reaches: relaxes the first out-of-reach
    /// reference of the first [`Relaxation`] kind that has one. Returns that kind and the index the
    /// relaxed fixup had, or `None` once every reference is in reach.
    fn relax_one(&mut self) -> Result<Option<(Relaxation, usize)>, AssembleError> {
        if let Some(index) = self.widen_far_conditional_branch()? {
            return Ok(Some((Relaxation::ConditionalBranch, index)));
        }
        let branch = if self.wide {
            self.widen_far_unconditional_branch()?
        } else {
            self.veneer_far_unconditional_branch()?
        };
        if let Some(index) = branch {
            return Ok(Some((Relaxation::Branch, index)));
        }
        let adr = if self.wide {
            self.widen_far_adr()?
        } else {
            self.veneer_far_adr()?
        };
        if let Some(index) = adr {
            return Ok(Some((Relaxation::Adr, index)));
        }
        if self.wide
            && let Some(index) = self.island_far_blob()?
        {
            return Ok(Some((Relaxation::BlobIsland, index)));
        }
        Ok(self
            .island_far_literal()?
            .map(|index| (Relaxation::LiteralIsland, index)))
    }

    /// Relaxes the image stretch by stretch, as [`Encoder::relax`] describes, and returns `true`;
    /// or returns `false`, having changed nothing, when the stretches cannot reproduce the
    /// whole-image loop exactly.
    fn relax_by_stretch(&mut self) -> bool {
        let Some(stretches) = self.independent_stretches() else {
            return false;
        };
        let mut runs = self.stretch_runs(&stretches);
        for run in &mut runs {
            if !run.replay() {
                return false;
            }
        }
        runs.retain(|run| !run.steps.is_empty());
        if !runs.is_empty() {
            self.merge_stretch_runs(&runs);
        }
        true
    }

    /// The stretches [`Encoder::relax`] relaxes apart, in ascending order. Each covers, widened out
    /// to whole words, the site and target of every reference in it that relaxation can change,
    /// the pool word or blob such a reference's island would copy, and the four bytes past its site
    /// that its relaxations splice at. `None` when such a reference names an unbound label.
    fn independent_stretches(&self) -> Option<Vec<Stretch>> {
        let mut blobs = self.blobs.clone();
        blobs.sort_unstable_by_key(|&(label, ..)| label);
        let mut spans = Vec::new();
        for &(at, kind, label_id) in &self.fixups {
            if !relaxable(kind) {
                continue;
            }
            let target = self.labels.get(label_id as usize).copied().flatten()?;
            let (mut first, mut last) = (at.min(target), at.max(target));
            if matches!(kind, RelocKind::ThumbLdrLit8 | RelocKind::ThumbAdrWide) {
                let from = blobs.partition_point(|&(label, ..)| label < label_id);
                for &(_, prefix, len) in blobs[from..].iter().take_while(|&&(label, ..)| label == label_id) {
                    first = first.min(target.saturating_sub(prefix));
                    last = last.max(target.saturating_add(len));
                }
                if self.is_pool_literal(label_id) {
                    last = last.max(target.saturating_add(4));
                }
            }
            spans.push(Stretch {
                start: first & !3,
                end: last.saturating_add(4 + 3) & !3,
            });
        }
        spans.sort_unstable_by_key(|span| span.start);
        let mut stretches: Vec<Stretch> = Vec::new();
        for span in spans {
            match stretches.last_mut() {
                Some(last) if span.start <= last.end => last.end = last.end.max(span.end),
                _ => stretches.push(span),
            }
        }
        Some(stretches)
    }

    /// Copies each stretch into an encoder of its own, with positions relative to the stretch's
    /// start: its bytes, the labels bound in it, the relaxable fixups sited in it, the relocations
    /// in it, and its blobs and pool words. A fixup or diff sited there that relaxation does not
    /// rewrite is followed by a label bound at its site, so its final position can be read back.
    fn stretch_runs(&self, stretches: &[Stretch]) -> Vec<StretchRun> {
        let containing = |position: u32| -> Option<usize> {
            let after = stretches.partition_point(|stretch| stretch.start <= position);
            after.checked_sub(1).filter(|&i| position < stretches[i].end)
        };
        let length = self.bytes.len() as u32;
        let mut runs: Vec<StretchRun> = stretches
            .iter()
            .map(|&stretch| {
                let mut encoder = Encoder::new();
                encoder.wide = self.wide;
                encoder.bytes = self.bytes[stretch.start as usize..stretch.end.min(length) as usize].to_vec();
                StretchRun {
                    stretch,
                    encoder,
                    copied_labels: Vec::new(),
                    minted_from: 0,
                    members: Vec::new(),
                    origins: Vec::new(),
                    created: 0,
                    copied_relocs: Vec::new(),
                    followed_fixups: Vec::new(),
                    followed_diffs: Vec::new(),
                    steps: Vec::new(),
                }
            })
            .collect();
        let mut local = alloc::vec![u32::MAX; self.labels.len()];
        for (id, label) in self.labels.iter().enumerate() {
            if let Some(position) = *label
                && let Some(i) = containing(position)
            {
                let run = &mut runs[i];
                local[id] = run.copied_labels.len() as u32;
                run.copied_labels.push(id as u32);
                run.encoder.labels.push(Some(position - run.stretch.start));
                run.encoder.pool_literals.push(self.is_pool_literal(id as u32));
            }
        }
        for (index, &(at, kind, label_id)) in self.fixups.iter().enumerate() {
            let Some(i) = containing(at) else { continue };
            let run = &mut runs[i];
            let site = at - run.stretch.start;
            if relaxable(kind) {
                run.encoder.fixups.push((site, kind, local[label_id as usize]));
                run.members.push(index as u32);
                run.origins.push(FixupOrigin::Recorded(index as u32));
            } else {
                run.followed_fixups.push((index as u32, run.encoder.labels.len() as u32));
                run.encoder.labels.push(Some(site));
            }
        }
        for (index, &(at, ..)) in self.diffs.iter().enumerate() {
            if let Some(i) = containing(at) {
                let run = &mut runs[i];
                run.followed_diffs.push((index as u32, run.encoder.labels.len() as u32));
                run.encoder.labels.push(Some(at - run.stretch.start));
            }
        }
        for (index, reloc) in self.relocs.iter().enumerate() {
            if let Some(i) = containing(reloc.at) {
                let run = &mut runs[i];
                run.copied_relocs.push(index as u32);
                run.encoder.relocs.push(Reloc {
                    at: reloc.at - run.stretch.start,
                    ..*reloc
                });
            }
        }
        for &(label_id, prefix, len) in &self.blobs {
            if let Some(position) = self.labels.get(label_id as usize).copied().flatten()
                && let Some(i) = containing(position)
            {
                runs[i].encoder.blobs.push((local[label_id as usize], prefix, len));
            }
        }
        for run in &mut runs {
            run.minted_from = run.encoder.labels.len() as u32;
        }
        runs
    }

    /// Merges the stretches' relaxations into this encoder (see [`Encoder::relax`]): their steps in
    /// the whole-image loop's order, which numbers the labels they minted and orders the
    /// relocations, fixups and veneers they appended; then every position; then the bytes, rebuilt
    /// once.
    fn merge_stretch_runs(&mut self, runs: &[StretchRun]) {
        let mut minted: Vec<Vec<u32>> = runs.iter().map(|_| Vec::new()).collect();
        let mut created_rank: Vec<Vec<u32>> = runs.iter().map(|_| Vec::new()).collect();
        let mut carried: Vec<(usize, u32)> = Vec::new();
        let mut created_order: Vec<(usize, u32)> = Vec::new();
        let mut veneer_order: Vec<(usize, u32)> = Vec::new();
        let mut next_label = self.labels.len() as u32;
        let mut next_rank = 0u32;
        let order = |i: usize, step: &StretchStep, created_rank: &[Vec<u32>]| match step.fixup {
            FixupOrigin::Recorded(index) => (step.relaxation, false, index, i),
            FixupOrigin::Created(number) => (step.relaxation, true, created_rank[i][number as usize], i),
        };
        let mut queue: alloc::collections::BTreeSet<(Relaxation, bool, u32, usize)> = runs
            .iter()
            .enumerate()
            .map(|(i, run)| order(i, &run.steps[0], &created_rank))
            .collect();
        let mut taken = alloc::vec![0usize; runs.len()];
        while let Some((.., i)) = queue.pop_first() {
            let run = &runs[i];
            let step = run.steps[taken[i]];
            let (labels, relocs, veneers, created) = match taken[i].checked_sub(1) {
                Some(previous) => {
                    let previous = run.steps[previous];
                    (previous.labels, previous.relocs, previous.veneers, previous.created)
                }
                None => (run.minted_from, run.copied_relocs.len() as u32, 0, 0),
            };
            for _ in labels..step.labels {
                minted[i].push(next_label);
                next_label += 1;
            }
            carried.extend((relocs..step.relocs).map(|local| (i, local)));
            veneer_order.extend((veneers..step.veneers).map(|local| (i, local)));
            for number in created..step.created {
                created_rank[i].push(next_rank);
                next_rank += 1;
                created_order.push((i, number));
            }
            taken[i] += 1;
            if let Some(next) = run.steps.get(taken[i]) {
                queue.insert(order(i, next, &created_rank));
            }
        }

        let length = self.bytes.len() as u32;
        let mut placed = Vec::with_capacity(runs.len());
        let mut grown_before = Vec::with_capacity(runs.len() + 1);
        let mut grown = 0u32;
        for run in runs {
            placed.push(run.stretch.start + grown);
            grown_before.push(grown);
            grown += run.encoder.bytes.len() as u32 - (run.stretch.end.min(length) - run.stretch.start);
        }
        grown_before.push(grown);
        let moved = |position: u32| position + grown_before[runs.partition_point(|run| run.stretch.end <= position)];
        let global_label = |i: usize, label: u32| -> u32 {
            let run = &runs[i];
            match run.copied_labels.get(label as usize) {
                Some(&id) => id,
                None => minted[i]
                    .get(label.wrapping_sub(run.minted_from) as usize)
                    .copied()
                    .unwrap_or(u32::MAX),
            }
        };

        let mut bytes = Vec::with_capacity((length + grown) as usize);
        let mut from = 0;
        for run in runs {
            bytes.extend_from_slice(&self.bytes[from..run.stretch.start as usize]);
            bytes.extend_from_slice(&run.encoder.bytes);
            from = run.stretch.end.min(length) as usize;
        }
        bytes.extend_from_slice(&self.bytes[from..]);

        let mut labels: Vec<Option<u32>> = self.labels.iter().map(|label| label.map(moved)).collect();
        labels.resize(next_label as usize, None);
        let mut recorded: Vec<Option<(u32, RelocKind, u32)>> = self
            .fixups
            .iter()
            .map(|&(at, kind, label)| Some((moved(at), kind, label)))
            .collect();
        let mut created: Vec<Vec<Option<(u32, RelocKind, u32)>>> =
            runs.iter().map(|run| alloc::vec![None; run.created as usize]).collect();
        let mut relocs: Vec<Reloc> = self
            .relocs
            .iter()
            .map(|reloc| Reloc {
                at: moved(reloc.at),
                ..*reloc
            })
            .collect();
        let mut diffs: Vec<(u32, u32, u32)> =
            self.diffs.iter().map(|&(at, from, to)| (moved(at), from, to)).collect();
        for (i, run) in runs.iter().enumerate() {
            let start = placed[i];
            let local = &run.encoder;
            for (label, &id) in run.copied_labels.iter().enumerate() {
                labels[id as usize] = local.labels[label].map(|position| position + start);
            }
            for (k, &id) in minted[i].iter().enumerate() {
                labels[id as usize] = local.labels[run.minted_from as usize + k].map(|position| position + start);
            }
            for &(index, follower) in &run.followed_fixups {
                if let (Some(fixup), Some(position)) = (&mut recorded[index as usize], local.labels[follower as usize]) {
                    fixup.0 = position + start;
                }
            }
            for &(index, follower) in &run.followed_diffs {
                if let Some(position) = local.labels[follower as usize] {
                    diffs[index as usize].0 = position + start;
                }
            }
            for &index in &run.members {
                recorded[index as usize] = None;
            }
            for (&(at, kind, label), &origin) in local.fixups.iter().zip(&run.origins) {
                let fixup = Some((at + start, kind, global_label(i, label)));
                match origin {
                    FixupOrigin::Recorded(index) => recorded[index as usize] = fixup,
                    FixupOrigin::Created(number) => created[i][number as usize] = fixup,
                }
            }
            for (k, &index) in run.copied_relocs.iter().enumerate() {
                relocs[index as usize].at = local.relocs[k].at + start;
            }
        }
        relocs.extend(carried.iter().map(|&(i, k)| {
            let reloc = runs[i].encoder.relocs[k as usize];
            Reloc {
                at: reloc.at + placed[i],
                ..reloc
            }
        }));
        let mut fixups: Vec<(u32, RelocKind, u32)> = recorded.into_iter().flatten().collect();
        fixups.extend(created_order.iter().filter_map(|&(i, number)| created[i][number as usize]));
        let veneers: Vec<(u32, u32, u32, bool)> = veneer_order
            .iter()
            .map(|&(i, k)| {
                let (word, add, target, thumb) = runs[i].encoder.veneers[k as usize];
                (global_label(i, word), global_label(i, add), global_label(i, target), thumb)
            })
            .collect();
        self.bytes = bytes;
        self.labels = labels;
        self.fixups = fixups;
        self.relocs = relocs;
        self.diffs = diffs;
        self.veneers.extend(veneers);
    }

    /// Grows the first far unconditional branch (`ThumbBranch11`, its +/-2 KB reach exceeded) into a
    /// 32-bit `B.W` (+/-16 MB) -- a Mainline-only relaxation. Splices the second halfword and re-kinds
    /// the fixup, and returns its index; the caller re-checks from the top because the spliced
    /// halfword shifts later refs. (An ARMv6-M target, which has no wide branch, would instead need a
    /// literal-pool veneer.)
    fn widen_far_unconditional_branch(&mut self) -> Result<Option<usize>, AssembleError> {
        for idx in 0..self.fixups.len() {
            let (at, kind, label_id) = self.fixups[idx];
            if kind != RelocKind::ThumbBranch11 {
                continue;
            }
            let target = match self.labels.get(label_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(label_id))),
            };
            let offset = i64::from(target) - (i64::from(at) + 4);
            if (-2048..=2046).contains(&offset) && offset % 2 == 0 {
                continue;
            }
            self.splice_in(at + 2, &[0x00, 0x00, 0x00, 0xBF]);
            self.fixups[idx].1 = RelocKind::ThumbBranch24;
            return Ok(Some(idx));
        }
        Ok(None)
    }

    /// Splices a literal-pool-indirect veneer in place of the first far unconditional branch
    /// (`ThumbBranch11`, its +/-2 KB reach exceeded) on a Baseline (v6-M) target -- the ARMv6-M
    /// answer where [`Encoder::widen_far_unconditional_branch`] would emit `B.W` on a Mainline part.
    /// The M0/M0+ class has no wide branch, so the branch is realized as a computed indirect jump:
    ///
    /// ```text
    ///     sub  sp, #4        ; reserve a slot for the target address    (overwrites the 16-bit `B`)
    ///     push {r0}          ; save r0 -- the veneer clobbers NO register
    ///     ldr  r0, [pc, #k]  ; r0 = the PC-relative, Thumb-tagged delta word below
    ///     add  r0, pc        ; r0 = target | 1  (PC here is this instruction + 4)
    ///     str  r0, [sp, #4]  ; park the target in the reserved slot
    ///     pop  {r0}          ; restore r0
    ///     pop  {pc}          ; branch to the target (POP {PC} interworks on bit 0)
    ///     .align 4 ; .word delta
    /// ```
    ///
    /// Only the scratch stack is touched and it is left exactly as found, so the veneer is valid at
    /// EVERY branch site regardless of which registers are live across it -- unlike a `bx`-through-a-
    /// register form, which would need a register the encoder cannot know is free. The delta is
    /// position-independent (a same-image relative reference, like [`Encoder::data_word_diff`]), so no
    /// link-step relocation is needed; [`Encoder::finish`] fills it once relaxation fixes the layout.
    /// Returns the index the branch's fixup had: the veneer removes it and appends its own load's.
    /// The caller re-checks from the top because the splice shifts every later reference. Each far
    /// branch veneers at most once (the `ThumbBranch11` fixup is removed and the veneer's own `ldr`
    /// sits a few bytes from its word), so the fixpoint terminates.
    fn veneer_far_unconditional_branch(&mut self) -> Result<Option<usize>, AssembleError> {
        for idx in 0..self.fixups.len() {
            let (at, kind, label_id) = self.fixups[idx];
            if kind != RelocKind::ThumbBranch11 {
                continue;
            }
            let target = match self.labels.get(label_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(label_id))),
            };
            let offset = i64::from(target) - (i64::from(at) + 4);
            if (-2048..=2046).contains(&offset) && offset % 2 == 0 {
                continue;
            }
            self.bytes[at as usize..at as usize + 2].copy_from_slice(&0xB081u16.to_le_bytes());
            let mut rest = Vec::with_capacity(20);
            rest.extend_from_slice(&0xB401u16.to_le_bytes());
            let ldr_site = at + 2 + rest.len() as u32;
            rest.extend_from_slice(&0x4800u16.to_le_bytes());
            let add_site = at + 2 + rest.len() as u32;
            rest.extend_from_slice(&0x4478u16.to_le_bytes());
            rest.extend_from_slice(&0x9001u16.to_le_bytes());
            rest.extend_from_slice(&0xBC01u16.to_le_bytes());
            rest.extend_from_slice(&0xBD00u16.to_le_bytes());
            let word_pad = (4 - ((at + 2 + rest.len() as u32) & 3)) & 3;
            rest.resize(rest.len() + word_pad as usize, 0);
            let word_site = at + 2 + rest.len() as u32;
            rest.extend_from_slice(&0u32.to_le_bytes());
            let trailing = (4 - (rest.len() as u32 & 3)) & 3;
            rest.resize(rest.len() + trailing as usize, 0);
            self.splice_in(at + 2, &rest);
            self.fixups.remove(idx);
            let word_label = self.new_label();
            let add_label = self.new_label();
            self.labels[word_label.0 as usize] = Some(word_site);
            self.labels[add_label.0 as usize] = Some(add_site);
            self.fixups.push((ldr_site, RelocKind::ThumbLdrLit8, word_label.0));
            self.veneers.push((word_label.0, add_label.0, label_id, true));
            return Ok(Some(idx));
        }
        Ok(None)
    }

    /// Splices a literal-pool veneer in place of the first far `adr` (a `ThumbLdrLit8` fixup whose
    /// instruction is a 16-bit `ADR`, its ~1 KB reach exceeded) on a Baseline (v6-M) target -- the
    /// non-wide answer where [`Encoder::widen_far_adr`] would emit `ADR.W` (and beyond +/-4 KB,
    /// [`Encoder::island_far_blob`] a copy) on a Mainline part. Configure's `throw new
    /// ArgumentException("...")` lays its string at the method end; from a big body that `adr` is far.
    ///
    /// ```text
    ///     ldr  Rd, [pc, #k]  ; overwrites the 16-bit `ADR` -- SAME size, so no register is disturbed
    ///     add  Rd, pc        ; Rd = the datum's address (PC here is this instruction + 4)
    ///     .align 4 ; .word delta
    /// ```
    ///
    /// `Rd` is the `adr`'s own destination -- the value it defines -- so it is free scratch and the
    /// veneer needs no save/restore (unlike the branch veneer). Unlike `ADR.W`'s +/-4 KB the computed
    /// address has unbounded reach, so no blob copy is needed. The `adr` FALLS THROUGH (it is not a
    /// branch), so the delta word cannot sit in the instruction stream: a short `b over` skips it,
    /// exactly as [`Encoder::island_far_literal`] skips its copied datum. Returns the `adr`'s fixup
    /// index.
    fn veneer_far_adr(&mut self) -> Result<Option<usize>, AssembleError> {
        for idx in 0..self.fixups.len() {
            let (at, kind, label_id) = self.fixups[idx];
            if kind != RelocKind::ThumbLdrLit8 {
                continue;
            }
            let hw = self
                .bytes
                .get(at as usize..at as usize + 2)
                .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
            if hw & 0xF800 != 0xA000 {
                continue;
            }
            let target = match self.labels.get(label_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(label_id))),
            };
            let pc = (at + 4) & !3u32;
            if target >= pc && target - pc <= 1020 && (target - pc) % 4 == 0 {
                continue;
            }
            let rd = (hw >> 8) & 7;
            self.bytes[at as usize..at as usize + 2]
                .copy_from_slice(&(0x4800 | (rd << 8)).to_le_bytes());
            let mut rest = Vec::with_capacity(12);
            let add_site = at + 2 + rest.len() as u32;
            rest.extend_from_slice(&(0x4478 | rd).to_le_bytes());
            let b_site = at + 2 + rest.len() as u32;
            rest.extend_from_slice(&0xE000u16.to_le_bytes());
            let word_pad = (4 - ((at + 2 + rest.len() as u32) & 3)) & 3;
            rest.resize(rest.len() + word_pad as usize, 0);
            let word_site = at + 2 + rest.len() as u32;
            rest.extend_from_slice(&0u32.to_le_bytes());
            let trailing = (4 - (rest.len() as u32 & 3)) & 3;
            rest.resize(rest.len() + trailing as usize, 0);
            let over = at + 2 + rest.len() as u32;
            self.splice_in(at + 2, &rest);
            let word_label = self.new_label();
            self.labels[word_label.0 as usize] = Some(word_site);
            let add_label = self.new_label();
            self.labels[add_label.0 as usize] = Some(add_site);
            let over_label = self.new_label();
            self.labels[over_label.0 as usize] = Some(over);
            self.fixups[idx].2 = word_label.0;
            self.fixups.push((b_site, RelocKind::ThumbBranch11, over_label.0));
            self.veneers.push((word_label.0, add_label.0, label_id, false));
            return Ok(Some(idx));
        }
        Ok(None)
    }

    /// Grows the first far `adr` (a `ThumbLdrLit8` fixup whose instruction is an `ADR`, its ~1 KB
    /// reach exceeded) into a 32-bit `ADR.W` (+/-4 KB) -- a Mainline-only relaxation, the alternative
    /// to blob-islanding a far string on a v6-M target. Only the `ADR` opcode (`0xA0xx`) grows here; a
    /// pool WORD (an `LDR` literal, `0x48xx`) still relocates through [`Encoder::island_far_literal`].
    /// Returns the index of the fixup it widened.
    fn widen_far_adr(&mut self) -> Result<Option<usize>, AssembleError> {
        for idx in 0..self.fixups.len() {
            let (at, kind, label_id) = self.fixups[idx];
            if kind != RelocKind::ThumbLdrLit8 {
                continue;
            }
            let is_adr = self
                .bytes
                .get(at as usize..at as usize + 2)
                .is_some_and(|b| u16::from_le_bytes([b[0], b[1]]) & 0xF800 == 0xA000);
            if !is_adr {
                continue;
            }
            let target = match self.labels.get(label_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(label_id))),
            };
            let pc = (at + 4) & !3u32;
            if target >= pc && target - pc <= 1020 && (target - pc) % 4 == 0 {
                continue;
            }
            self.splice_in(at + 2, &[0x00, 0x00, 0x00, 0xBF]);
            self.fixups[idx].1 = RelocKind::ThumbAdrWide;
            return Ok(Some(idx));
        }
        Ok(None)
    }

    /// Grows the first conditional branch whose +/-256-byte reach is exceeded into the two-halfword
    /// inverted-skip form (ARMv6-M has no wide `B<c>`): `B<!cond>` over a following `B`, which
    /// reaches +/-2 KB. Returns the index of the fixup that grew; the caller re-checks from the top
    /// because the spliced halfword shifts every later reference and can push another branch out of
    /// range.
    ///
    /// The grown form is left as the TWO ORDINARY REFERENCES it is made of -- a conditional branch
    /// to a skip label just past the pair, and a plain `ThumbBranch11` to the real target -- rather
    /// than one fused two-halfword kind. That is what lets the inner branch relax AGAIN: it is the
    /// only halfword here that can still be out of reach, and as a `ThumbBranch11` the existing
    /// v6-M veneer ([`Encoder::veneer_far_unconditional_branch`]) picks it up like any other far
    /// branch. Fused, it could not be seen by anything, which made a conditional branch past 2 KB
    /// the one reference on this target with no further tier -- and that single gap accounted for
    /// EVERY deferred method in the corpus.
    ///
    /// The emitted bytes are unchanged for a branch that already fitted: the skip label sits at
    /// `at + 6`, so the conditional's resolved immediate is 1, exactly what the fused form baked in.
    fn widen_far_conditional_branch(&mut self) -> Result<Option<usize>, AssembleError> {
        for idx in 0..self.fixups.len() {
            let (at, kind, label_id) = self.fixups[idx];
            if kind != RelocKind::ThumbBranchCond8 {
                continue;
            }
            let target = match self.labels.get(label_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(label_id))),
            };
            let offset = i64::from(target) - (i64::from(at) + 4);
            if (-256..=254).contains(&offset) && offset % 2 == 0 {
                continue;
            }
            self.splice_in(at + 2, &[0x00, 0xE0, 0x00, 0xBF]);
            let cond = self
                .bytes
                .get(at as usize..at as usize + 2)
                .map_or(0, |s| (u16::from_le_bytes([s[0], s[1]]) >> 8) & 0xF);
            if let Some(slot) = self.bytes.get_mut(at as usize..at as usize + 2) {
                slot.copy_from_slice(&(0xD000 | ((cond ^ 1) << 8)).to_le_bytes());
            }
            let skip = self.new_label();
            self.labels[skip.0 as usize] = Some(at + 6);
            self.fixups[idx].2 = skip.0;
            self.fixups
                .push((at + 2, RelocKind::ThumbBranch11, label_id));
            return Ok(Some(idx));
        }
        Ok(None)
    }

    /// Relocates the first islandable literal-pool word (see [`Encoder::pool_word`]) that lies
    /// beyond its PC-relative load's ~1 KB reach into a branch-over island placed right after the
    /// load -- a point execution reaches, from which the copy is a few bytes ahead and so back in
    /// range -- and re-points the load's label at the copy. Returns the load's fixup index.
    ///
    /// The island is `B over` (which skips the datum), word-align padding, then the 4-byte copy.
    /// The original word is left where it was as harmless dead data: no load reaches it, because
    /// its label now names the copy, and a relocation that rode on it is replicated onto the live
    /// copy while the orphaned one merely patches unread bytes. Only marked words move -- an `adr` to a
    /// string or multi-word descriptor is never split this way and still hard-errors in
    /// [`Encoder::finish`] if it is out of reach.
    fn island_far_literal(&mut self) -> Result<Option<usize>, AssembleError> {
        for idx in 0..self.fixups.len() {
            let (at, kind, label_id) = self.fixups[idx];
            if kind != RelocKind::ThumbLdrLit8 || !self.is_pool_literal(label_id) {
                continue;
            }
            let target = match self.labels.get(label_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(label_id))),
            };
            let pc = (at + 4) & !3u32;
            if target >= pc && target - pc <= 1020 {
                continue;
            }
            let word = match self.bytes.get(target as usize..target as usize + 4) {
                Some(b) => [b[0], b[1], b[2], b[3]],
                None => return Err(AssembleError::BranchOutOfRange { at, kind: RelocKind::ThumbLdrLit8 }),
            };
            let carried = self.relocs.iter().find(|r| r.at == target).copied();
            let ins = at + 2;
            let pad = (4 - ((ins + 2) & 3)) & 3;
            let mut island = Vec::with_capacity(8);
            island.extend_from_slice(&0xE000u16.to_le_bytes());
            island.resize(island.len() + pad as usize, 0);
            island.extend_from_slice(&word);
            let word_site = ins + 2 + pad;
            let trailing = (4 - (island.len() as u32 & 3)) & 3;
            island.resize(island.len() + trailing as usize, 0);
            let over = ins + island.len() as u32;
            self.splice_in(ins, &island);
            self.labels[label_id as usize] = Some(word_site);
            let over_label = self.new_label();
            self.labels[over_label.0 as usize] = Some(over);
            self.fixups.push((ins, RelocKind::ThumbBranch11, over_label.0));
            if let Some(mut r) = carried {
                r.at = word_site;
                self.relocs.push(r);
            }
            return Ok(Some(idx));
        }
        Ok(None)
    }

    /// Relocates the first marked blob (see [`Encoder::mark_blob`]) that lies beyond its widened
    /// `adr`'s +/-4 KB `ADR.W` reach into a branch-over island placed right after that `ADR.W` --
    /// the multi-byte twin of [`Encoder::island_far_literal`], and Mainline-only: it fires on a
    /// [`RelocKind::ThumbAdrWide`] fixup, which only [`Encoder::widen_far_adr`] mints (widening is
    /// tried first, so the 4-byte `ADR.W` rescues the 1 KB..4 KB band and a copy is spliced only
    /// past that). Returns the `ADR.W`'s fixup index.
    ///
    /// The island is `B over` (which skips the datum), word-align padding, the blob copy, then
    /// trailing padding to a MULTIPLE OF 4 -- the splice preserves every later `ldr [pc, #imm*4]`
    /// pool word's 4-byte alignment, exactly as [`Encoder::island_far_literal`] does. The original
    /// blob stays where it was as harmless dead data (its label now names the copy); a relocation
    /// inside its range is replicated onto the live copy at the same interior offset, while the
    /// orphaned one merely patches unread bytes. A blob longer than the skip branch's +/-2 KB reach
    /// pushes `B over` out of range; the joint fixpoint then widens that skip to `B.W` on a later
    /// pass (`wide` is always set when this fires).
    fn island_far_blob(&mut self) -> Result<Option<usize>, AssembleError> {
        for idx in 0..self.fixups.len() {
            let (at, kind, label_id) = self.fixups[idx];
            if kind != RelocKind::ThumbAdrWide {
                continue;
            }
            let (prefix, blob_len) = match self.blobs.iter().find(|(id, ..)| *id == label_id) {
                Some(&(_, prefix, len)) => (prefix, len),
                None => continue,
            };
            let target = match self.labels.get(label_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(label_id))),
            };
            let pc = i64::from((at + 4) & !3u32);
            let delta = i64::from(target) - pc;
            if (-4095..=4095).contains(&delta) {
                continue;
            }
            let from = target - prefix;
            let blob = match self.bytes.get(from as usize..(target + blob_len) as usize) {
                Some(b) => b.to_vec(),
                None => return Err(AssembleError::BranchOutOfRange { at, kind: RelocKind::ThumbAdrWide }),
            };
            let carried: Vec<Reloc> = self
                .relocs
                .iter()
                .filter(|r| r.at >= from && r.at < target + blob_len)
                .copied()
                .collect();
            let ins = at + 4;
            let pad = (4 - ((ins + 2) & 3)) & 3;
            let mut island = Vec::with_capacity(8 + blob.len());
            island.extend_from_slice(&0xE000u16.to_le_bytes());
            island.resize(island.len() + pad as usize, 0);
            let copy_site = ins + 2 + pad;
            island.extend_from_slice(&blob);
            let trailing = (4 - (island.len() as u32 & 3)) & 3;
            island.resize(island.len() + trailing as usize, 0);
            let over = ins + island.len() as u32;
            self.splice_in(ins, &island);
            self.labels[label_id as usize] = Some(copy_site + prefix);
            let over_label = self.new_label();
            self.labels[over_label.0 as usize] = Some(over);
            self.fixups.push((ins, RelocKind::ThumbBranch11, over_label.0));
            for mut r in carried {
                r.at = copy_site + (r.at - from);
                self.relocs.push(r);
            }
            return Ok(Some(idx));
        }
        Ok(None)
    }

    /// Resolves every internal label reference and returns the finished image
    /// plus the external relocations the link step must still apply.
    ///
    /// The resolved value of a label is its byte offset within this image, which
    /// stands in for a load address until the AOT driver assigns sections.
    /// Returns [`AssembleError::UnboundLabel`] if any referenced label was never
    /// bound.
    pub fn finish(mut self) -> Result<Assembled, AssembleError> {
        self.relax()?;
        let branch_offset = |site: u32,
                             kind: RelocKind,
                             at: u32,
                             target: u32,
                             min: i64,
                             max: i64|
         -> Result<u16, AssembleError> {
            let offset = i64::from(target) - (i64::from(at) + 4);
            if offset % 2 != 0 || offset < min || offset > max {
                return Err(AssembleError::BranchOutOfRange { at: site, kind });
            }
            Ok((offset >> 1) as u16)
        };
        for (at, kind, label_id) in &self.fixups {
            let target = match self.labels.get(*label_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(*label_id))),
            };
            let site = *at as usize;
            match kind {
                RelocKind::Abs32 => {
                    if let Some(slot) = self.bytes.get_mut(site..site + 4) {
                        slot.copy_from_slice(&target.to_le_bytes());
                    }
                }
                RelocKind::ThumbBranch11 => {
                    let imm = branch_offset(*at, RelocKind::ThumbBranch11, *at, target, -2048, 2046)?;
                    if let Some(slot) = self.bytes.get_mut(site..site + 2) {
                        slot.copy_from_slice(&(0xE000 | (imm & 0x07FF)).to_le_bytes());
                    }
                }
                RelocKind::ThumbBranchCond8 => {
                    let imm = branch_offset(*at, RelocKind::ThumbBranchCond8, *at, target, -256, 254)?;
                    if let Some(slot) = self.bytes.get_mut(site..site + 2) {
                        let base = u16::from_le_bytes([slot[0], slot[1]]) & 0xFF00;
                        slot.copy_from_slice(&(base | (imm & 0x00FF)).to_le_bytes());
                    }
                }
                RelocKind::ThumbLdrLit8 => {
                    let pc = i64::from((*at + 4) & !3u32);
                    let offset = i64::from(target) - pc;
                    if !(0..=1020).contains(&offset) || offset % 4 != 0 {
                        return Err(AssembleError::BranchOutOfRange { at: *at, kind: *kind });
                    }
                    let imm8 = (offset / 4) as u16;
                    if let Some(slot) = self.bytes.get_mut(site..site + 2) {
                        let base = u16::from_le_bytes([slot[0], slot[1]]) & 0xFF00;
                        slot.copy_from_slice(&(base | (imm8 & 0x00FF)).to_le_bytes());
                    }
                }
                RelocKind::RelDesc32 | RelocKind::Abs32IfKept => {}
                RelocKind::ThumbCall => {
                    let off = i64::from(target) - (i64::from(*at) + 4);
                    if off % 2 != 0 || !(-16_777_216..=16_777_214).contains(&off) {
                        return Err(AssembleError::BranchOutOfRange { at: *at, kind: *kind });
                    }
                    let s = ((off >> 24) & 1) as u16;
                    let i1 = ((off >> 23) & 1) as u16;
                    let i2 = ((off >> 22) & 1) as u16;
                    let imm10 = ((off >> 12) & 0x3FF) as u16;
                    let imm11 = ((off >> 1) & 0x7FF) as u16;
                    let j1 = (!(i1 ^ s)) & 1;
                    let j2 = (!(i2 ^ s)) & 1;
                    let hw1 = 0xF000 | (s << 10) | imm10;
                    let hw2 = 0xD000 | (j1 << 13) | (j2 << 11) | imm11;
                    if let Some(slot) = self.bytes.get_mut(site..site + 4) {
                        slot[0..2].copy_from_slice(&hw1.to_le_bytes());
                        slot[2..4].copy_from_slice(&hw2.to_le_bytes());
                    }
                }
                RelocKind::ThumbBranch24 => {
                    let off = i64::from(target) - (i64::from(*at) + 4);
                    if off % 2 != 0 || !(-16_777_216..=16_777_214).contains(&off) {
                        return Err(AssembleError::BranchOutOfRange { at: *at, kind: *kind });
                    }
                    let s = ((off >> 24) & 1) as u16;
                    let i1 = ((off >> 23) & 1) as u16;
                    let i2 = ((off >> 22) & 1) as u16;
                    let imm10 = ((off >> 12) & 0x3FF) as u16;
                    let imm11 = ((off >> 1) & 0x7FF) as u16;
                    let j1 = (!(i1 ^ s)) & 1;
                    let j2 = (!(i2 ^ s)) & 1;
                    let hw1 = 0xF000 | (s << 10) | imm10;
                    let hw2 = 0x9000 | (j1 << 13) | (j2 << 11) | imm11;
                    if let Some(slot) = self.bytes.get_mut(site..site + 4) {
                        slot[0..2].copy_from_slice(&hw1.to_le_bytes());
                        slot[2..4].copy_from_slice(&hw2.to_le_bytes());
                    }
                }
                RelocKind::ThumbAdrWide => {
                    let rd = self
                        .bytes
                        .get(site..site + 2)
                        .map_or(0, |b| (u16::from_le_bytes([b[0], b[1]]) >> 8) & 7);
                    let pc = i64::from((*at + 4) & !3u32);
                    let delta = i64::from(target) - pc;
                    let (add, mag) = if delta >= 0 { (true, delta) } else { (false, -delta) };
                    if !(0..=4095).contains(&mag) {
                        return Err(AssembleError::BranchOutOfRange { at: *at, kind: *kind });
                    }
                    let mag = mag as u16;
                    let i = (mag >> 11) & 1;
                    let imm3 = (mag >> 8) & 7;
                    let imm8 = mag & 0xFF;
                    let hw1 = (if add { 0xF20F } else { 0xF2AF }) | (i << 10);
                    let hw2 = (imm3 << 12) | (rd << 8) | imm8;
                    if let Some(slot) = self.bytes.get_mut(site..site + 4) {
                        slot[0..2].copy_from_slice(&hw1.to_le_bytes());
                        slot[2..4].copy_from_slice(&hw2.to_le_bytes());
                    }
                }
            }
        }
        for &(at, from_id, to_id) in &self.diffs {
            let from = match self.labels.get(from_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(from_id))),
            };
            let to = match self.labels.get(to_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(to_id))),
            };
            let diff = (to as i32).wrapping_sub(from as i32) as u32;
            let site = at as usize;
            if let Some(slot) = self.bytes.get_mut(site..site + 4) {
                slot.copy_from_slice(&diff.to_le_bytes());
            }
        }
        for &(word_id, add_id, target_id, thumb) in &self.veneers {
            let word = match self.labels.get(word_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(word_id))),
            };
            let add = match self.labels.get(add_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(add_id))),
            };
            let target = match self.labels.get(target_id as usize) {
                Some(Some(offset)) => *offset,
                _ => return Err(AssembleError::UnboundLabel(Label(target_id))),
            };
            let delta = (i64::from(target) - i64::from(add) - 4 + i64::from(thumb)) as u32;
            let site = word as usize;
            if let Some(slot) = self.bytes.get_mut(site..site + 4) {
                slot.copy_from_slice(&delta.to_le_bytes());
            }
        }
        Ok(Assembled {
            bytes: self.bytes,
            relocs: self.relocs,
            labels: self.labels,
        })
    }

    /// Lays the image out exactly as [`Encoder::finish`] does -- running branch relaxation and literal
    /// islanding to a joint fixpoint -- then returns each requested label's POST-RELAXATION byte offset
    /// (`None` for a never-bound label), WITHOUT resolving fixups. `finish` consumes the encoder and, on
    /// [`AssembleError::BranchOutOfRange`], reports only the failing site's post-relaxation byte offset; a
    /// caller that must map that site back to a bound region -- e.g. the function whose body owns an
    /// unencodable instruction, to stub it and rebuild the object -- clones the encoder first and reads
    /// true offsets here against the SAME layout `finish` computes (relaxation is deterministic). A
    /// relaxation error (rare: an unreadable marked pool word) surfaces here just as it would in `finish`.
    pub fn relaxed_positions(mut self, labels: &[Label]) -> Result<Vec<Option<u32>>, AssembleError> {
        self.relax()?;
        Ok(labels
            .iter()
            .map(|l| self.labels.get(l.0 as usize).copied().flatten())
            .collect())
    }
}

/// Whether relaxation can change a reference of this kind.
fn relaxable(kind: RelocKind) -> bool {
    matches!(
        kind,
        RelocKind::ThumbBranchCond8 | RelocKind::ThumbBranch11 | RelocKind::ThumbLdrLit8 | RelocKind::ThumbAdrWide
    )
}

/// The relaxations [`Encoder::relax_one`] applies, in the order it tries them: while any reference
/// needs an earlier kind, that kind goes first, wherever in the image the reference is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Relaxation {
    /// A conditional branch grows into an inverted skip over an unconditional branch.
    ConditionalBranch,
    /// An unconditional branch widens to `B.W`, or on a Baseline target is replaced by a veneer.
    Branch,
    /// An `adr` widens to `ADR.W`, or on a Baseline target is replaced by a veneer.
    Adr,
    /// A marked blob is copied into an island beside its `ADR.W`.
    BlobIsland,
    /// A literal-pool word is copied into an island beside its load.
    LiteralIsland,
}

/// Where a fixup came from, which is how the whole-image relaxation loop orders its fixups: every
/// fixup recorded before relaxation, by index, then every fixup relaxation created, by when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FixupOrigin {
    /// The fixup at this index of the encoder being relaxed.
    Recorded(u32),
    /// The fixup a stretch's relaxation created with this number, counting within the stretch.
    Created(u32),
}

/// A run of the image, `[start, end)`, that relaxes independently of everything outside it; see
/// [`Encoder::relax`].
#[derive(Debug, Clone, Copy)]
struct Stretch {
    start: u32,
    end: u32,
}

/// One step of a stretch's relaxation: which relaxation, of which fixup, and how long the stretch
/// encoder's labels, relocations, veneers and created fixups were after it -- so that what each step
/// appended can be placed when the steps of every stretch are merged.
#[derive(Debug, Clone, Copy)]
struct StretchStep {
    relaxation: Relaxation,
    fixup: FixupOrigin,
    labels: u32,
    relocs: u32,
    veneers: u32,
    created: u32,
}

/// A stretch relaxed on its own copy of the image, with what [`Encoder::relax`] needs to merge it
/// back.
#[derive(Debug)]
struct StretchRun {
    /// The bytes it covers.
    stretch: Stretch,
    /// The stretch's own encoder: its bytes, and what lies inside it at positions relative to the
    /// stretch's start.
    encoder: Encoder,
    /// The relaxed encoder's id of each label copied in, in local id order. Local ids past these
    /// are the labels that follow fixup and diff sites, then the labels relaxation mints.
    copied_labels: Vec<u32>,
    /// The first local id relaxation mints.
    minted_from: u32,
    /// The relaxed encoder's index of each relaxable fixup copied in, in local order.
    members: Vec<u32>,
    /// Where each of the stretch encoder's fixups came from, kept parallel to them.
    origins: Vec<FixupOrigin>,
    /// How many fixups the stretch's relaxation has created.
    created: u32,
    /// The relaxed encoder's index of each relocation copied in, in local order.
    copied_relocs: Vec<u32>,
    /// Each fixup sited in the stretch that relaxation does not rewrite: its index, and the local
    /// label that follows its site.
    followed_fixups: Vec<(u32, u32)>,
    /// Each diff sited in the stretch: its index, and the local label that follows its site.
    followed_diffs: Vec<(u32, u32)>,
    /// What each step of the stretch's relaxation did, in order.
    steps: Vec<StretchStep>,
}

impl StretchRun {
    /// Relaxes the stretch to its fixpoint by the whole-image rule, recording each step. Returns
    /// `false` if a step fails, which [`Encoder::relax`] leaves to the whole-image loop to report.
    fn replay(&mut self) -> bool {
        loop {
            let (relaxation, index) = match self.encoder.relax_one() {
                Ok(Some(step)) => step,
                Ok(None) => return true,
                Err(_) => return false,
            };
            let fixup = self.origins[index];
            if relaxation == Relaxation::Branch && !self.encoder.wide {
                self.origins.remove(index);
            }
            while self.origins.len() < self.encoder.fixups.len() {
                self.origins.push(FixupOrigin::Created(self.created));
                self.created += 1;
            }
            self.steps.push(StretchStep {
                relaxation,
                fixup,
                labels: self.encoder.labels.len() as u32,
                relocs: self.encoder.relocs.len() as u32,
                veneers: self.encoder.veneers.len() as u32,
                created: self.created,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encodes one instruction and returns its bytes.
    fn one(emit: impl FnOnce(&mut Encoder)) -> Vec<u8> {
        let mut enc = Encoder::new();
        emit(&mut enc);
        enc.as_bytes().to_vec()
    }

    #[test]
    fn a_stack_store_is_held_until_a_label_or_another_instruction() {
        let mut enc = Encoder::new();
        enc.str_sp(Reg::R0, 8).unwrap();
        assert!(enc.holds_sp_slot(Reg::R0, 8));
        assert!(!enc.holds_sp_slot(Reg::R1, 8), "another register");
        assert!(!enc.holds_sp_slot(Reg::R0, 12), "another slot");
        let label = enc.new_label();
        enc.bind_label(label);
        assert!(!enc.holds_sp_slot(Reg::R0, 8), "a label bound after the store");
        enc.str_sp(Reg::R0, 8).unwrap();
        enc.movs_imm(Reg::R1, 0).unwrap();
        assert!(!enc.holds_sp_slot(Reg::R0, 8), "an instruction emitted after the store");
    }

    #[test]
    fn a_mark_keeps_the_store_held_and_moves_with_the_code() {
        let mut enc = Encoder::new();
        let far = enc.new_label();
        enc.b_cond(Cond::Ne, far);
        enc.str_sp(Reg::R0, 8).unwrap();
        let mark = enc.new_label();
        enc.bind_mark(mark);
        assert!(
            enc.holds_sp_slot(Reg::R0, 8),
            "a mark is not a branch target, so the reload after it can still be skipped"
        );
        for _ in 0..200 {
            enc.nop();
        }
        enc.bind_label(far);
        let out = enc.finish().unwrap();
        assert_eq!(out.label_position(mark), Some(8));
        assert_eq!(&out.bytes[6..8], &0x9002u16.to_le_bytes(), "the store sits before the mark");
    }

    #[test]
    fn bx_lr_is_the_canonical_return() {
        assert_eq!(one(|e| e.bx(Reg::LR)), [0x70, 0x47]);
    }

    #[test]
    fn fixed_sixteen_bit_encodings() {
        assert_eq!(one(Encoder::nop), [0x00, 0xBF]);
        assert_eq!(one(Encoder::push_lr), [0x00, 0xB5]);
        assert_eq!(one(Encoder::pop_pc), [0x00, 0xBD]);
    }

    #[test]
    fn adds_low_registers() {
        assert_eq!(
            one(|e| e.adds(Reg::R0, Reg::R1, Reg::R2).unwrap()),
            [0x88, 0x18]
        );
    }

    #[test]
    fn adds_rejects_high_registers_without_panicking() {
        let mut enc = Encoder::new();
        assert_eq!(
            enc.adds(Reg::R8, Reg::R0, Reg::R0),
            Err(AssembleError::UnencodableOperand)
        );
        assert!(
            enc.as_bytes().is_empty(),
            "a rejected encode must emit nothing"
        );
    }

    #[test]
    fn movs_immediate() {
        assert_eq!(one(|e| e.movs_imm(Reg::R0, 0x2A).unwrap()), [0x2A, 0x20]);
    }

    #[test]
    fn mov_register_allows_high() {
        assert_eq!(one(|e| e.mov_reg(Reg::R1, Reg::R8)), [0x41, 0x46]);
    }

    #[test]
    fn movs_register_low_only() {
        assert_eq!(one(|e| e.movs_reg(Reg::R2, Reg::R3).unwrap()), [0x1A, 0x00]);
    }

    #[test]
    fn adds_immediate_three_bit() {
        assert_eq!(
            one(|e| e.adds_imm3(Reg::R0, Reg::R1, 5).unwrap()),
            [0x48, 0x1D]
        );
    }

    #[test]
    fn adds_immediate_eight_bit() {
        assert_eq!(one(|e| e.adds_imm8(Reg::R3, 0x10).unwrap()), [0x10, 0x33]);
    }

    #[test]
    fn subs_immediate() {
        assert_eq!(
            one(|e| e.subs_imm3(Reg::R0, Reg::R1, 5).unwrap()),
            [0x48, 0x1F]
        );
        assert_eq!(one(|e| e.subs_imm8(Reg::R3, 0x10).unwrap()), [0x10, 0x3B]);
    }

    #[test]
    fn cmp_immediate_and_register() {
        assert_eq!(one(|e| e.cmp_imm(Reg::R4, 0xFF).unwrap()), [0xFF, 0x2C]);
        assert_eq!(one(|e| e.cmp_reg(Reg::R5, Reg::R6).unwrap()), [0xB5, 0x42]);
    }

    #[test]
    fn lsls_immediate() {
        assert_eq!(
            one(|e| e.lsls_imm(Reg::R0, Reg::R1, 3).unwrap()),
            [0xC8, 0x00]
        );
    }

    #[test]
    fn lsrs_immediate() {
        assert_eq!(
            one(|e| e.lsrs_imm(Reg::R0, Reg::R1, 3).unwrap()),
            [0xC8, 0x08]
        );
    }

    #[test]
    fn data_processing_register_group() {
        assert_eq!(one(|e| e.ands(Reg::R0, Reg::R1).unwrap()), [0x08, 0x40]);
        assert_eq!(one(|e| e.orrs(Reg::R2, Reg::R3).unwrap()), [0x1A, 0x43]);
        assert_eq!(one(|e| e.muls(Reg::R4, Reg::R5).unwrap()), [0x6C, 0x43]);
        assert_eq!(one(|e| e.mvns(Reg::R0, Reg::R1).unwrap()), [0xC8, 0x43]);
        assert_eq!(one(|e| e.lsls_reg(Reg::R2, Reg::R3).unwrap()), [0x9A, 0x40]);
        assert_eq!(one(|e| e.rsbs(Reg::R0, Reg::R1).unwrap()), [0x48, 0x42]);
    }

    #[test]
    fn load_store_register_offset() {
        assert_eq!(
            one(|e| e.ldr_imm(Reg::R0, Reg::R1, 4).unwrap()),
            [0x48, 0x68]
        );
        assert_eq!(
            one(|e| e.str_imm(Reg::R2, Reg::R3, 8).unwrap()),
            [0x9A, 0x60]
        );
    }

    #[test]
    fn load_store_sp_relative() {
        assert_eq!(one(|e| e.ldr_sp(Reg::R0, 16).unwrap()), [0x04, 0x98]);
        assert_eq!(one(|e| e.str_sp(Reg::R1, 20).unwrap()), [0x05, 0x91]);
    }

    #[test]
    fn unconditional_branch_resolves_backward() {
        let mut enc = Encoder::new();
        let target = enc.new_label();
        enc.bind_label(target);
        enc.nop();
        enc.nop();
        enc.b(target);
        let out = enc.finish().unwrap();
        assert_eq!(&out.bytes[4..6], &[0xFC, 0xE7]);
    }

    #[test]
    fn conditional_branch_resolves_backward() {
        let mut enc = Encoder::new();
        let target = enc.new_label();
        enc.bind_label(target);
        enc.nop();
        enc.nop();
        enc.b(target);
        enc.b_cond(Cond::Ne, target);
        let out = enc.finish().unwrap();
        assert_eq!(&out.bytes[4..6], &[0xFC, 0xE7]);
        assert_eq!(&out.bytes[6..8], &[0xFB, 0xD1]);
    }

    /// Reads the far-`adr` veneer at `at` (`ldr Rd,[pc,#k]; add Rd,pc; b over; .word delta`) and
    /// returns `(Rd, reconstructed datum address)`: `delta + (add_pc + 4)`, the `add` at `at + 2`. A
    /// data address, so NO Thumb bit -- the reconstruction lands on the even datum offset exactly.
    fn decode_adr_veneer(bytes: &[u8], at: usize) -> (u8, i64) {
        let hw = |o: usize| u16::from_le_bytes([bytes[o], bytes[o + 1]]);
        assert_eq!(hw(at) & 0xF800, 0x4800, "ldr Rd, [pc, #k]");
        let rd = ((hw(at) >> 8) & 7) as u8;
        assert_eq!(hw(at + 2), 0x4478 | u16::from(rd), "add Rd, pc");
        assert_eq!(hw(at + 4) & 0xF800, 0xE000, "b over (skips the delta word)");
        let k = i64::from(hw(at) & 0xFF);
        let ldr_pc = (at as i64 + 4) & !3;
        let word_at = (ldr_pc + k * 4) as usize;
        let delta = i32::from_le_bytes([
            bytes[word_at],
            bytes[word_at + 1],
            bytes[word_at + 2],
            bytes[word_at + 3],
        ]);
        (rd, i64::from(delta) + (at as i64 + 2 + 4))
    }

    #[test]
    fn a_far_adr_veneers_without_the_wide_capability() {
        let mut enc = Encoder::new();
        let target = enc.new_label();
        enc.adr(Reg::R3, target).unwrap();
        for _ in 0..2500 {
            enc.nop();
        }
        enc.bind_label(target);
        enc.emit_word(0xCAFE_F00D);
        let out = enc.finish().expect("a far adr veneers on a Baseline target, never errors");
        let target_pos = i64::from(out.label_position(target).unwrap());
        assert_eq!(
            decode_adr_veneer(&out.bytes, 0),
            (Reg::R3.number(), target_pos),
            "the adr veneer reconstructs the datum address into Rd, no Thumb bit"
        );
    }

    #[test]
    fn align_to_word_recovers_from_an_odd_offset() {
        let mut enc = Encoder::new();
        let blob = enc.new_label();
        enc.adr(Reg::R0, blob).unwrap();
        enc.emit_bytes(&[1, 2, 3, 4, 5, 6, 7, 8, 9]);
        enc.align_to_word();
        assert_eq!(
            enc.position() % 4,
            0,
            "must reach a word boundary from an odd offset"
        );
        enc.bind_label(blob);
        enc.emit_word(0xdead_beef);
        enc.finish()
            .expect("the ADR resolves to a word-aligned target");
    }

    #[test]
    fn conditional_branch_relaxes_when_out_of_range() {
        let mut enc = Encoder::new();
        let target = enc.new_label();
        enc.b_cond(Cond::Eq, target);
        for _ in 0..400 {
            enc.nop();
        }
        enc.bind_label(target);
        let out = enc.finish().expect("relaxed, not rejected");
        assert_eq!(out.bytes.len(), 6 + 400 * 2);
        assert_eq!(&out.bytes[0..2], &[0x01, 0xD1]);
        assert_eq!(&out.bytes[2..4], &[0x90, 0xE1]);
        assert_eq!(&out.bytes[4..6], &[0x00, 0xBF]);
    }

    #[test]
    fn subtract_register_and_stack_pointer_adjust() {
        assert_eq!(
            one(|e| e.subs(Reg::R0, Reg::R1, Reg::R2).unwrap()),
            [0x88, 0x1A]
        );
        assert_eq!(one(|e| e.add_sp_imm(Reg::R0, 16).unwrap()), [0x04, 0xA8]);
        assert_eq!(one(|e| e.add_sp(8).unwrap()), [0x02, 0xB0]);
        assert_eq!(one(|e| e.sub_sp(8).unwrap()), [0x82, 0xB0]);
    }

    #[test]
    fn breakpoint_and_data_word() {
        assert_eq!(one(|e| e.bkpt(0xAB)), [0xAB, 0xBE]);
        assert_eq!(one(|e| e.emit_word(0x2000_4000)), [0x00, 0x40, 0x00, 0x20]);
    }

    #[test]
    fn ldr_literal_resolves_to_pool() {
        let mut enc = Encoder::new();
        let pool = enc.new_label();
        enc.ldr_literal(Reg::R0, pool).unwrap();
        enc.nop();
        enc.bind_label(pool);
        enc.emit_word(0xDEAD_BEEF);
        let out = enc.finish().unwrap();
        assert_eq!(&out.bytes[0..2], &[0x00, 0x48]);
        assert_eq!(&out.bytes[4..8], &0xDEAD_BEEFu32.to_le_bytes());
    }

    #[test]
    fn adr_resolves_to_a_pc_relative_address() {
        let mut enc = Encoder::new();
        let label = enc.new_label();
        enc.adr(Reg::R1, label).unwrap();
        enc.nop();
        enc.bind_label(label);
        enc.emit_word(0xDEAD_BEEF);
        let out = enc.finish().unwrap();
        assert_eq!(&out.bytes[0..2], &[0x00, 0xA1]);
    }

    /// The offset a resolved `LDR` (literal) at `site` reads from -- `Align(site + 4, 4) + imm8 * 4`.
    fn ldr_literal_target(bytes: &[u8], site: usize) -> usize {
        let instr = u16::from_le_bytes([bytes[site], bytes[site + 1]]);
        assert_eq!(instr & 0xF800, 0x4800, "the site is an LDR (literal)");
        let imm8 = (instr & 0x00FF) as usize;
        assert!(imm8 * 4 <= 1020, "the resolved load is within its ~1 KB reach");
        ((site + 4) & !3) + imm8 * 4
    }

    #[test]
    fn a_far_literal_pool_word_islands_within_reach() {
        let mut enc = Encoder::new();
        let pool = enc.new_label();
        enc.ldr_literal(Reg::R0, pool).unwrap();
        for _ in 0..600 {
            enc.nop();
        }
        enc.align_to_word();
        enc.pool_word(pool, 0xDEAD_BEEF);
        let out = enc.finish().expect("the far pool word islands rather than erroring");
        let addr = ldr_literal_target(&out.bytes, 0);
        assert_eq!(
            &out.bytes[addr..addr + 4],
            &0xDEAD_BEEFu32.to_le_bytes(),
            "the load resolves to an in-reach copy holding the constant"
        );
    }

    #[test]
    fn a_far_symbol_pool_word_islands_and_replicates_its_relocation() {
        let mut enc = Encoder::new();
        let pool = enc.new_label();
        enc.ldr_literal(Reg::R0, pool).unwrap();
        for _ in 0..600 {
            enc.nop();
        }
        enc.align_to_word();
        enc.pool_word_symbol(pool, 7);
        let out = enc.finish().expect("the far symbol pool word islands");
        let addr = ldr_literal_target(&out.bytes, 0) as u32;
        assert!(
            out.relocs
                .iter()
                .any(|r| r.at == addr && r.symbol == 7 && r.kind == RelocKind::Abs32),
            "the relocation is replicated onto the islanded copy the load reads"
        );
    }

    #[test]
    fn islanding_and_branch_relaxation_reach_a_joint_fixpoint() {
        let mut enc = Encoder::new();
        let pool = enc.new_label();
        let target = enc.new_label();
        enc.ldr_literal(Reg::R0, pool).unwrap();
        enc.b_cond(Cond::Eq, target);
        for _ in 0..600 {
            enc.nop();
        }
        enc.bind_label(target);
        enc.align_to_word();
        enc.pool_word(pool, 0x1234_5678);
        let out = enc
            .finish()
            .expect("the branch relaxes and the literal islands together");
        let addr = ldr_literal_target(&out.bytes, 0);
        assert_eq!(
            &out.bytes[addr..addr + 4],
            &0x1234_5678u32.to_le_bytes(),
            "the load still resolves to its constant after both grew the image"
        );
    }

    #[test]
    fn an_island_preserves_word_alignment_of_later_literal_loads() {
        let mut enc = Encoder::new();
        let pool_a = enc.new_label();
        enc.ldr_literal(Reg::R0, pool_a).unwrap();
        for _ in 0..600 {
            enc.nop();
        }
        enc.align_to_word();
        enc.pool_word(pool_a, 0xAAAA_AAAA);
        enc.align_to_word();
        let pool_b = enc.new_label();
        enc.ldr_literal(Reg::R1, pool_b).unwrap();
        enc.align_to_word();
        enc.pool_word(pool_b, 0xBBBB_BBBB);
        let out = enc
            .finish()
            .expect("region B's word-aligned literal load survives region A's island");
        let pos = out.label_position(pool_b).expect("pool_b bound") as usize;
        assert_eq!(
            &out.bytes[pos..pos + 4],
            &0xBBBB_BBBBu32.to_le_bytes(),
            "region B's load still resolves to its constant after the island shifted it"
        );
        assert_eq!(pos % 4, 0, "the islanded pool word stays word-aligned");
    }

    #[test]
    fn a_far_unconditional_branch_widens_to_bw_on_a_wide_target() {
        let mut enc = Encoder::new();
        enc.set_wide_thumb2(true);
        let target = enc.new_label();
        enc.b(target);
        for _ in 0..1500 {
            enc.nop();
        }
        enc.bind_label(target);
        enc.nop();
        let out = enc
            .finish()
            .expect("a far unconditional branch widens to B.W on a wide target");
        let hw1 = u16::from_le_bytes([out.bytes[0], out.bytes[1]]);
        let hw2 = u16::from_le_bytes([out.bytes[2], out.bytes[3]]);
        assert_eq!(hw1 & 0xF800, 0xF000, "B.W first halfword");
        assert_eq!(hw2 & 0xD000, 0x9000, "B.W second halfword (a branch, not the BL 0xD000)");
        assert_eq!((hw1 >> 10) & 1, 0, "a forward branch has S clear");
        let i1 = 1 - u32::from((hw2 >> 13) & 1);
        let i2 = 1 - u32::from((hw2 >> 11) & 1);
        let off = (i1 << 23) | (i2 << 22) | (u32::from(hw1 & 0x3FF) << 12) | (u32::from(hw2 & 0x7FF) << 1);
        assert_eq!(4 + off, out.label_position(target).unwrap(), "B.W lands on the target");
    }

    #[test]
    fn a_far_adr_widens_to_adrw_on_a_wide_target() {
        let mut enc = Encoder::new();
        enc.set_wide_thumb2(true);
        let blob = enc.new_label();
        enc.adr(Reg::R0, blob).unwrap();
        for _ in 0..800 {
            enc.nop();
        }
        enc.align_to_word();
        enc.bind_label(blob);
        enc.emit_word(0x1234_5678);
        let out = enc
            .finish()
            .expect("a far adr widens to ADR.W on a wide target");
        let hw1 = u16::from_le_bytes([out.bytes[0], out.bytes[1]]);
        let hw2 = u16::from_le_bytes([out.bytes[2], out.bytes[3]]);
        assert_eq!(hw1 & 0xFBFF, 0xF20F, "ADR.W ADD form (Rd, PC, #imm)");
        assert_eq!((hw2 >> 8) & 0xF, 0, "ADR.W targets R0");
        let imm = (u32::from((hw1 >> 10) & 1) << 11) | (u32::from((hw2 >> 12) & 7) << 8) | u32::from(hw2 & 0xFF);
        assert_eq!(4 + imm, out.label_position(blob).unwrap(), "ADR.W points at the blob");
    }

    /// Reads the veneer at `at` (spliced in place of a 16-bit `B`) and returns the runtime target its
    /// `add rX, pc; ...; pop {pc}` reconstructs: `delta_word + (add_pc + 4)`. The seven fixed halfwords
    /// are `sub sp,#4 / push {r0} / ldr r0,[pc,#k] / add r0,pc / str r0,[sp,#4] / pop {r0} / pop {pc}`.
    fn decode_veneer_target(bytes: &[u8], at: usize) -> i64 {
        let hw = |o: usize| u16::from_le_bytes([bytes[o], bytes[o + 1]]);
        assert_eq!(hw(at), 0xB081, "sub sp, #4");
        assert_eq!(hw(at + 2), 0xB401, "push {{r0}}");
        assert_eq!(hw(at + 4) & 0xF800, 0x4800, "ldr r0, [pc, #k]");
        assert_eq!((hw(at + 4) >> 8) & 7, 0, "the ldr targets r0");
        assert_eq!(hw(at + 6), 0x4478, "add r0, pc");
        assert_eq!(hw(at + 8), 0x9001, "str r0, [sp, #4]");
        assert_eq!(hw(at + 10), 0xBC01, "pop {{r0}}");
        assert_eq!(hw(at + 12), 0xBD00, "pop {{pc}}");
        let k = i64::from(hw(at + 4) & 0xFF);
        let ldr_pc = ((at as i64 + 4) + 4) & !3;
        let word_at = (ldr_pc + k * 4) as usize;
        let delta = i32::from_le_bytes([
            bytes[word_at],
            bytes[word_at + 1],
            bytes[word_at + 2],
            bytes[word_at + 3],
        ]);
        i64::from(delta) + (at as i64 + 6 + 4)
    }

    #[test]
    fn a_far_unconditional_branch_veneers_without_the_wide_capability() {
        let mut enc = Encoder::new();
        let target = enc.new_label();
        enc.b(target);
        for _ in 0..1500 {
            enc.nop();
        }
        enc.bind_label(target);
        enc.nop();
        let out = enc.finish().expect("a far branch veneers on a Baseline target, never errors");
        let target_pos = i64::from(out.label_position(target).unwrap());
        assert_eq!(
            decode_veneer_target(&out.bytes, 0),
            target_pos | 1,
            "the veneer reconstructs the target with its Thumb bit set"
        );
    }

    #[test]
    fn a_far_backward_branch_veneers_to_the_earlier_target() {
        let mut enc = Encoder::new();
        let target = enc.new_label();
        enc.bind_label(target);
        enc.nop();
        for _ in 0..1500 {
            enc.nop();
        }
        let site = enc.new_label();
        enc.bind_label(site);
        enc.b(target);
        enc.nop();
        let out = enc.finish().expect("a far backward branch veneers too");
        let at = out.label_position(site).unwrap() as usize;
        let target_pos = i64::from(out.label_position(target).unwrap());
        assert_eq!(decode_veneer_target(&out.bytes, at), target_pos | 1);
    }

    #[test]
    fn two_far_branches_both_veneer_and_the_fixpoint_terminates() {
        let mut enc = Encoder::new();
        let (a, b) = (enc.new_label(), enc.new_label());
        let (site_a, site_b) = (enc.new_label(), enc.new_label());
        enc.bind_label(site_a);
        enc.b(a);
        enc.bind_label(site_b);
        enc.b(b);
        for _ in 0..1500 {
            enc.nop();
        }
        enc.bind_label(a);
        enc.nop();
        enc.bind_label(b);
        enc.nop();
        let out = enc.finish().expect("both far branches veneer");
        assert_eq!(
            decode_veneer_target(&out.bytes, out.label_position(site_a).unwrap() as usize),
            i64::from(out.label_position(a).unwrap()) | 1
        );
        assert_eq!(
            decode_veneer_target(&out.bytes, out.label_position(site_b).unwrap() as usize),
            i64::from(out.label_position(b).unwrap()) | 1
        );
    }

    #[test]
    fn a_far_branch_and_a_far_adr_both_veneer_in_one_pass() {
        let mut enc = Encoder::new();
        let (branch_target, str_blob) = (enc.new_label(), enc.new_label());
        let (b_site, adr_site) = (enc.new_label(), enc.new_label());
        enc.bind_label(b_site);
        enc.b(branch_target);
        enc.bind_label(adr_site);
        enc.adr(Reg::R2, str_blob).unwrap();
        for _ in 0..2000 {
            enc.nop();
        }
        enc.bind_label(branch_target);
        enc.nop();
        enc.align_to_word();
        enc.bind_label(str_blob);
        enc.emit_word(0xABCD_1234);
        let out = enc.finish().expect("both a far branch and a far adr veneer together");
        assert_eq!(
            decode_veneer_target(&out.bytes, out.label_position(b_site).unwrap() as usize),
            i64::from(out.label_position(branch_target).unwrap()) | 1,
        );
        assert_eq!(
            decode_adr_veneer(&out.bytes, out.label_position(adr_site).unwrap() as usize),
            (Reg::R2.number(), i64::from(out.label_position(str_blob).unwrap())),
        );
    }

    #[test]
    fn a_near_branch_encodes_identically_with_or_without_the_wide_capability() {
        let build = |wide: bool| {
            let mut enc = Encoder::new();
            enc.set_wide_thumb2(wide);
            let t = enc.new_label();
            enc.b(t);
            enc.nop();
            enc.bind_label(t);
            enc.nop();
            enc.finish().unwrap().bytes
        };
        assert_eq!(
            build(false),
            build(true),
            "a near branch encodes identically with or without the wide capability"
        );
    }

    #[test]
    fn a_widening_between_a_load_and_its_pool_word_keeps_the_word_aligned() {
        let mut enc = Encoder::new();
        enc.set_wide_thumb2(true);
        let pool = enc.new_label();
        let far = enc.new_label();
        enc.ldr_literal(Reg::R0, pool).unwrap();
        enc.b(far);
        enc.align_to_word();
        enc.pool_word(pool, 0xCAFE_F00D);
        for _ in 0..1500 {
            enc.nop();
        }
        enc.bind_label(far);
        enc.nop();
        let out = enc
            .finish()
            .expect("a widening between a load and its in-reach word keeps the word 4-aligned");
        let pos = out.label_position(pool).unwrap() as usize;
        assert_eq!(
            &out.bytes[pos..pos + 4],
            &0xCAFE_F00Du32.to_le_bytes(),
            "the load's pool word is intact past the widened branch"
        );
        assert_eq!(pos % 4, 0, "the pool word stayed 4-aligned across the widening");
    }

    #[test]
    fn a_far_blob_islands_beside_its_wide_adr() {
        let mut enc = Encoder::new();
        enc.set_wide_thumb2(true);
        let blob = enc.new_label();
        enc.adr(Reg::R0, blob).unwrap();
        for _ in 0..2200 {
            enc.nop();
        }
        enc.align_to_word();
        enc.bind_label(blob);
        let start = enc.position();
        enc.emit_word(2);
        enc.emit_u16(0x0041);
        enc.emit_u16(0x0042);
        enc.mark_blob(blob, enc.position() - start);
        let out = enc.finish().expect("a far blob islands beside its wide adr");
        let hw1 = u16::from_le_bytes([out.bytes[0], out.bytes[1]]);
        let hw2 = u16::from_le_bytes([out.bytes[2], out.bytes[3]]);
        assert_eq!(hw1 & 0xFBFF, 0xF20F, "the adr widened to ADR.W ADD form first");
        let imm = (u32::from((hw1 >> 10) & 1) << 11)
            | (u32::from((hw2 >> 12) & 7) << 8)
            | u32::from(hw2 & 0xFF);
        let copy = out.label_position(blob).expect("the blob label was re-bound");
        assert_eq!(4 + imm, copy, "the ADR.W points at the ISLANDED copy");
        assert_eq!(copy, 8, "the copy sits right beside the adr, not at the original site");
        assert_eq!(
            &out.bytes[copy as usize..copy as usize + 8],
            &[2, 0, 0, 0, 0x41, 0, 0x42, 0],
            "the copy carries the whole blob -- count word and units"
        );
        let skip = u16::from_le_bytes([out.bytes[4], out.bytes[5]]);
        assert_eq!(skip, 0xE004, "a 16-bit B skips the 12-byte island to the shifted code");
    }

    #[test]
    fn an_adr_w_reach_blob_widens_without_islanding() {
        let mut enc = Encoder::new();
        enc.set_wide_thumb2(true);
        let blob = enc.new_label();
        enc.adr(Reg::R0, blob).unwrap();
        for _ in 0..800 {
            enc.nop();
        }
        enc.align_to_word();
        enc.bind_label(blob);
        let start = enc.position();
        enc.emit_word(1);
        enc.emit_u16(0x0041);
        enc.mark_blob(blob, enc.position() - start);
        let out = enc.finish().expect("an ADR.W-reach blob needs no island");
        let pos = out.label_position(blob).expect("blob bound");
        assert!(pos > 1600, "the blob stayed at its original function-end site");
    }

    #[test]
    fn a_far_marked_blob_adr_veneers_on_a_baseline_target() {
        let mut enc = Encoder::new();
        let blob = enc.new_label();
        enc.adr(Reg::R0, blob).unwrap();
        for _ in 0..800 {
            enc.nop();
        }
        enc.align_to_word();
        enc.bind_label(blob);
        let start = enc.position();
        enc.emit_word(1);
        enc.emit_u16(0x0041);
        enc.mark_blob(blob, enc.position() - start);
        let out = enc.finish().expect("a far marked-blob adr veneers on a Baseline target");
        let (rd, addr) = decode_adr_veneer(&out.bytes, 0);
        assert_eq!(rd, Reg::R0.number());
        assert_eq!(
            addr,
            i64::from(out.label_position(blob).unwrap()),
            "the veneer points at the blob at the method end"
        );
    }

    #[test]
    fn a_blob_island_between_a_load_and_its_pool_word_keeps_the_word_aligned() {
        let mut enc = Encoder::new();
        enc.set_wide_thumb2(true);
        let blob = enc.new_label();
        let pool = enc.new_label();
        enc.adr(Reg::R0, blob).unwrap();
        enc.ldr_literal(Reg::R1, pool).unwrap();
        enc.align_to_word();
        enc.pool_word(pool, 0xCAFE_F00D);
        for _ in 0..2200 {
            enc.nop();
        }
        enc.align_to_word();
        enc.bind_label(blob);
        let start = enc.position();
        enc.emit_bytes(b"hello, world\0");
        enc.mark_blob(blob, enc.position() - start);
        let out = enc
            .finish()
            .expect("a blob island between a load and its word keeps the word 4-aligned");
        let pos = out.label_position(pool).unwrap() as usize;
        assert_eq!(
            &out.bytes[pos..pos + 4],
            &0xCAFE_F00Du32.to_le_bytes(),
            "the pool word is intact past the island"
        );
        assert_eq!(pos % 4, 0, "the pool word stayed 4-aligned across the island splice");
        let copy = out.label_position(blob).unwrap() as usize;
        assert_eq!(&out.bytes[copy..copy + 13], b"hello, world\0", "the copy carries the text");
    }

    #[test]
    fn a_relocation_inside_an_islanded_blob_replicates_onto_the_copy() {
        let mut enc = Encoder::new();
        enc.set_wide_thumb2(true);
        let blob = enc.new_label();
        enc.adr(Reg::R0, blob).unwrap();
        for _ in 0..2200 {
            enc.nop();
        }
        enc.align_to_word();
        enc.bind_label(blob);
        let start = enc.position();
        enc.emit_word(1);
        enc.data_word_symbol(7);
        enc.mark_blob(blob, enc.position() - start);
        let out = enc.finish().expect("a reloc-carrying far blob islands");
        let copy = out.label_position(blob).unwrap();
        assert!(
            out.relocs
                .iter()
                .any(|r| r.at == copy + 4 && r.symbol == 7 && r.kind == RelocKind::Abs32),
            "the interior relocation is replicated at the copy's matching offset"
        );
    }

    #[test]
    fn a_blob_longer_than_the_skip_branch_reach_widens_the_skip_to_bw() {
        let mut enc = Encoder::new();
        enc.set_wide_thumb2(true);
        let blob = enc.new_label();
        enc.adr(Reg::R0, blob).unwrap();
        for _ in 0..2200 {
            enc.nop();
        }
        enc.align_to_word();
        enc.bind_label(blob);
        let start = enc.position();
        enc.emit_word(1200);
        for i in 0..1200u16 {
            enc.emit_u16(i);
        }
        enc.mark_blob(blob, enc.position() - start);
        let out = enc
            .finish()
            .expect("the island's skip branch widens to B.W around a huge blob");
        let copy = out.label_position(blob).unwrap() as usize;
        assert_eq!(copy % 4, 0, "the copy stays word-aligned across the skip's widening");
        assert_eq!(&out.bytes[copy..copy + 4], &1200u32.to_le_bytes(), "count word intact");
        assert_eq!(&out.bytes[copy + 4..copy + 8], &[0, 0, 1, 0], "units 0 and 1 intact");
    }

    #[test]
    fn relaxed_positions_returns_bound_offsets_when_nothing_relaxes() {
        let mut enc = Encoder::new();
        let a = enc.new_label();
        enc.bind_label(a);
        enc.nop();
        let b = enc.new_label();
        enc.bind_label(b);
        enc.nop();
        let pos = enc.relaxed_positions(&[a, b]).unwrap();
        assert_eq!(pos.len(), 2);
        assert_eq!(pos[0], Some(0));
        assert_eq!(pos[1], Some(2), "an unrelaxed image reports its bound offsets verbatim");
    }

    #[test]
    fn relaxed_positions_reports_the_post_islanding_layout_finish_uses() {
        let mut enc = Encoder::new();
        let pool = enc.new_label();
        let marker = enc.new_label();
        enc.ldr_literal(Reg::R0, pool).unwrap();
        for _ in 0..600 {
            enc.nop();
        }
        enc.bind_label(marker);
        enc.align_to_word();
        enc.pool_word(pool, 0xDEAD_BEEF);
        let via_probe = enc.clone().relaxed_positions(&[marker, pool]).unwrap();
        let out = enc.finish().expect("the far pool word islands rather than erroring");
        assert_eq!(
            via_probe[0],
            out.label_position(marker),
            "relaxed_positions tracks the island's forward shift exactly as finish bakes it"
        );
        assert_eq!(
            via_probe[1],
            out.label_position(pool),
            "including the load's label being re-pointed at the in-reach island copy"
        );
        assert!(
            via_probe[0].unwrap() > 2 + 600 * 2,
            "the marker moved forward: an island was spliced before it (not a no-op agreement)"
        );
    }

    #[test]
    fn sub_sp_far_chunks_a_frame_past_the_single_instruction_reach() {
        let mut enc = Encoder::new();
        enc.sub_sp_far(1020).unwrap();
        assert_eq!(enc.as_bytes(), &[0xFF, 0xB0, 0xFF, 0xB0, 0x81, 0xB0]);
        let mut one = Encoder::new();
        one.sub_sp_far(500).unwrap();
        assert_eq!(one.as_bytes(), &[0xFD, 0xB0]);
        assert_eq!(
            Encoder::new().sub_sp_far(510),
            Err(AssembleError::UnencodableOperand)
        );
    }

    #[test]
    fn the_right_shifts_refuse_a_zero_amount_because_the_encoding_reads_it_as_thirty_two() {
        assert_eq!(
            Encoder::new().lsrs_imm(Reg::R0, Reg::R0, 0),
            Err(AssembleError::UnencodableOperand)
        );
        assert_eq!(
            Encoder::new().asrs_imm(Reg::R0, Reg::R0, 0),
            Err(AssembleError::UnencodableOperand)
        );
        assert!(Encoder::new().lsrs_imm(Reg::R0, Reg::R0, 1).is_ok());
        assert!(Encoder::new().lsrs_imm(Reg::R0, Reg::R0, 31).is_ok());
        assert_eq!(
            Encoder::new().lsrs_imm(Reg::R0, Reg::R0, 32),
            Err(AssembleError::UnencodableOperand)
        );
        assert!(Encoder::new().lsls_imm(Reg::R0, Reg::R0, 0).is_ok());
    }

    #[test]
    fn add_sp_reg_encodes_the_sp_plus_register_form() {
        let mut enc = Encoder::new();
        enc.add_sp_reg(Reg::R0).unwrap();
        enc.add_sp_reg(Reg::R7).unwrap();
        assert_eq!(enc.as_bytes(), &[0x68, 0x44, 0x6F, 0x44]);
        assert_eq!(
            Encoder::new().add_sp_reg(Reg::R8),
            Err(AssembleError::UnencodableOperand)
        );
    }

    #[test]
    fn add_sp_far_mirrors_sub_sp_far() {
        let mut enc = Encoder::new();
        enc.add_sp_far(1020).unwrap();
        assert_eq!(enc.as_bytes(), &[0x7F, 0xB0, 0x7F, 0xB0, 0x01, 0xB0]);
        let (mut sub, mut add) = (Encoder::new(), Encoder::new());
        sub.sub_sp_far(1016).unwrap();
        add.add_sp_far(1016).unwrap();
        assert_eq!(sub.as_bytes().len(), add.as_bytes().len());
        assert_eq!(
            Encoder::new().add_sp_far(2),
            Err(AssembleError::UnencodableOperand)
        );
    }

    #[test]
    fn bl_call_resolves_backward() {
        let mut enc = Encoder::new();
        let target = enc.new_label();
        enc.bind_label(target);
        enc.nop();
        enc.nop();
        enc.bl(target);
        let out = enc.finish().unwrap();
        assert_eq!(&out.bytes[4..8], &[0xFF, 0xF7, 0xFC, 0xFF]);
    }

    #[test]
    fn blx_register() {
        assert_eq!(one(|e| e.blx(Reg::R3)), [0x98, 0x47]);
    }

    #[test]
    fn sub_word_loads_and_stores() {
        assert_eq!(
            one(|e| e.ldr_reg(Reg::R0, Reg::R1, Reg::R2).unwrap()),
            [0x88, 0x58]
        );
        assert_eq!(
            one(|e| e.str_reg(Reg::R0, Reg::R1, Reg::R2).unwrap()),
            [0x88, 0x50]
        );
        assert_eq!(
            one(|e| e.ldrsb_reg(Reg::R0, Reg::R1, Reg::R2).unwrap()),
            [0x88, 0x56]
        );
        assert_eq!(
            one(|e| e.ldrb_reg(Reg::R3, Reg::R4, Reg::R5).unwrap()),
            [0x63, 0x5D]
        );
        assert_eq!(
            one(|e| e.ldrb_imm(Reg::R0, Reg::R1, 5).unwrap()),
            [0x48, 0x79]
        );
        assert_eq!(
            one(|e| e.ldrh_imm(Reg::R0, Reg::R1, 6).unwrap()),
            [0xC8, 0x88]
        );
    }

    #[test]
    fn push_pop_register_lists() {
        assert_eq!(one(|e| e.push_registers(0x30, false)), [0x30, 0xB4]);
        assert_eq!(one(|e| e.pop_registers(0x30, false)), [0x30, 0xBC]);
        assert_eq!(one(|e| e.push_registers(0x10, true)), [0x10, 0xB5]);
    }

    #[test]
    fn udf_trap() {
        assert_eq!(one(|e| e.udf(0)), [0x00, 0xDE]);
    }

    #[test]
    fn extend_reverse_and_high_registers() {
        assert_eq!(one(|e| e.sxtb(Reg::R0, Reg::R1).unwrap()), [0x48, 0xB2]);
        assert_eq!(one(|e| e.uxtb(Reg::R2, Reg::R3).unwrap()), [0xDA, 0xB2]);
        assert_eq!(one(|e| e.rev(Reg::R0, Reg::R1).unwrap()), [0x08, 0xBA]);
        assert_eq!(one(|e| e.revsh(Reg::R0, Reg::R1).unwrap()), [0xC8, 0xBA]);
        assert_eq!(one(|e| e.add_high(Reg::R8, Reg::R1)), [0x88, 0x44]);
        assert_eq!(one(|e| e.cmp_high(Reg::R10, Reg::R3)), [0x9A, 0x45]);
    }

    #[test]
    fn encoders_never_panic_over_all_registers_and_immediates() {
        for rn in 0..=15u8 {
            let a = Reg::new(rn).unwrap();
            for rm in 0..=15u8 {
                let b = Reg::new(rm).unwrap();
                let mut e = Encoder::new();
                let _ = e.adds(a, b, b);
                let _ = e.subs(a, b, b);
                let _ = e.cmp_reg(a, b);
                let _ = e.ands(a, b);
                let _ = e.ldr_reg(a, b, b);
                e.mov_reg(a, b);
                e.add_high(a, b);
                let _ = e.sxtb(a, b);
            }
            for imm in [0u8, 1, 7, 8, 31, 32, 64, 255] {
                let mut e = Encoder::new();
                let _ = e.movs_imm(a, imm);
                let _ = e.adds_imm8(a, imm);
                let _ = e.cmp_imm(a, imm);
                let _ = e.ldrb_imm(a, a, imm);
                let _ = e.strh_imm(a, a, imm);
            }
        }
    }

    #[test]
    fn finish_never_panics_on_bad_fixups() {
        let mut e = Encoder::new();
        let l = e.new_label();
        e.b(l);
        assert!(matches!(e.finish(), Err(AssembleError::UnboundLabel(_))));

        let mut e = Encoder::new();
        let l = e.new_label();
        e.b(l);
        for _ in 0..2500 {
            e.nop();
        }
        e.bind_label(l);
        assert!(e.finish().is_ok(), "the far branch veneers rather than failing");

        let mut e = Encoder::new();
        let l = e.new_label();
        e.b_cond(Cond::Eq, l);
        for _ in 0..2500 {
            e.nop();
        }
        e.bind_label(l);
        let out = e.finish().expect("a far conditional branch relaxes then veneers");
        let first = u16::from_le_bytes([out.bytes[0], out.bytes[1]]);
        assert_eq!(first & 0xF000, 0xD000, "a 16-bit conditional branch");
        assert_eq!(
            (first >> 8) & 0xF,
            u16::from(Cond::Ne.encoding()),
            "the condition is inverted so the NOT-taken path skips"
        );
        let skip = 4 + 2 * i32::from(first & 0xFF);
        assert!(
            skip > 4,
            "the skip clears the veneer body, not just the original halfword pair (landed at {skip})"
        );
        assert_eq!(
            u16::from_le_bytes([out.bytes[2], out.bytes[3]]),
            0xB081,
            "the inner branch veneered rather than staying a 16-bit B"
        );
    }

    #[test]
    fn thumb32_orders_halfwords_then_bytes() {
        assert_eq!(
            one(|e| e.emit_thumb32(0xABCD, 0x1234)),
            [0xCD, 0xAB, 0x34, 0x12]
        );
    }

    #[test]
    fn label_reference_is_patched_at_finish() {
        let mut enc = Encoder::new();
        let target = enc.new_label();
        enc.data_word(target);
        enc.nop();
        enc.bind_label(target);
        let out = enc.finish().unwrap();
        assert_eq!(&out.bytes[0..4], &6u32.to_le_bytes());
    }

    #[test]
    fn unbound_label_is_a_controlled_error() {
        let mut enc = Encoder::new();
        let dangling = enc.new_label();
        enc.data_word(dangling);
        assert_eq!(enc.finish(), Err(AssembleError::UnboundLabel(dangling)));
    }

    #[test]
    fn external_symbol_becomes_a_relocation() {
        let mut enc = Encoder::new();
        enc.data_word_symbol(42);
        let out = enc.finish().unwrap();
        assert_eq!(out.bytes, [0, 0, 0, 0]);
        assert_eq!(
            out.relocs,
            [Reloc {
                at: 0,
                kind: RelocKind::Abs32,
                symbol: 42,
                addend: 0
            }]
        );
    }

    #[test]
    fn bl_symbol_becomes_a_thumb_call_relocation() {
        let mut enc = Encoder::new();
        enc.bx(Reg::LR);
        enc.bl_symbol(7);
        let out = enc.finish().unwrap();
        assert_eq!(out.bytes, [0x70, 0x47, 0x00, 0xF0, 0x00, 0xD0]);
        assert_eq!(
            out.relocs,
            [Reloc {
                at: 2,
                kind: RelocKind::ThumbCall,
                symbol: 7,
                addend: 0
            }]
        );
    }

    #[test]
    fn reldesc_word_carries_its_addend() {
        let mut enc = Encoder::new();
        enc.data_word_symbol_reldesc(3, -8);
        let out = enc.finish().unwrap();
        assert_eq!(out.bytes, [0, 0, 0, 0]);
        assert_eq!(
            out.relocs,
            [Reloc {
                at: 0,
                kind: RelocKind::RelDesc32,
                symbol: 3,
                addend: -8
            }]
        );
    }


    #[test]
    fn a_push_and_a_reservation_add_up_to_one_frame() {
        let mut enc = Encoder::new();
        enc.begin_function();
        enc.push_registers(0b0011_0000, true);
        enc.sub_sp(16).unwrap();
        enc.bx(Reg::LR);
        let frame = enc.frame();
        assert_eq!(frame.saved, vec![4, 5, 14], "ascending, which is slot order");
        assert_eq!(frame.cfa_offset(), 12 + 16);
        assert_eq!(frame.prologue_length(), 4, "two halfwords of prologue");
    }

    #[test]
    fn a_reservation_too_large_for_one_instruction_is_still_one_frame() {
        let mut enc = Encoder::new();
        enc.begin_function();
        enc.push_registers(0b1000_0000, true);
        enc.sub_sp_far(1144).unwrap();
        enc.bx(Reg::LR);
        let frame = enc.frame();
        assert_eq!(frame.cfa_offset(), 8 + 1144);
        assert_eq!(
            frame.prologue_length(),
            2 + 3 * 2,
            "the push, then three subtracts"
        );
    }

    #[test]
    fn a_push_without_the_link_register_does_not_claim_one() {
        let mut enc = Encoder::new();
        enc.begin_function();
        enc.push_registers(0b0011_0000, false);
        enc.bx(Reg::LR);
        let frame = enc.frame();
        assert_eq!(frame.saved, vec![4, 5], "the link register was not saved");
        assert_eq!(frame.cfa_offset(), 8, "and the frame is eight bytes, not twelve");
    }

    #[test]
    fn a_function_that_moves_no_stack_reports_no_frame() {
        let mut enc = Encoder::new();
        enc.begin_function();
        enc.bx(Reg::LR);
        let frame = enc.frame();
        assert_eq!(frame.cfa_offset(), 0);
        assert!(frame.saved.is_empty());
        assert_eq!(frame.prologue_length(), 0);
    }

    #[test]
    fn a_push_after_the_prologue_does_not_extend_it() {
        let mut enc = Encoder::new();
        enc.begin_function();
        enc.push_registers(0b0001_0000, true);
        enc.bx(Reg::LR);
        enc.push_registers(0b0010_0000, false);
        let frame = enc.frame();
        assert_eq!(frame.saved, vec![4, 14], "the later push is not in the frame");
        assert_eq!(frame.cfa_offset(), 8);
        assert_eq!(frame.prologue_length(), 2);
    }

    #[test]
    fn each_function_gets_its_own_frame_from_one_encoder() {
        let mut enc = Encoder::new();
        enc.begin_function();
        enc.push_registers(0b0001_0000, true);
        enc.bx(Reg::LR);
        assert_eq!(enc.frame().cfa_offset(), 8);

        enc.begin_function();
        enc.push_registers(0b0111_0000, true);
        enc.sub_sp(8).unwrap();
        enc.bx(Reg::LR);
        let frame = enc.frame();
        assert_eq!(frame.saved, vec![4, 5, 6, 14]);
        assert_eq!(frame.cfa_offset(), 16 + 8);
        assert_eq!(
            frame.prologue_length(),
            4,
            "measured from this function's start, not the image's"
        );
    }

    #[test]
    fn a_frame_transition_after_a_spliced_veneer_still_names_its_own_instruction() {
        let mut enc = Encoder::new();
        enc.begin_function();
        enc.push_registers(0b0001_0000, true);
        let target = enc.new_label();
        enc.b(target);
        for _ in 0..1500 {
            enc.nop();
        }
        enc.bind_label(target);
        enc.sub_sp(8).unwrap();
        enc.nop();
        let transitions = enc.frame().transitions.clone();
        let out = enc.finish().expect("a far branch veneers rather than failing");

        let (label, cfa) = *transitions.last().expect("the reservation was recorded");
        assert_eq!(cfa, 8 + 8, "two saved registers and an eight-byte reservation");
        let at = out
            .label_position_by_id(label)
            .expect("the label survives the splice") as usize;
        let before = u16::from_le_bytes([out.bytes[at - 2], out.bytes[at - 1]]);
        assert_eq!(before, 0xB082, "SUB SP, #8 -- the instruction this transition is about");
    }

    /// A deterministic xorshift32 sequence, so a synthetic object is the same on every run and host.
    struct Xorshift(u32);

    impl Xorshift {
        fn below(&mut self, n: u32) -> u32 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            self.0 = x;
            x % n
        }
    }

    /// A literal load or an `adr` in a synthetic object, with what it must reach once laid out.
    enum Reference {
        /// An `ldr` of a pool word holding a plain value, or `symbol + addend` through a relocation.
        Word(Label, u32, Option<(u32, i32)>),
        /// An `adr` of a string blob holding these bytes.
        Blob(Label, Vec<u8>),
    }

    /// Lays out `functions` synthetic functions end to end, the way an object build does: each starts
    /// word-aligned with a frame, runs a random body of literal loads, conditional and unconditional
    /// branches, `adr`s, calls, marks and filler, then lays its literal pool (plain and relocated
    /// words) and its string blobs (each behind a relocated header word that travels with it). The
    /// bodies run `shortest` instructions and up to `spread` more, long enough at the defaults that
    /// relaxation has to island literals and blobs and widen or veneer branches and `adr`s, many times
    /// over and in every combination. Returns each reference with the mark bound on its instruction.
    fn synthetic_object(
        wide: bool,
        seed: u32,
        functions: usize,
        (shortest, spread): (u32, u32),
    ) -> (Encoder, Vec<(Label, Reference)>) {
        let mut rng = Xorshift(seed);
        let mut enc = Encoder::new();
        enc.set_wide_thumb2(wide);
        let mut references = Vec::new();
        let entries: Vec<Label> = (0..functions).map(|_| enc.new_label()).collect();
        for &entry in &entries {
            enc.align_to_word();
            enc.bind_label(entry);
            enc.begin_function();
            enc.push_registers(0b1111_0000, true);
            let blocks: Vec<Label> = (0..48).map(|_| enc.new_label()).collect();
            let mut bound = [false; 48];
            let mut pool = Vec::new();
            let mut strings = Vec::new();
            for _ in 0..shortest + rng.below(spread) {
                let reg = Reg::new(rng.below(8) as u8).unwrap();
                match rng.below(100) {
                    0..=24 => {
                        let (site, word) = (enc.new_label(), enc.new_label());
                        enc.bind_mark(site);
                        enc.ldr_literal(reg, word).unwrap();
                        let relocated =
                            (rng.below(3) == 0).then(|| (rng.below(40), rng.below(64) as i32 * 4));
                        let value = rng.below(u32::MAX) | 0x100;
                        pool.push((word, value, relocated));
                        references.push((site, Reference::Word(word, value, relocated)));
                    }
                    25..=39 => {
                        let cond = [Cond::Eq, Cond::Ne, Cond::CarrySet, Cond::LessThan, Cond::GreaterThan]
                            [rng.below(5) as usize];
                        enc.b_cond(cond, blocks[rng.below(48) as usize]);
                    }
                    40..=45 => enc.b(blocks[rng.below(48) as usize]),
                    46..=48 => {
                        let (site, blob) = (enc.new_label(), enc.new_label());
                        enc.bind_mark(site);
                        enc.adr(reg, blob).unwrap();
                        let text: Vec<u8> = (0..1 + rng.below(40)).map(|_| rng.below(256) as u8).collect();
                        strings.push((blob, text.clone()));
                        references.push((site, Reference::Blob(blob, text)));
                    }
                    49..=52 => enc.bl_symbol(100 + rng.below(20)),
                    53..=58 => {
                        let block = rng.below(48) as usize;
                        if !bound[block] {
                            enc.bind_label(blocks[block]);
                            bound[block] = true;
                        }
                    }
                    59..=61 => {
                        let mark = enc.new_label();
                        enc.bind_mark(mark);
                    }
                    62..=63 => enc.sub_sp(8).unwrap(),
                    _ => enc.movs_imm(reg, rng.below(256) as u8).unwrap(),
                }
            }
            for (block, &label) in blocks.iter().enumerate() {
                if !bound[block] {
                    enc.bind_label(label);
                }
            }
            enc.pop_registers(0b1111_0000, true);
            enc.align_to_word();
            for (word, value, relocated) in pool {
                match relocated {
                    Some((symbol, addend)) => enc.pool_word_symbol_addend(word, symbol, addend),
                    None => enc.pool_word(word, value),
                }
            }
            for (blob, text) in strings {
                enc.align_to_word();
                enc.data_word_symbol_addend(7, 0);
                enc.bind_label(blob);
                enc.emit_bytes(&text);
                enc.mark_blob_with_prefix(blob, 4, text.len() as u32);
            }
        }
        enc.align_to_word();
        for &entry in &entries[1..] {
            enc.data_word_diff(entries[0], entry);
        }
        (enc, references)
    }

    /// FNV-1a over everything a caller can observe of a finished image: its bytes, its relocations in
    /// order, and the final position of every label the caller minted before `finish`.
    fn image_digest(out: &Assembled, caller_labels: usize) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut eat = |bytes: &[u8]| {
            for &byte in bytes {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        eat(&out.bytes);
        for reloc in &out.relocs {
            eat(&reloc.at.to_le_bytes());
            eat(&[reloc.kind as u8]);
            eat(&reloc.symbol.to_le_bytes());
            eat(&reloc.addend.to_le_bytes());
        }
        for label in &out.labels[..caller_labels] {
            eat(&label.unwrap_or(u32::MAX).to_le_bytes());
        }
        hash
    }

    /// The address a resolved `adr` at `site` forms: a 16-bit `ADR`, an `ADR.W`, or the Baseline
    /// veneer that rebuilds it from a delta word.
    fn adr_address(bytes: &[u8], site: usize) -> usize {
        let hw = |o: usize| u16::from_le_bytes([bytes[o], bytes[o + 1]]);
        match hw(site) & 0xF800 {
            0xA000 => ((site + 4) & !3) + usize::from(hw(site) & 0xFF) * 4,
            0x4800 => decode_adr_veneer(bytes, site).1 as usize,
            _ => {
                assert_eq!(hw(site) & 0xFB0F, 0xF20F & 0xFB0F, "an ADR.W at {site:#x}");
                let imm = (usize::from((hw(site) >> 10) & 1) << 11)
                    | (usize::from((hw(site + 2) >> 12) & 7) << 8)
                    | usize::from(hw(site + 2) & 0xFF);
                if hw(site) & 0x00A0 == 0x00A0 {
                    ((site + 4) & !3) - imm
                } else {
                    ((site + 4) & !3) + imm
                }
            }
        }
    }

    #[test]
    fn many_far_references_lay_out_exactly_as_pinned() {
        let pins = [
            (true, (36_968u32, 1_275u32, 0xda48_ea16_95ea_f4a3u64)),
            (false, (45_272, 1_188, 0xd9e6_9fc2_7a84_ff2b)),
        ];
        for (wide, pinned) in pins {
            let (enc, references) = synthetic_object(wide, 0x5EED_0001, 4, (500, 1300));
            let caller_labels = enc.labels.len();
            let out = enc.finish().expect("every far reference relaxes");
            let minted = out.labels.len() - caller_labels;
            assert!(minted > 1_500, "relaxation minted only {minted} labels");
            let digest = image_digest(&out, caller_labels);
            for (site, reference) in &references {
                let site = out.label_position(*site).unwrap() as usize;
                match reference {
                    Reference::Word(word, value, relocated) => {
                        let at = ldr_literal_target(&out.bytes, site);
                        assert_eq!(Some(at as u32), out.label_position(*word), "the load reads its word");
                        match relocated {
                            None => assert_eq!(&out.bytes[at..at + 4], &value.to_le_bytes()),
                            Some((symbol, addend)) => assert!(
                                out.relocs.iter().any(|r| r.at == at as u32
                                    && r.symbol == *symbol
                                    && r.addend == *addend
                                    && r.kind == RelocKind::Abs32),
                                "the word the load reads carries its relocation"
                            ),
                        }
                    }
                    Reference::Blob(blob, text) => {
                        let at = adr_address(&out.bytes, site);
                        assert_eq!(Some(at as u32), out.label_position(*blob), "the adr forms its address");
                        assert_eq!(&out.bytes[at..at + text.len()], text.as_slice(), "and reaches its text");
                        assert!(
                            out.relocs.iter().any(|r| r.at as usize == at - 4 && r.symbol == 7),
                            "the blob's header word travels with it"
                        );
                    }
                }
            }
            assert_eq!(
                (out.bytes.len() as u32, out.relocs.len() as u32, digest),
                pinned,
                "the layout moved (wide {wide})"
            );
        }
    }

    /// The fixpoint [`Encoder::relax`] reaches, approached over the whole image one change at a time.
    fn relax_one_at_a_time(enc: &mut Encoder) -> Result<(), AssembleError> {
        while enc.relax_one()?.is_some() {}
        Ok(())
    }

    /// Asserts two relaxed encoders agree in every list relaxation touches.
    fn assert_relaxed_alike(by_stretch: &Encoder, one_at_a_time: &Encoder, case: &str) {
        assert_eq!(by_stretch.bytes, one_at_a_time.bytes, "{case}: bytes");
        assert_eq!(by_stretch.labels, one_at_a_time.labels, "{case}: labels");
        assert_eq!(by_stretch.fixups, one_at_a_time.fixups, "{case}: fixups");
        assert_eq!(by_stretch.relocs, one_at_a_time.relocs, "{case}: relocations");
        assert_eq!(by_stretch.diffs, one_at_a_time.diffs, "{case}: diffs");
        assert_eq!(by_stretch.veneers, one_at_a_time.veneers, "{case}: veneers");
    }

    #[test]
    fn relaxing_stretch_by_stretch_reproduces_the_whole_image_loop_exactly() {
        for seed in 1..=4u32 {
            for wide in [true, false] {
                let functions = 2 + seed as usize;
                let (enc, _) = synthetic_object(wide, 0xC0DE_0000 + seed, functions, (500, 1300));
                let case = alloc::format!("seed {seed}, wide {wide}");
                let mut by_stretch = enc.clone();
                assert!(by_stretch.relax_by_stretch(), "{case}: the stretches took it");
                let mut one_at_a_time = enc;
                relax_one_at_a_time(&mut one_at_a_time).expect("the whole-image loop relaxes it");
                assert_relaxed_alike(&by_stretch, &one_at_a_time, &case);
            }
        }
    }

    #[test]
    fn an_unbound_branch_target_fails_as_the_whole_image_loop_fails() {
        let (mut enc, _) = synthetic_object(false, 0xC0DE_0101, 2, (150, 900));
        let dangling = enc.new_label();
        enc.b(dangling);
        let mut by_stretch = enc.clone();
        assert!(!by_stretch.relax_by_stretch(), "the stretches decline it");
        assert_relaxed_alike(&by_stretch, &enc, "declined, it changed nothing");
        let mut one_at_a_time = enc.clone();
        let expected = relax_one_at_a_time(&mut one_at_a_time);
        assert_eq!(expected, Err(AssembleError::UnboundLabel(dangling)));
        assert_eq!(enc.relax(), expected);
    }

    #[test]
    fn a_pool_word_that_cannot_be_read_fails_as_the_whole_image_loop_fails() {
        let (mut enc, _) = synthetic_object(true, 0xC0DE_0202, 2, (150, 900));
        let word = enc.new_label();
        enc.ldr_literal(Reg::R0, word).unwrap();
        for _ in 0..600 {
            enc.nop();
        }
        enc.align_to_word();
        enc.pool_word(word, 0xDEAD_BEEF);
        enc.bind_label(word);
        let mut by_stretch = enc.clone();
        assert!(!by_stretch.relax_by_stretch(), "the stretches decline it");
        assert_relaxed_alike(&by_stretch, &enc, "declined, it changed nothing");
        let mut one_at_a_time = enc.clone();
        let expected = relax_one_at_a_time(&mut one_at_a_time);
        assert!(matches!(
            expected,
            Err(AssembleError::BranchOutOfRange { kind: RelocKind::ThumbLdrLit8, .. })
        ));
        assert_eq!(enc.relax(), expected);
    }
}
