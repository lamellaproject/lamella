//! RISC-V instructions in words, for the disassembly view: the RV32I base set, the M, A and C
//! standard extensions, Zicsr and Zifencei (the RISC-V Unprivileged ISA, version 20191213, Chapters
//! 2, 3, 7, 8, 9 and 16), and the machine-mode privileged instructions (the RISC-V Privileged
//! Architecture, section 3.3). On a hart that has them ([`Extensions`]), also the F extension, the
//! Zcb, Zcmp and Zcmt code size reduction extensions, and the Zba, Zbb, Zbc and Zbs bit manipulation
//! extensions (the RISC-V Unprivileged ISA, version 20250508, Chapters 20, 28 and 29).
//!
//! An instruction reads as an assembler listing reads it. A compressed instruction is shown as the
//! instruction it expands to (version 20191213, section 16.8); Zcmp's and Zcmt's, which expand to
//! no single instruction, are shown as themselves. An instruction that one of the assembly
//! programmer's handbook's pseudoinstructions stands for is shown as that pseudoinstruction (version
//! 20191213, Chapter 25), so `jalr zero, 0(ra)` reads `ret`. Registers take their ABI names, a
//! control and status register its name where the privileged architecture's listing gives one
//! (section 2.2), immediates are decimal, a rounding mode is written unless it is the dynamic one,
//! and a branch or jump shows the address it goes to.
//!
//! An encoding none of these sets defines is shown as the data it is: `.half` and the halfword for a
//! 16-bit one, `.word` and the word for a 32-bit one. So is an encoding of an extension the hart
//! lacks, and one of the custom opcodes a vendor's own extensions take: a listing never shows an
//! instruction the hart would not run as shown.

/// The ABI names of x0 to x31 (the RISC-V calling convention), in register order.
const NAMES: [&str; 32] = crate::REGISTER_NAMES;

/// The extensions beyond RV32IMAC a hart has, whose instructions a listing of its code reads as
/// instructions; the default is none of them. The decoder reads an encoding of an extension the
/// hart lacks as data, so a listing never shows an instruction the hart cannot run, and Zcmp and
/// Zcmt take the encodings that are the double-precision compressed store's on a hart with D.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extensions {
    /// F, single-precision floating point; with C on RV32 it brings the compressed floating-point
    /// loads and stores, Zcf.
    pub f: bool,
    /// Zcb: the compressed byte and halfword loads and stores, sign and zero extensions, `not` and
    /// `mul`.
    pub zcb: bool,
    /// Zcmp: the compressed pushes, pops and register pair moves.
    pub zcmp: bool,
    /// Zcmt: the table jumps.
    pub zcmt: bool,
    /// Zba: address generation.
    pub zba: bool,
    /// Zbb: basic bit manipulation.
    pub zbb: bool,
    /// Zbc: carry-less multiplication.
    pub zbc: bool,
    /// Zbs: single-bit instructions.
    pub zbs: bool,
}

/// One decoded instruction: its length in bytes, and its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub(crate) length: u32,
    pub(crate) text: String,
}

/// The instruction at `address` whose first halfword is `low` and, for a 32-bit instruction, whose
/// second is `high`, on a hart with `extensions`. `name_at` names the function holding an address,
/// for the place a branch or jump goes to: `Some((name, offset into it))`.
pub(crate) fn decode(
    address: u32,
    low: u16,
    high: u16,
    extensions: Extensions,
    name_at: &dyn Fn(u32) -> Option<(String, u32)>,
) -> Decoded {
    // The two lowest bits of an instruction's first halfword are 11 for a 32-bit instruction and
    // anything else for a 16-bit one (section 1.5).
    if low & 0b11 == 0b11 {
        let word = u32::from(low) | (u32::from(high) << 16);
        let text = decode32(address, word, extensions, name_at).unwrap_or_else(|| format!(".word 0x{word:08x}"));
        Decoded { length: 4, text }
    } else {
        let text = decode16(address, low, extensions, name_at).unwrap_or_else(|| format!(".half 0x{low:04x}"));
        Decoded { length: 2, text }
    }
}

fn reg(number: u32) -> &'static str {
    NAMES[(number & 31) as usize]
}

/// The ABI name of floating-point register `number`.
fn freg(number: u32) -> &'static str {
    crate::FLOAT_REGISTER_NAMES[(number & 31) as usize]
}

/// The rounding mode `rm` selects, as the operand an assembler writes after the others: nothing for
/// the dynamic mode, which is the one an assembler takes when none is written; `None` for a reserved
/// one, which makes the instruction reserved (version 20250508, section 20.2, Table 25).
fn rounding(rm: u32) -> Option<&'static str> {
    Some(match rm {
        0 => ", rne",
        1 => ", rtz",
        2 => ", rdn",
        3 => ", rup",
        4 => ", rmm",
        7 => "",
        _ => return None,
    })
}

/// `value`'s low `bits` bits, sign-extended.
fn signed(value: u32, bits: u32) -> i32 {
    let shift = 32 - bits;
    ((value << shift) as i32) >> shift
}

