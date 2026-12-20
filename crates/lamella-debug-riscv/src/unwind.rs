//! The call stack of a halted hart, unwound through the program's `.debug_frame` (DWARF 5, section
//! 6.4), with RISC-V's register numbers: the RISC-V ELF psABI numbers x0 to x31 as DWARF registers 0
//! to 31, so `sp` is 2, and each frame description names the register that holds the return
//! address, `ra` (x1).
//!
//! A frame's canonical frame address is the stack pointer its caller had at the call, so it holds
//! through the frame's prologue and epilogue and only a call lowers it: that is what the session's
//! depth is measured by. Where no frame description covers the pc, the stack pointer stands in.

use lamella_debug_backend::Frame;
use lamella_dwarf::{CfaRule, FrameTable, RegisterRule, Sections, UnwindRow};
use lamella_riscv_debug::{DebugTransport, RiscvTarget};
use lamella_probe_core::TargetAccess;

use crate::{HaltHook, PC, RiscvBackend, SP};

/// The DWARF register number of `sp`.
const SP_DWARF: u64 = 2;
/// The most frames a call stack reports. A bound rather than a belief: a corrupt stack, or a rule
/// applied to the wrong frame, can make a cycle.
pub(crate) const MAX_FRAMES: usize = 32;

/// One frame of a walk: its pc, and its canonical frame address where a frame description gives one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Walked {
    pub(crate) pc: u32,
    pub(crate) cfa: Option<u32>,
}

/// Whether `section` holds a frame description to unwind through.
pub(crate) fn describes_frames(section: &[u8]) -> bool {
    let mut sections = Sections::default();
    sections.set(".debug_frame", section);
    FrameTable::parse(&sections).is_ok_and(|table| !table.is_empty())
}

impl<L: DebugTransport, H: HaltHook<RiscvTarget<L>>> RiscvBackend<L, H> {
    /// The frames from the one the hart is halted in outwards, at most `limit`, as far as the frame
    /// descriptions unwind them.
    pub(crate) fn walk(&self, limit: usize) -> Vec<Walked> {
        let mut out = Vec::new();
        let (Some(mut pc), Some(mut sp)) = (self.pc(), self.register(SP)) else {
            return out;
        };
        let mut sections = Sections::default();
        sections.set(".debug_frame", &self.frame_section);
        let table = FrameTable::parse(&sections).ok();
        // The value `ra` has in an outer frame: the return address the frame below it returns to,
        // which `ra` still holds there. In the innermost frame it is the register, read if needed.
        let mut ra = None;
        for depth in 0..limit {
            // A return address is the instruction after the call, which can be the next line's or
            // the next function's; the call's own row is the one before it.
            let lookup = if depth == 0 { pc } else { pc.wrapping_sub(1) };
            let row = table.as_ref().and_then(|table| table.unwind(u64::from(lookup)).ok().flatten());
            let cfa = row.as_ref().and_then(|row| self.frame_address(row, depth, sp));
            out.push(Walked { pc, cfa });
            if depth + 1 >= limit {
                break;
            }
            let (Some(row), Some(cfa)) = (row, cfa) else {
                break;
            };
            let Some(return_address) = self.return_address(&row, depth, cfa, ra) else {
                break;
            };
            // A return address of zero has no program above it; one equal to the pc is a cycle, as
            // a return address always lies past its call; and the stack grows down, so a frame's
            // base below its own stack pointer is a rule applied to the wrong frame. A leaf that
            // pushes nothing has its base at its stack pointer, which is allowed.
            if return_address == 0 || return_address == pc || cfa < sp {
                break;
            }
            ra = Some(return_address);
            pc = return_address;
            sp = cfa;
        }
        out
    }

    /// The canonical frame address `row` gives for the frame at `depth`, whose stack pointer is `sp`.
    fn frame_address(&self, row: &UnwindRow<'_>, depth: usize, sp: u32) -> Option<u32> {
        // A row built from only some of its instructions, or one that puts a saved register below
        // the stack pointer, describes no frame that can be trusted.
        if row.truncated_at.is_some() || !row.describes_a_possible_frame(SP_DWARF) {
            return None;
        }
        let CfaRule::RegisterOffset { register, offset } = row.cfa else {
            return None;
        };
        let base = match register {
            SP_DWARF => sp,
            // Another register, such as `s0` as a frame pointer, is known in the innermost frame
            // only: the walk recovers no other register of an outer frame.
            other if depth == 0 => self.register(u8::try_from(other).ok().filter(|&number| number < PC)?)?,
            _ => return None,
        };
        base.checked_add_signed(i32::try_from(offset).ok()?)
    }