/// Where a branch or jump at `address` with `offset` goes, with the function it lands in.
fn target(address: u32, offset: i32, name_at: &dyn Fn(u32) -> Option<(String, u32)>) -> String {
    let to = address.wrapping_add_signed(offset);
    match name_at(to) {
        Some((name, 0)) => format!("0x{to:08x} <{name}>"),
        Some((name, into)) => format!("0x{to:08x} <{name}+0x{into:x}>"),
        None => format!("0x{to:08x}"),
    }
}


fn rd(word: u32) -> u32 {
    (word >> 7) & 31
}

fn rs1(word: u32) -> u32 {
    (word >> 15) & 31
}

fn rs2(word: u32) -> u32 {
    (word >> 20) & 31
}

fn funct3(word: u32) -> u32 {
    (word >> 12) & 7
}

fn funct7(word: u32) -> u32 {
    word >> 25
}

/// The I-type immediate.
fn imm_i(word: u32) -> i32 {
    (word as i32) >> 20
}

/// The S-type immediate.
fn imm_s(word: u32) -> i32 {
    ((word as i32) >> 25 << 5) | ((word >> 7) & 31) as i32
}

/// The B-type immediate: bit 12 from bit 31, bit 11 from bit 7, bits 10:5 from 30:25, bits 4:1
/// from 11:8 (section 2.3, Figure 2.4).
fn imm_b(word: u32) -> i32 {
    signed(((word >> 19) & 0x1000) | ((word << 4) & 0x800) | ((word >> 20) & 0x7E0) | ((word >> 7) & 0x1E), 13)
}

/// The J-type immediate: bit 20 from bit 31, bits 10:1 from 30:21, bit 11 from bit 20, bits 19:12
/// from 19:12 (section 2.3, Figure 2.4).
fn imm_j(word: u32) -> i32 {
    signed(((word >> 11) & 0x10_0000) | ((word >> 20) & 0x7FE) | ((word >> 9) & 0x800) | (word & 0xF_F000), 21)
}

/// A 32-bit instruction's text, or `None` for an encoding no set here defines, or one of an extension
/// the hart lacks.
fn decode32(address: u32, word: u32, extensions: Extensions, name_at: &dyn Fn(u32) -> Option<(String, u32)>) -> Option<String> {
    let (d, s1, s2, f3, f7) = (rd(word), rs1(word), rs2(word), funct3(word), funct7(word));
    // The single-precision loads, stores and fused multiply-adds (version 20250508, sections 20.5 and
    // 20.6): width 2 is a word, and format 00 single precision.
    let f = extensions.f;
    match word & 0x7F {
        0x07 if f && f3 == 2 => return Some(format!("flw {}, {}({})", freg(d), imm_i(word), reg(s1))),
        0x27 if f && f3 == 2 => return Some(format!("fsw {}, {}({})", freg(s2), imm_s(word), reg(s1))),
        opcode @ (0x43 | 0x47 | 0x4B | 0x4F) if f && (word >> 25) & 3 == 0 => {
            let name = match opcode {
                0x43 => "fmadd.s",
                0x47 => "fmsub.s",
                0x4B => "fnmsub.s",
                _ => "fnmadd.s",
            };
            let (fd, fs1, fs2, fs3) = (freg(d), freg(s1), freg(s2), freg(word >> 27));
            return Some(format!("{name} {fd}, {fs1}, {fs2}, {fs3}{}", rounding(f3)?));
        }
        0x53 if f => return op_fp(d, s1, s2, f3, f7),
        _ => {}
    }
    Some(match word & 0x7F {
        0x37 => format!("lui {}, 0x{:x}", reg(d), word >> 12),
        0x17 => format!("auipc {}, 0x{:x}", reg(d), word >> 12),
        0x6F => {
            let to = target(address, imm_j(word), name_at);
            match d {
                0 => format!("j {to}"),
                1 => format!("jal {to}"),
                _ => format!("jal {}, {to}", reg(d)),
            }
        }
        0x67 if f3 == 0 => {
            let imm = imm_i(word);
            match (d, s1, imm) {
                (0, 1, 0) => String::from("ret"),
                (0, _, 0) => format!("jr {}", reg(s1)),
                (0, _, _) => format!("jr {imm}({})", reg(s1)),
                (1, _, 0) => format!("jalr {}", reg(s1)),
                (1, _, _) => format!("jalr {imm}({})", reg(s1)),
                _ => format!("jalr {}, {imm}({})", reg(d), reg(s1)),
            }
        }
        0x63 => {
            let name = ["beq", "bne", "", "", "blt", "bge", "bltu", "bgeu"][f3 as usize];
            if name.is_empty() {
                return None;
            }
            let to = target(address, imm_b(word), name_at);
            // The handbook's comparisons with zero (Table 25.2).
            match (f3, s1, s2) {
                (0, _, 0) => format!("beqz {}, {to}", reg(s1)),
                (1, _, 0) => format!("bnez {}, {to}", reg(s1)),
                (4, _, 0) => format!("bltz {}, {to}", reg(s1)),
                (5, _, 0) => format!("bgez {}, {to}", reg(s1)),
                (4, 0, _) => format!("bgtz {}, {to}", reg(s2)),
                (5, 0, _) => format!("blez {}, {to}", reg(s2)),
                _ => format!("{name} {}, {}, {to}", reg(s1), reg(s2)),
            }
        }
        0x03 => {
            let name = ["lb", "lh", "lw", "", "lbu", "lhu", "", ""][f3 as usize];
            if name.is_empty() {
                return None;
            }
            format!("{name} {}, {}({})", reg(d), imm_i(word), reg(s1))
        }
        0x23 => {
            let name = ["sb", "sh", "sw", "", "", "", "", ""][f3 as usize];
            if name.is_empty() {
                return None;
            }
            format!("{name} {}, {}({})", reg(s2), imm_s(word), reg(s1))
        }
        0x13 => op_imm(word, d, s1, f3, f7, extensions)?,
        0x33 => op(d, s1, s2, f3, f7, extensions)?,
        0x0F => match f3 {
            0 => fence(word),
            1 => String::from("fence.i"),
            _ => return None,
        },
        0x73 => system(word, d, s1, f3)?,
        0x2F if f3 == 2 => atomic(word, d, s1, s2)?,
        _ => return None,
    })
}

/// An integer register-immediate instruction (section 2.4), or one of the bit manipulation
/// extensions' on an immediate (version 20250508, sections 29.4.2 and 29.4.4).
fn op_imm(word: u32, d: u32, s1: u32, f3: u32, f7: u32, extensions: Extensions) -> Option<String> {
    let imm = imm_i(word);
    // A shift amount is five bits on RV32; a sixth is reserved (section 2.4).
    let shamt = (word >> 20) & 31;
    Some(match f3 {
        0 => match (d, s1, imm) {
            (0, 0, 0) => String::from("nop"),
            (_, 0, _) => format!("li {}, {imm}", reg(d)),
            (_, _, 0) => format!("mv {}, {}", reg(d), reg(s1)),
            _ => format!("addi {}, {}, {imm}", reg(d), reg(s1)),
        },
        2 => format!("slti {}, {}, {imm}", reg(d), reg(s1)),
        3 if imm == 1 => format!("seqz {}, {}", reg(d), reg(s1)),
        3 => format!("sltiu {}, {}, {imm}", reg(d), reg(s1)),
        4 if imm == -1 => format!("not {}, {}", reg(d), reg(s1)),
        4 => format!("xori {}, {}, {imm}", reg(d), reg(s1)),
        6 => format!("ori {}, {}, {imm}", reg(d), reg(s1)),
        7 => format!("andi {}, {}, {imm}", reg(d), reg(s1)),
        1 if f7 == 0 => format!("slli {}, {}, {shamt}", reg(d), reg(s1)),
        5 if f7 == 0 => format!("srli {}, {}, {shamt}", reg(d), reg(s1)),
        5 if f7 == 0x20 => format!("srai {}, {}, {shamt}", reg(d), reg(s1)),
        // Zbb's counts and sign extensions, the rs2 field naming which.
        1 if f7 == 0x30 && extensions.zbb => {
            let name = match shamt {
                0 => "clz",
                1 => "ctz",
                2 => "cpop",
                4 => "sext.b",
                5 => "sext.h",
                _ => return None,
            };
            format!("{name} {}, {}", reg(d), reg(s1))
        }
        5 if f7 == 0x30 && extensions.zbb => format!("rori {}, {}, {shamt}", reg(d), reg(s1)),
        // orc.b and RV32's rev8, each one whole immediate.
        5 if word >> 20 == 0x287 && extensions.zbb => format!("orc.b {}, {}", reg(d), reg(s1)),
        5 if word >> 20 == 0x698 && extensions.zbb => format!("rev8 {}, {}", reg(d), reg(s1)),
        // Zbs's single-bit operations on the bit an immediate names.
        1 if f7 == 0x24 && extensions.zbs => format!("bclri {}, {}, {shamt}", reg(d), reg(s1)),
        5 if f7 == 0x24 && extensions.zbs => format!("bexti {}, {}, {shamt}", reg(d), reg(s1)),
        1 if f7 == 0x34 && extensions.zbs => format!("binvi {}, {}, {shamt}", reg(d), reg(s1)),
        1 if f7 == 0x14 && extensions.zbs => format!("bseti {}, {}, {shamt}", reg(d), reg(s1)),
        _ => return None,
    })
}