    /// The address the frame at `depth` returns to, by `row`, whose canonical frame address is `cfa`;
    /// `ra` is the value `ra` has in an outer frame, where the walk knows it.
    fn return_address(&self, row: &UnwindRow<'_>, depth: usize, cfa: u32, ra: Option<u32>) -> Option<u32> {
        match row.return_address() {
            // An undefined return address is how the outermost frame is described, except in the
            // frame the hart is halted in, where `ra` is live.
            RegisterRule::Undefined if depth > 0 => None,
            RegisterRule::Undefined | RegisterRule::SameValue => {
                // Still in `ra` only while the function has called nothing: a leaf, or a prologue
                // that has not run. A function that has called out since holds its own call's
                // return in `ra`, which points back inside it, or a leftover from some earlier call,
                // which nothing but the instruction before it tells from a return address.
                let ra = if depth == 0 { self.register(1)? } else { ra? };
                let (start, end) = row.function;
                if (start..end).contains(&u64::from(ra)) || !self.follows_a_call(ra) {
                    return None;
                }
                Some(ra)
            }
            RegisterRule::Offset(at) => {
                let address = cfa.checked_add_signed(i32::try_from(at).ok()?)?;
                self.target.borrow_mut().read_word(address).ok()
            }
            RegisterRule::Register(number) if depth == 0 => {
                self.register(u8::try_from(number).ok().filter(|&number| number < PC)?)
            }
            // A rule that names a value rather than where one was saved, one in another register of
            // an outer frame, or one this reader carries as a DWARF expression: a frame invented past
            // any of them is a caller the program never had.
            _ => None,
        }
    }

    /// Whether `address` follows a call, which is what makes it a return address: a `jal` or `jalr`
    /// that writes `ra` four bytes before it, or a `c.jal` or `c.jalr` two bytes before it (the
    /// unprivileged ISA, the base integer set's control-transfer instructions and the compressed
    /// set's), or on a hart with Zcmt a `cm.jalt` two bytes before it, which links `ra` (version
    /// 20250508, section 28.14.5). A read that fails answers false: an address the link cannot read
    /// is no frame to build on.
    pub(crate) fn follows_a_call(&self, address: u32) -> bool {
        let halfword = |back: u32| address.checked_sub(back).and_then(|at| self.target.borrow_mut().read_halfword(at).ok());
        if let (Some(low), Some(high)) = (halfword(4), halfword(2)) {
            let word = u32::from(low) | (u32::from(high) << 16);
            let (opcode, rd, funct3) = (word & 0x7F, (word >> 7) & 0x1F, (word >> 12) & 0x7);
            // jal (opcode 0x6F) or jalr (0x67, funct3 0), with rd = ra.
            if rd == 1 && (opcode == 0x6F || (opcode == 0x67 && funct3 == 0)) {
                return true;
            }
        }
        halfword(2).is_some_and(|half| {
            // c.jal: funct3 001, op 01. c.jalr: funct4 1001, rs1 not zero, rs2 zero, op 10.
            // cm.jalt: funct6 101000, an index of 32 or more in bits 9:2, op 10.
            half & 0xE003 == 0x2001
                || (half & 0xF07F == 0x9002 && (half >> 7) & 0x1F != 0)
                || (self.extensions.zcmt && half & 0xFC03 == 0xA002 && (half >> 2) & 0xFF >= 32)
        })
    }

    /// The frames of the call stack, innermost first.
    pub(crate) fn frames(&self) -> Vec<Frame> {
        self.walk(MAX_FRAMES)
            .iter()
            .enumerate()
            .map(|(index, walked)| {
                let offset = self.image_offset(if index == 0 { walked.pc } else { walked.pc.wrapping_sub(1) });
                Frame {
                    address: u64::from(walked.pc),
                    name: self.function_at(offset).map_or_else(|| String::from("?"), |(_, _, name)| name.clone()),
                    line: self.row_at(offset).map_or(0, |row| row.line),
                }
            })
            .collect()
    }

    /// The innermost frame's canonical frame address where a frame description gives one, and the
    /// stack pointer elsewhere.
    pub(crate) fn frame_base(&self) -> Option<u32> {
        self.walk(1).first().and_then(|walked| walked.cfa).or_else(|| self.register(SP))
    }
}