/// An integer register-register instruction (section 2.4), a multiply or divide (Chapter 7), or one
/// of the bit manipulation extensions' (version 20250508, section 29.4).
fn op(d: u32, s1: u32, s2: u32, f3: u32, f7: u32, extensions: Extensions) -> Option<String> {
    // Zbb's zero extension of a halfword, which names no second register: RV32's form.
    if (f7, f3, s2) == (0x04, 4, 0) && extensions.zbb {
        return Some(format!("zext.h {}, {}", reg(d), reg(s1)));
    }
    let Extensions { zba, zbb, zbc, zbs, .. } = extensions;
    let name = match (f7, f3) {
        (0x10, 2) if zba => "sh1add",
        (0x10, 4) if zba => "sh2add",
        (0x10, 6) if zba => "sh3add",
        (0x20, 4) if zbb => "xnor",
        (0x20, 6) if zbb => "orn",
        (0x20, 7) if zbb => "andn",
        (0x05, 4) if zbb => "min",
        (0x05, 5) if zbb => "minu",
        (0x05, 6) if zbb => "max",
        (0x05, 7) if zbb => "maxu",
        (0x30, 1) if zbb => "rol",
        (0x30, 5) if zbb => "ror",
        (0x05, 1) if zbc => "clmul",
        (0x05, 2) if zbc => "clmulr",
        (0x05, 3) if zbc => "clmulh",
        (0x24, 1) if zbs => "bclr",
        (0x24, 5) if zbs => "bext",
        (0x34, 1) if zbs => "binv",
        (0x14, 1) if zbs => "bset",
        (0, 0) => "add",
        (0x20, 0) => "sub",
        (0, 1) => "sll",
        (0, 2) => "slt",
        (0, 3) => "sltu",
        (0, 4) => "xor",
        (0, 5) => "srl",
        (0x20, 5) => "sra",
        (0, 6) => "or",
        (0, 7) => "and",
        (1, _) => ["mul", "mulh", "mulhsu", "mulhu", "div", "divu", "rem", "remu"][f3 as usize],
        _ => return None,
    };
    // The handbook's forms with a zero operand (Table 25.2).
    Some(match (name, s1, s2) {
        ("sub", 0, _) => format!("neg {}, {}", reg(d), reg(s2)),
        ("sltu", 0, _) => format!("snez {}, {}", reg(d), reg(s2)),
        ("slt", _, 0) => format!("sltz {}, {}", reg(d), reg(s1)),
        ("slt", 0, _) => format!("sgtz {}, {}", reg(d), reg(s2)),
        _ => format!("{name} {}, {}, {}", reg(d), reg(s1), reg(s2)),
    })
}

/// A single-precision computation, conversion, move, comparison or classification (version 20250508,
/// sections 20.6 to 20.9), `funct7` naming the operation and format 00 single precision.
fn op_fp(d: u32, s1: u32, s2: u32, f3: u32, f7: u32) -> Option<String> {
    let (fd, fs1, fs2) = (freg(d), freg(s1), freg(s2));
    Some(match (f7, f3, s2) {
        (0x00, _, _) => format!("fadd.s {fd}, {fs1}, {fs2}{}", rounding(f3)?),
        (0x04, _, _) => format!("fsub.s {fd}, {fs1}, {fs2}{}", rounding(f3)?),
        (0x08, _, _) => format!("fmul.s {fd}, {fs1}, {fs2}{}", rounding(f3)?),
        (0x0C, _, _) => format!("fdiv.s {fd}, {fs1}, {fs2}{}", rounding(f3)?),
        (0x2C, _, 0) => format!("fsqrt.s {fd}, {fs1}{}", rounding(f3)?),
        // The handbook's copy, negation and absolute value (version 20191213, Table 25.2): a sign
        // injection from the register itself.
        (0x10, 0, _) if s1 == s2 => format!("fmv.s {fd}, {fs1}"),
        (0x10, 1, _) if s1 == s2 => format!("fneg.s {fd}, {fs1}"),
        (0x10, 2, _) if s1 == s2 => format!("fabs.s {fd}, {fs1}"),
        (0x10, 0..=2, _) => format!("{} {fd}, {fs1}, {fs2}", ["fsgnj.s", "fsgnjn.s", "fsgnjx.s"][f3 as usize]),
        (0x14, 0 | 1, _) => format!("{} {fd}, {fs1}, {fs2}", ["fmin.s", "fmax.s"][f3 as usize]),
        (0x50, 0..=2, _) => format!("{} {}, {fs1}, {fs2}", ["fle.s", "flt.s", "feq.s"][f3 as usize], reg(d)),
        (0x60, _, 0 | 1) => format!("{} {}, {fs1}{}", ["fcvt.w.s", "fcvt.wu.s"][s2 as usize], reg(d), rounding(f3)?),
        (0x68, _, 0 | 1) => format!("{} {fd}, {}{}", ["fcvt.s.w", "fcvt.s.wu"][s2 as usize], reg(s1), rounding(f3)?),
        (0x70, 0, 0) => format!("fmv.x.w {}, {fs1}", reg(d)),
        (0x70, 1, 0) => format!("fclass.s {}, {fs1}", reg(d)),
        (0x78, 0, 0) => format!("fmv.w.x {fd}, {}", reg(s1)),
        _ => return None,
    })
}

/// A memory fence: `fence` alone for all of the predecessor and successor sets, and each set by its
/// letters otherwise (section 2.7).
fn fence(word: u32) -> String {
    let set = |bits: u32| -> String {
        let letters: String =
            ["i", "o", "r", "w"].iter().enumerate().filter(|(index, _)| bits & (8 >> index) != 0).map(|(_, letter)| *letter).collect();
        if letters.is_empty() { String::from("0") } else { letters }
    };
    let (fm, predecessor, successor) = (word >> 28, (word >> 24) & 15, (word >> 20) & 15);
    match (fm, predecessor, successor) {
        (8, 3, 3) => String::from("fence.tso"),
        (0, 15, 15) => String::from("fence"),
        _ => format!("fence {}, {}", set(predecessor), set(successor)),
    }
}

/// An environment call or breakpoint, a trap return or wait (privileged architecture, section 3.3),
/// or a CSR instruction (Chapter 9).
fn system(word: u32, d: u32, s1: u32, f3: u32) -> Option<String> {
    if f3 == 0 {
        return Some(String::from(match word {
            0x0000_0073 => "ecall",
            0x0010_0073 => "ebreak",
            0x1020_0073 => "sret",
            0x3020_0073 => "mret",
            0x1050_0073 => "wfi",
            _ => return None,
        }));
    }
    let number = word >> 20;
    let csr = csr_name(number);
    // The handbook's reads of the counters, and its forms for the floating-point CSRs (Table 25.3):
    // a read of the register, and a swap with it, or a write alone.
    let floating = match number {
        0x001 => Some(("frflags", "fsflags")),
        0x002 => Some(("frrm", "fsrm")),
        0x003 => Some(("frcsr", "fscsr")),
        _ => None,
    };
    match (f3, d, s1, floating) {
        (2, _, 0, _) if matches!(number, 0xC00..=0xC02 | 0xC80..=0xC82) => return Some(format!("rd{csr} {}", reg(d))),
        (2, _, 0, Some((read, _))) => return Some(format!("{read} {}", reg(d))),
        (1, 0, _, Some((_, write))) => return Some(format!("{write} {}", reg(s1))),
        (1, _, _, Some((_, write))) => return Some(format!("{write} {}, {}", reg(d), reg(s1))),
        _ => {}
    }
    // The handbook's forms that read or write alone (Table 25.3).
    Some(match (f3, d, s1) {
        (2, _, 0) => format!("csrr {}, {csr}", reg(d)),
        (1, 0, _) => format!("csrw {csr}, {}", reg(s1)),
        (2, 0, _) => format!("csrs {csr}, {}", reg(s1)),
        (3, 0, _) => format!("csrc {csr}, {}", reg(s1)),
        (5, 0, _) => format!("csrwi {csr}, {s1}"),
        (6, 0, _) => format!("csrsi {csr}, {s1}"),
        (7, 0, _) => format!("csrci {csr}, {s1}"),
        (1, _, _) => format!("csrrw {}, {csr}, {}", reg(d), reg(s1)),
        (2, _, _) => format!("csrrs {}, {csr}, {}", reg(d), reg(s1)),
        (3, _, _) => format!("csrrc {}, {csr}, {}", reg(d), reg(s1)),
        (5, _, _) => format!("csrrwi {}, {csr}, {s1}", reg(d)),
        (6, _, _) => format!("csrrsi {}, {csr}, {s1}", reg(d)),
        (7, _, _) => format!("csrrci {}, {csr}, {s1}", reg(d)),
        _ => return None,
    })
}

/// A CSR's name where the privileged architecture's listing gives one (section 2.2, Tables 2.2 and
/// 2.5), for the floating-point registers, the user counters, the machine-mode registers and the
/// debug registers, and the table jump base, `jvt` (the Unprivileged ISA, version 20250508, section
/// 28.14.3); its number otherwise.
fn csr_name(number: u32) -> String {
    let name = match number {
        0x001 => "fflags",
        0x002 => "frm",
        0x003 => "fcsr",
        0x017 => "jvt",
        0xC00 => "cycle",
        0xC01 => "time",
        0xC02 => "instret",
        0xC80 => "cycleh",
        0xC81 => "timeh",
        0xC82 => "instreth",
        0xF11 => "mvendorid",
        0xF12 => "marchid",
        0xF13 => "mimpid",
        0xF14 => "mhartid",
        0x300 => "mstatus",
        0x301 => "misa",
        0x302 => "medeleg",
        0x303 => "mideleg",
        0x304 => "mie",
        0x305 => "mtvec",
        0x306 => "mcounteren",
        0x320 => "mcountinhibit",
        0x340 => "mscratch",
        0x341 => "mepc",
        0x342 => "mcause",
        0x343 => "mtval",
        0x344 => "mip",
        0xB00 => "mcycle",
        0xB02 => "minstret",
        0xB80 => "mcycleh",
        0xB82 => "minstreth",
        0x7A0 => "tselect",
        0x7A1 => "tdata1",
        0x7A2 => "tdata2",
        0x7A3 => "tdata3",
        0x7B0 => "dcsr",
        0x7B1 => "dpc",
        0x7B2 => "dscratch0",
        0x7B3 => "dscratch1",
        0x3A0..=0x3A3 => return format!("pmpcfg{}", number - 0x3A0),
        0x3B0..=0x3BF => return format!("pmpaddr{}", number - 0x3B0),
        _ => return format!("0x{number:x}"),
    };
    String::from(name)
}

/// An atomic memory operation on a word (Chapter 8), with its ordering bits as suffixes.
fn atomic(word: u32, d: u32, s1: u32, s2: u32) -> Option<String> {
    let order = match (word >> 25) & 3 {
        0 => "",
        1 => ".rl",
        2 => ".aq",
        _ => ".aqrl",
    };
    Some(match word >> 27 {
        0x02 if s2 == 0 => format!("lr.w{order} {}, ({})", reg(d), reg(s1)),
        0x03 => format!("sc.w{order} {}, {}, ({})", reg(d), reg(s2), reg(s1)),
        funct5 => {
            let name = match funct5 {
                0x01 => "amoswap",
                0x00 => "amoadd",
                0x04 => "amoxor",
                0x0C => "amoand",
                0x08 => "amoor",
                0x10 => "amomin",
                0x14 => "amomax",
                0x18 => "amominu",
                0x1C => "amomaxu",
                _ => return None,
            };
            format!("{name}.w{order} {}, {}, ({})", reg(d), reg(s2), reg(s1))
        }
    })
}


/// The register a 3-bit field names: x8 to x15 (section 16.2, Table 16.2).
fn prime(field: u16) -> u32 {
    8 + u32::from(field & 7)
}

/// The 6-bit immediate of C.ADDI, C.LI and C.ANDI: bit 5 from bit 12, bits 4:0 from 6:2.
fn ci_imm(half: u16) -> i32 {
    signed((u32::from(half >> 7) & 0x20) | (u32::from(half >> 2) & 0x1F), 6)
}

/// The jump offset of C.J and C.JAL: offset[11|4|9:8|10|6|7|3:1|5] from bits 12:2.
fn cj_offset(half: u16) -> i32 {
    let half = u32::from(half);
    signed(
        ((half >> 1) & 0x800)
            | ((half >> 7) & 0x10)
            | ((half >> 1) & 0x300)
            | ((half << 2) & 0x400)
            | ((half >> 1) & 0x40)
            | ((half << 1) & 0x80)
            | ((half >> 2) & 0xE)
            | ((half << 3) & 0x20),
        12,
    )
}

/// The branch offset of C.BEQZ and C.BNEZ: offset[8|4:3] from bits 12:10, offset[7:6|2:1|5] from
/// bits 6:2.
fn cb_offset(half: u16) -> i32 {
    let half = u32::from(half);
    signed(((half >> 4) & 0x100) | ((half >> 7) & 0x18) | ((half << 1) & 0xC0) | ((half >> 2) & 6) | ((half << 3) & 0x20), 9)
}

/// The text of the 32-bit instruction a 16-bit one expands to, or of the instruction itself where it
/// expands to none; `None` for a reserved encoding, or one of an extension the hart lacks.
fn decode16(address: u32, half: u16, extensions: Extensions, name_at: &dyn Fn(u32) -> Option<(String, u32)>) -> Option<String> {
    // The all-zero halfword is the defined illegal instruction (sections 1.5 and 16.5).
    if half == 0 {
        return Some(String::from("unimp"));
    }
    let funct3 = half >> 13;
    let rd_full = u32::from(half >> 7) & 31;
    let rs2_full = u32::from(half >> 2) & 31;
    let (rs1_short, rd_short) = (prime(half >> 7), prime(half >> 2));
    match (half & 3, funct3) {
        // Quadrant 0.
        (0, 0) => {
            // C.ADDI4SPN: nzuimm[5:4|9:6|2|3] from bits 12:5; zero is reserved.
            let half32 = u32::from(half);
            let imm = ((half32 >> 7) & 0x30) | ((half32 >> 1) & 0x3C0) | ((half32 >> 4) & 4) | ((half32 >> 2) & 8);
            if imm == 0 {
                return None;
            }
            Some(format!("addi {}, sp, {imm}", reg(rd_short)))
        }
        (0, 2) => Some(format!("lw {}, {}({})", reg(rd_short), word_offset(half), reg(rs1_short))),
        (0, 6) => Some(format!("sw {}, {}({})", reg(rd_short), word_offset(half), reg(rs1_short))),
        // C.FLW and C.FSW, RV32's with F (Zcf, version 20250508, section 28.6).
        (0, 3) if extensions.f => Some(format!("flw {}, {}({})", freg(rd_short), word_offset(half), reg(rs1_short))),
        (0, 7) if extensions.f => Some(format!("fsw {}, {}({})", freg(rd_short), word_offset(half), reg(rs1_short))),
        (0, 4) if extensions.zcb => zcb_load_store(half),
        // Quadrant 1.
        (1, 0) => {
            // C.ADDI, and C.NOP when it names x0 with a zero immediate.
            let imm = ci_imm(half);
            match (rd_full, imm) {
                (0, 0) => Some(String::from("nop")),
                _ => Some(format!("addi {}, {}, {imm}", reg(rd_full), reg(rd_full))),
            }
        }
        (1, 1) => Some(format!("jal {}", target(address, cj_offset(half), name_at))),
        (1, 2) => Some(format!("li {}, {}", reg(rd_full), ci_imm(half))),
        (1, 3) if rd_full == 2 => {
            // C.ADDI16SP: nzimm[9] from bit 12, nzimm[4|6|8:7|5] from bits 6:2; zero is reserved.
            let half32 = u32::from(half);
            let imm = signed(
                ((half32 >> 3) & 0x200) | ((half32 >> 2) & 0x10) | ((half32 << 1) & 0x40) | ((half32 << 4) & 0x180) | ((half32 << 3) & 0x20),
                10,
            );
            if imm == 0 {
                return None;
            }
            Some(format!("addi sp, sp, {imm}"))
        }
        (1, 3) => {
            // C.LUI: nzimm[17] from bit 12, nzimm[16:12] from bits 6:2; zero is reserved.
            let imm = ci_imm(half);
            if imm == 0 {
                return None;
            }
            Some(format!("lui {}, 0x{:x}", reg(rd_full), (imm as u32) & 0xF_FFFF))
        }
        // Zcb's extensions, not and multiply: bits 12:10 111, where RV64 has C.SUBW and C.ADDW.
        (1, 4) if (half >> 10) & 7 == 7 && extensions.zcb => zcb_unary(half, extensions),
        (1, 4) => {
            let rd = rs1_short;
            match (half >> 10) & 3 {
                // C.SRLI and C.SRAI; a sixth shift bit is reserved on RV32 (section 16.5).
                0 | 1 if half & 0x1000 != 0 => None,
                0 => Some(format!("srli {}, {}, {}", reg(rd), reg(rd), rs2_full)),
                1 => Some(format!("srai {}, {}, {}", reg(rd), reg(rd), rs2_full)),
                2 => Some(format!("andi {}, {}, {}", reg(rd), reg(rd), ci_imm(half))),
                // C.SUB, C.XOR, C.OR and C.AND; with bit 12 set they are RV64's and reserved here.
                _ if half & 0x1000 != 0 => None,
                _ => {
                    let name = ["sub", "xor", "or", "and"][usize::from((half >> 5) & 3)];
                    Some(format!("{name} {}, {}, {}", reg(rd), reg(rd), reg(rd_short)))
                }
            }
        }
        (1, 5) => Some(format!("j {}", target(address, cj_offset(half), name_at))),
        (1, 6) => Some(format!("beqz {}, {}", reg(rs1_short), target(address, cb_offset(half), name_at))),
        (1, 7) => Some(format!("bnez {}, {}", reg(rs1_short), target(address, cb_offset(half), name_at))),
        // Quadrant 2.
        (2, 0) => {
            // C.SLLI; a sixth shift bit is reserved on RV32.
            if half & 0x1000 != 0 {
                return None;
            }
            Some(format!("slli {}, {}, {rs2_full}", reg(rd_full), reg(rd_full)))
        }
        // C.LWSP; x0 is reserved.
        (2, 2) if rd_full == 0 => None,
        (2, 2) => Some(format!("lw {}, {}(sp)", reg(rd_full), sp_load_offset(half))),
        // C.FLWSP and C.FSWSP, RV32's with F (Zcf).
        (2, 3) if extensions.f => Some(format!("flw {}, {}(sp)", freg(rd_full), sp_load_offset(half))),
        (2, 7) if extensions.f => Some(format!("fsw {}, {}(sp)", freg(rs2_full), sp_store_offset(half))),
        // Zcmp's and Zcmt's row, C.FSDSP's on a hart with D.
        (2, 5) => push_pop_or_table_jump(half, extensions),
        (2, 4) => match (half & 0x1000 != 0, rd_full, rs2_full) {
            // C.JR; x0 is reserved.
            (false, 0, 0) => None,
            (false, 1, 0) => Some(String::from("ret")),
            (false, _, 0) => Some(format!("jr {}", reg(rd_full))),
            // C.MV.
            (false, _, _) => Some(format!("mv {}, {}", reg(rd_full), reg(rs2_full))),
            (true, 0, 0) => Some(String::from("ebreak")),
            // C.JALR.
            (true, _, 0) => Some(format!("jalr {}", reg(rd_full))),
            // C.ADD.
            (true, _, _) => Some(format!("add {}, {}, {}", reg(rd_full), reg(rd_full), reg(rs2_full))),
        },
        (2, 6) => Some(format!("sw {}, {}(sp)", reg(rs2_full), sp_store_offset(half))),
        _ => None,
    }
}

/// The offset of C.LW, C.SW, C.FLW and C.FSW: uimm[5:3] from bits 12:10, uimm[2] from bit 6,
/// uimm[6] from bit 5.
fn word_offset(half: u16) -> u32 {
    let half = u32::from(half);
    ((half >> 7) & 0x38) | ((half >> 4) & 4) | ((half << 1) & 0x40)
}

/// The offset of C.LWSP and C.FLWSP: uimm[5] from bit 12, uimm[4:2] from bits 6:4, uimm[7:6] from
/// bits 3:2.
fn sp_load_offset(half: u16) -> u32 {
    let half = u32::from(half);
    ((half >> 7) & 0x20) | ((half >> 2) & 0x1C) | ((half << 4) & 0xC0)
}

/// The offset of C.SWSP and C.FSWSP: uimm[5:2] from bits 12:9, uimm[7:6] from bits 8:7.
fn sp_store_offset(half: u16) -> u32 {
    let half = u32::from(half);
    ((half >> 7) & 0x3C) | ((half >> 1) & 0xC0)
}

/// Zcb's byte and halfword loads and stores (version 20250508, section 28.12), each as the
/// instruction it expands to: rs1' from bits 9:7, rd' or rs2' from bits 4:2; a byte's offset takes
/// uimm[0] from bit 6 and uimm[1] from bit 5, a halfword's uimm[1] from bit 5, with bit 6 telling
/// `lh` from `lhu`.
fn zcb_load_store(half: u16) -> Option<String> {
    let (base, data) = (reg(prime(half >> 7)), reg(prime(half >> 2)));
    let byte = ((half >> 6) & 1) | ((half >> 4) & 2);
    let halfword = (half >> 4) & 2;
    let bit6 = half & 0x40 != 0;
    Some(match (half >> 10) & 7 {
        0b000 => format!("lbu {data}, {byte}({base})"),
        0b001 if !bit6 => format!("lhu {data}, {halfword}({base})"),
        0b001 => format!("lh {data}, {halfword}({base})"),
        0b010 => format!("sb {data}, {byte}({base})"),
        0b011 if !bit6 => format!("sh {data}, {halfword}({base})"),
        _ => return None,
    })
}

/// Zcb's zero and sign extensions, `not` and `mul` on rd'/rs1' from bits 9:7 (version 20250508,
/// section 28.12), each as the instruction it expands to. Bits 6:5 11 select by bits 4:2, and 10 is
/// `mul` with rs2' from bits 4:2. The extensions of a byte's sign and of a halfword need Zbb, whose
/// instructions they expand to; RV64's `zext.w` is reserved here.
fn zcb_unary(half: u16, extensions: Extensions) -> Option<String> {
    let rd = reg(prime(half >> 7));
    Some(match ((half >> 5) & 3, (half >> 2) & 7) {
        (0b11, 0b000) => format!("andi {rd}, {rd}, 255"),
        (0b11, 0b001) if extensions.zbb => format!("sext.b {rd}, {rd}"),
        (0b11, 0b010) if extensions.zbb => format!("zext.h {rd}, {rd}"),
        (0b11, 0b011) if extensions.zbb => format!("sext.h {rd}, {rd}"),
        (0b11, 0b101) => format!("not {rd}, {rd}"),
        (0b10, _) => format!("mul {rd}, {rd}, {}", reg(prime(half >> 2))),
        _ => return None,
    })
}

/// Zcmp's pushes, pops and register pair moves, and Zcmt's table jumps (version 20250508, sections
/// 28.13 and 28.14), all in one row of quadrant 2. None expands to a single instruction, so each is
/// shown as itself.
fn push_pop_or_table_jump(half: u16, extensions: Extensions) -> Option<String> {
    let half = u32::from(half);
    let push_or_pop = match (half >> 8) & 0x1F {
        0b11000 => Some("cm.push"),
        0b11010 => Some("cm.pop"),
        0b11100 => Some("cm.popretz"),
        0b11110 => Some("cm.popret"),
        _ => None,
    };
    if let Some(name) = push_or_pop {
        if !extensions.zcmp {
            return None;
        }
        // The registers by rlist, bits 7:4, whose values 0 to 3 are reserved, and the stack
        // adjustment: a base by rlist, and 16 bytes for each step of spimm, bits 3:2 (section
        // 28.13.7, RV32).
        let rlist = (half >> 4) & 0xF;
        let (list, base) = match rlist {
            0..=3 => return None,
            4 => (String::from("ra"), 16),
            5 => (String::from("ra, s0"), 16),
            15 => (String::from("ra, s0-s11"), 64),
            _ => (format!("ra, s0-s{}", rlist - 5), [16, 32, 48][(rlist as usize - 4) / 4]),
        };
        let adjustment = base + 16 * ((half >> 2) & 3);
        let sign = if name == "cm.push" { "-" } else { "" };
        return Some(format!("{name} {{{list}}}, {sign}{adjustment}"));
    }
    match (half >> 10) & 7 {
        // cm.mvsa01 and cm.mva01s, r1s' from bits 9:7 and r2s' from bits 4:2; cm.mvsa01 is legal
        // only for two different registers (section 28.13.11).
        0b011 if extensions.zcmp => {
            let (first, second) = ((half >> 7) & 7, (half >> 2) & 7);
            match (half >> 5) & 3 {
                0b01 if first != second => Some(format!("cm.mvsa01 {}, {}", sreg(first), sreg(second))),
                0b11 => Some(format!("cm.mva01s {}, {}", sreg(first), sreg(second))),
                _ => None,
            }
        }
        // The table jumps by index, bits 9:2: `cm.jt` below 32, `cm.jalt` from it (section 28.14.4).
        0b000 if extensions.zcmt => {
            let index = (half >> 2) & 0xFF;
            Some(if index < 32 { format!("cm.jt {index}") } else { format!("cm.jalt {index}") })
        }
        _ => None,
    }
}

/// The register an sreg field of Zcmp's names: s0 and s1, then s2 to s7 (version 20250508, section
/// 28.13.11).
fn sreg(field: u32) -> &'static str {
    reg(if field < 2 { 8 + field } else { 16 + field })
}

#[cfg(test)]
mod tests;
