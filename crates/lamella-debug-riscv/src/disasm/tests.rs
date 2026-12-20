//! The decoder against encodings an assembler wrote. Each expected text is the instruction as it was
//! written, under the assembly programmer's handbook's pseudoinstruction where one applies (the RISC-V
//! Unprivileged ISA, version 20191213, Chapter 25), with a compressed instruction written as its
//! expansion (section 16.8).

use super::{Decoded, Extensions, decode};

fn nowhere(_: u32) -> Option<(String, u32)> {
    None
}

/// Every extension the decoder knows beyond RV32IMAC.
const ALL: Extensions =
    Extensions { f: true, zcb: true, zcmp: true, zcmt: true, zba: true, zbb: true, zbc: true, zbs: true };

/// A 32-bit word on a hart with none of the extensions beyond RV32IMAC, as an ESP32-C6's harts are.
fn read32(address: u32, word: u32) -> Decoded {
    read32_on(Extensions::default(), address, word)
}

fn read32_on(extensions: Extensions, address: u32, word: u32) -> Decoded {
    decode(address, word as u16, (word >> 16) as u16, extensions, &nowhere)
}

/// A halfword on a hart with none of the extensions beyond RV32IMAC.
fn read16(address: u32, half: u16) -> Decoded {
    read16_on(Extensions::default(), address, half)
}

fn read16_on(extensions: Extensions, address: u32, half: u16) -> Decoded {
    decode(address, half, 0, extensions, &nowhere)
}

/// A 32-bit form of each RV32I, M, A, Zicsr and Zifencei instruction and of each machine-mode
/// privileged one, with the immediates at the ends of their ranges.
const WORDS: [(u32, &str); 90] = [
    (0xfffff537, "lui a0, 0xfffff"),
    (0x12345297, "auipc t0, 0x12345"),
    (0x00008067, "ret"),
    (0x00028067, "jr t0"),
    (0x00850067, "jr 8(a0)"),
    (0x000780e7, "jalr a5"),
    (0xff0780e7, "jalr -16(a5)"),
    (0x80060367, "jalr t1, -2048(a2)"),
    (0xfff58503, "lb a0, -1(a1)"),
    (0x7ff69603, "lh a2, 2047(a3)"),
    (0x80012703, "lw a4, -2048(sp)"),
    (0x00004783, "lbu a5, 0(zero)"),
    (0x0069d903, "lhu s2, 6(s3)"),
    (0xff4a8fa3, "sb s4, -1(s5)"),
    (0x7f6b9fa3, "sh s6, 2047(s7)"),
    (0x818ca023, "sw s8, -2048(s9)"),
    (0x00000013, "nop"),
    (0x80000513, "li a0, -2048"),
    (0x00060593, "mv a1, a2"),
    (0x7ff70693, "addi a3, a4, 2047"),
    (0xfff82793, "slti a5, a6, -1"),
    (0x00193893, "seqz a7, s2"),
    (0x007ebe13, "sltiu t3, t4, 7"),
    (0xffffcf13, "not t5, t6"),
    (0x003dcd13, "xori s10, s11, 3"),
    (0xffb16093, "ori ra, sp, -5"),
    (0x0ff27193, "andi gp, tp, 255"),
    (0x01f31293, "slli t0, t1, 31"),
    (0x00145393, "srli t2, s0, 1"),
    (0x40f55493, "srai s1, a0, 15"),
    (0x00c58533, "add a0, a1, a2"),
    (0x40f706b3, "sub a3, a4, a5"),
    (0x41100833, "neg a6, a7"),
    (0x01499933, "sll s2, s3, s4"),
    (0x000b2ab3, "sltz s5, s6"),
    (0x01802bb3, "sgtz s7, s8"),
    (0x01bd2cb3, "slt s9, s10, s11"),
    (0x01d03e33, "snez t3, t4"),
    (0x001fbf33, "sltu t5, t6, ra"),
    (0x0041c133, "xor sp, gp, tp"),
    (0x007352b3, "srl t0, t1, t2"),
    (0x40a4d433, "sra s0, s1, a0"),
    (0x00d665b3, "or a1, a2, a3"),
    (0x0107f733, "and a4, a5, a6"),
    (0x02c58533, "mul a0, a1, a2"),
    (0x02f716b3, "mulh a3, a4, a5"),
    (0x0328a833, "mulhsu a6, a7, s2"),
    (0x035a39b3, "mulhu s3, s4, s5"),
    (0x038bcb33, "div s6, s7, s8"),
    (0x03bd5cb3, "divu s9, s10, s11"),
    (0x03eeee33, "rem t3, t4, t5"),
    (0x0220ffb3, "remu t6, ra, sp"),
    (0x0ff0000f, "fence"),
    (0x0310000f, "fence rw, w"),
    (0x0840000f, "fence i, o"),
    (0x8330000f, "fence.tso"),
    (0x0000100f, "fence.i"),
    (0x00000073, "ecall"),
    (0x00100073, "ebreak"),
    (0x30200073, "mret"),
    (0x10200073, "sret"),
    (0x10500073, "wfi"),
    (0x30059573, "csrrw a0, mstatus, a1"),
    (0x30502673, "csrr a2, mtvec"),
    (0x34169073, "csrw mepc, a3"),
    (0x30472073, "csrs mie, a4"),
    (0x3447b073, "csrc mip, a5"),
    (0x3428b873, "csrrc a6, mcause, a7"),
    (0x3402d073, "csrwi mscratch, 5"),
    (0x30046073, "csrsi mstatus, 8"),
    (0x30047073, "csrci mstatus, 8"),
    (0x7c0fd973, "csrrwi s2, 0x7c0, 31"),
    (0x7b10e9f3, "csrrsi s3, dpc, 1"),
    (0xf1402af3, "csrr s5, mhartid"),
    (0xc0002b73, "rdcycle s6"),
    (0x3bf022f3, "csrr t0, pmpaddr15"),
    (0x3a231073, "csrw pmpcfg2, t1"),
    (0x1005a52f, "lr.w a0, (a1)"),
    (0x1406a62f, "lr.w.aq a2, (a3)"),
    (0x18f8272f, "sc.w a4, a5, (a6)"),
    (0x1b29a8af, "sc.w.rl a7, s2, (s3)"),
    (0x0e63a2af, "amoswap.w.aqrl t0, t1, (t2)"),
    (0x0095242f, "amoadd.w s0, s1, (a0)"),
    (0x20c6a5af, "amoxor.w a1, a2, (a3)"),
    (0x60f8272f, "amoand.w a4, a5, (a6)"),
    (0x4529a8af, "amoor.w.aq a7, s2, (s3)"),
    (0x815b2a2f, "amomin.w s4, s5, (s6)"),
    (0xa18cabaf, "amomax.w s7, s8, (s9)"),
    (0xc1be2d2f, "amominu.w s10, s11, (t3)"),
    (0xe3efaeaf, "amomaxu.w.rl t4, t5, (t6)"),
];

#[test]
fn every_32_bit_form_reads_as_it_was_written() {
    for (word, text) in WORDS {
        assert_eq!(read32(0, word), Decoded { length: 4, text: text.into() }, "{word:#010x}");
    }
}

/// Each compressed form, with its immediates at the ends of their ranges, as the instruction it
/// expands to.
const HALFWORDS: [(u16, &str); 25] = [
    (0x1fe8, "addi a0, sp, 1020"),
    (0x0044, "addi s1, sp, 4"),
    (0x5f7c, "lw a5, 124(a4)"),
    (0x4080, "lw s0, 0(s1)"),
    (0xc2b0, "sw a2, 64(a3)"),
    (0x617d, "addi sp, sp, 496"),
    (0x7101, "addi sp, sp, -512"),
    (0x7481, "lui s1, 0xfffe0"),
    (0x62fd, "lui t0, 0x1f"),
    (0x82fd, "srli a3, a3, 31"),
    (0x8705, "srai a4, a4, 1"),
    (0x9801, "andi s0, s0, -32"),
    (0x8bfd, "andi a5, a5, 31"),
    (0x8d0d, "sub a0, a0, a1"),
    (0x8e55, "or a2, a2, a3"),
    (0x8cfd, "and s1, s1, a5"),
    (0x0ffe, "slli t6, t6, 31"),
    (0x9882, "jalr a7"),
    (0x0001, "nop"),
    (0x53fe, "lw t2, 252(sp)"),
    (0xdfee, "sw s11, 252(sp)"),
    (0x5881, "li a7, -32"),
    (0x437d, "li t1, 31"),
    (0x8e76, "mv t3, t4"),
    (0x910e, "add sp, sp, gp"),
];

#[test]
fn every_compressed_form_reads_as_the_instruction_it_expands_to() {
    for (half, text) in HALFWORDS {
        assert_eq!(read16(0, half), Decoded { length: 2, text: text.into() }, "{half:#06x}");
    }
}

/// Branches and jumps at the ends of their reach, each at the address it was assembled at:
/// (address, encoding, where it goes).
const REACH: [(u32, u32, &str); 11] = [
    (0x04, 0x2ffd, "jal 0x00000802"),
    (0x06, 0x3001, "jal 0xfffff806"),
    (0x08, 0xd001, "beqz s0, 0xffffff08"),
    (0x0a, 0xeffd, "bnez a5, 0x00000108"),
    (0x0c, 0xb001, "j 0xfffff80c"),
    (0x0e, 0xa801, "j 0x0000001e"),
    (0x10, 0x80b5_0063, "beq a0, a1, 0xfffff010"),
    (0x14, 0x7e02_dfe3, "bgez t0, 0x00001012"),
    (0x18, 0x0090_4463, "bgtz s1, 0x00000020"),
    (0x1c, 0x7fff_f0ef, "jal 0x0010001a"),
    (0x20, 0x8000_036f, "jal t1, 0xfff00020"),
];

#[test]
fn a_branch_or_jump_shows_where_it_goes_at_both_ends_of_its_reach() {
    for (address, encoding, text) in REACH {
        let decoded = decode(address, encoding as u16, (encoding >> 16) as u16, Extensions::default(), &nowhere);
        assert_eq!(decoded.text, text, "{encoding:#x} at {address:#x}");
    }
}

/// The ESP32-C6 test program `usb-jtag-unwind` runs (`examples/c6-unwind-program` beside the
/// tool), as its linker placed it: (address, encoding, text).
const COMPILED: [(u32, u32, &str); 30] = [
    (0x4086_0000, 0x9002, "ebreak"),
    (0x4086_0002, 0xffff_f06f, "j 0x40860000 <trap>"),
    (0x4086_0006, 0x1141, "addi sp, sp, -16"),
    (0x4086_0008, 0xc606, "sw ra, 12(sp)"),
    (0x4086_000a, 0xc422, "sw s0, 8(sp)"),
    (0x4086_000c, 0x4401, "li s0, 0"),
    (0x4086_000e, 0x8522, "mv a0, s0"),
    (0x4086_0010, 0x0000_0097, "auipc ra, 0x0"),
    (0x4086_0014, 0x0240_80e7, "jalr 36(ra)"),
    (0x4086_0018, 0x942a, "add s0, s0, a0"),
    (0x4086_001a, 0xbfd5, "j 0x4086000e <_start+0x8>"),
    (0x4086_001c, 0x6585, "lui a1, 0x1"),
    (0x4086_001e, 0xfa05_8593, "addi a1, a1, -96"),
    (0x4086_0022, 0xc981, "beqz a1, 0x40860032 <inner+0x16>"),
    (0x4086_0024, 0x0055_1613, "slli a2, a0, 5"),
    (0x4086_0028, 0x40a6_0533, "sub a0, a2, a0"),
    (0x4086_002c, 0x051d, "addi a0, a0, 7"),
    (0x4086_002e, 0x15fd, "addi a1, a1, -1"),
    (0x4086_0030, 0xf9f5, "bnez a1, 0x40860024 <inner+0x8>"),
    (0x4086_0032, 0x8082, "ret"),
    (0x4086_0034, 0x1141, "addi sp, sp, -16"),
    (0x4086_0036, 0xc606, "sw ra, 12(sp)"),
    (0x4086_0038, 0xc422, "sw s0, 8(sp)"),
    (0x4086_003a, 0x0000_0097, "auipc ra, 0x0"),
    (0x4086_003e, 0xfe20_80e7, "jalr -30(ra)"),
    (0x4086_0042, 0x842a, "mv s0, a0"),
    (0x4086_004c, 0x8d21, "xor a0, a0, s0"),
    (0x4086_004e, 0x40b2, "lw ra, 12(sp)"),
    (0x4086_0050, 0x4422, "lw s0, 8(sp)"),
    (0x4086_0052, 0x0141, "addi sp, sp, 16"),
];

#[test]
fn a_compiled_program_reads_as_its_source_with_its_functions_named() {
    let functions = [(0x4086_0000, 0x4086_0006, "trap"), (0x4086_0006, 0x4086_001c, "_start"), (0x4086_001c, 0x4086_0034, "inner")];
    let name_at = |at: u32| -> Option<(String, u32)> {
        functions.iter().find(|(start, end, _)| (*start..*end).contains(&at)).map(|(start, _, name)| ((*name).to_string(), at - start))
    };
    for (address, encoding, text) in COMPILED {
        let decoded = decode(address, encoding as u16, (encoding >> 16) as u16, Extensions::default(), &name_at);
        assert_eq!(decoded.text, text, "{encoding:#x} at {address:#x}");
        assert_eq!(decoded.length, if encoding & 3 == 3 { 4 } else { 2 }, "{encoding:#x} at {address:#x}");
    }
}

#[test]
fn the_all_zero_halfword_is_the_defined_illegal_instruction() {
    assert_eq!(read16(0, 0), Decoded { length: 2, text: "unimp".into() });
}

/// Reserved compressed encodings, and those of another extension (the floating-point loads and
/// stores), read as the halfword they are.
#[test]
fn a_reserved_or_foreign_compressed_encoding_reads_as_data() {
    for half in [
        0x0010u16, // C.ADDI4SPN, a zero immediate
        0x6101,    // C.ADDI16SP, a zero immediate
        0x6501,    // C.LUI, a zero immediate
        0x4002,    // C.LWSP to x0
        0x8002,    // C.JR from x0
        0x9005,    // C.SRLI with a sixth shift bit
        0x9405,    // C.SRAI with a sixth shift bit
        0x1506,    // C.SLLI with a sixth shift bit
        0x9c05,    // C.SUBW, an RV64 instruction
        0x9c25,    // C.ADDW, an RV64 instruction
        0x8000,    // the reserved row of quadrant 0
        0x2000,    // C.FLD
        0x6000,    // C.FLW
        0xa000,    // C.FSD
        0xe000,    // C.FSW
        0x2002,    // C.FLDSP
        0x6002,    // C.FLWSP
        0xa002,    // C.FSDSP
        0xe002,    // C.FSWSP
    ] {
        assert_eq!(read16(0, half), Decoded { length: 2, text: format!(".half 0x{half:04x}") }, "{half:#06x}");
    }
}

/// Words no set here defines read as the word they are, and stay four bytes long.
#[test]
fn an_undefined_32_bit_encoding_reads_as_data() {
    for word in [
        0x0005_2007u32, // a floating-point load
        0x0205_1513,    // SLLI with a sixth shift bit
        0x04b5_0533,    // OP with a funct7 no set here defines
        0x00b5_352f,    // an atomic on a doubleword
        0x10b5_252f,    // LR.W naming a second source register
        0x28b5_252f,    // an atomic funct5 no set defines
        0x0005_3503,    // LD
        0x0005_6503,    // LWU
        0x0005_3023,    // SD
        0x0005_1067,    // JALR with a funct3 other than zero
        0x0000_2063,    // a branch funct3 no set defines
        0x0000_4073,    // SYSTEM funct3 4
        0x0020_0073,    // a SYSTEM funct3 0 encoding no set here defines
        0x0000_200f,    // MISC-MEM funct3 2
        0x0000_007f,    // an opcode no set defines
    ] {
        assert_eq!(read32(0, word), Decoded { length: 4, text: format!(".word 0x{word:08x}") }, "{word:#010x}");
    }
}

#[test]
fn a_fence_names_its_sets_by_their_letters_and_an_empty_set_as_zero() {
    // FENCE with an empty predecessor set and the successor set i, o: pred 0000, succ 1100.
    assert_eq!(read32(0, 0x00c0_000f).text, "fence 0, io");
}

/// The handbook's counter reads and floating-point CSR forms (Table 25.3), the CSR forms they leave
/// to the plain names, and the table jump base: whatever the hart has, a CSR instruction's text is
/// the instruction's.
const CSR_FORMS: [(u32, &str); 23] = [
    (0xc010_2573, "rdtime a0"),
    (0xc020_25f3, "rdinstret a1"),
    (0xc800_22f3, "rdcycleh t0"),
    (0xc810_2373, "rdtimeh t1"),
    (0xc820_23f3, "rdinstreth t2"),
    (0xc005_1073, "csrw cycle, a0"),
    (0x0030_2573, "frcsr a0"),
    (0x0035_9573, "fscsr a0, a1"),
    (0x0036_1073, "fscsr a2"),
    (0x0020_26f3, "frrm a3"),
    (0x0027_9773, "fsrm a4, a5"),
    (0x0025_9073, "fsrm a1"),
    (0x0010_2873, "frflags a6"),
    (0x0016_9673, "fsflags a2, a3"),
    (0x0018_9073, "fsflags a7"),
    (0x0035_a573, "csrrs a0, fcsr, a1"),
    (0x0026_35f3, "csrrc a1, frm, a2"),
    (0x0011_e673, "csrrsi a2, fflags, 3"),
    (0x0020_d073, "csrwi frm, 1"),
    (0x0170_2773, "csrr a4, jvt"),
    (0x0172_9073, "csrw jvt, t0"),
    (0x0040_2573, "csrr a0, 0x4"),
    (0xc030_2573, "csrr a0, 0xc03"),
];

#[test]
fn a_csr_instruction_reads_as_the_handbooks_form_for_its_register() {
    for (word, text) in CSR_FORMS {
        assert_eq!(read32(0, word), Decoded { length: 4, text: text.into() }, "{word:#010x}");
    }
}

/// A 32-bit form of each F instruction, with the immediates at the ends of their ranges, a rounding
/// mode written where the instruction takes one and none where it is the dynamic one, and the moves
/// between the register files and the comparisons also naming registers of different numbers in
/// the two files, so that one read from the other's field shows.
const F_WORDS: [(u32, &str); 41] = [
    (0xc009_bed3, "fcvt.w.s t4, fs3, rup"),
    (0xc01e_f4d3, "fcvt.wu.s s1, ft9"),
    (0xd00a_f1d3, "fcvt.s.w ft3, s5"),
    (0xd013_9b53, "fcvt.s.wu fs6, t2, rtz"),
    (0xa111_09d3, "fle.s s3, ft2, fa7"),
    (0x8005_2007, "flw ft0, -2048(a0)"),
    (0x7ff1_2787, "flw fa5, 2047(sp)"),
    (0xfe85_afa7, "fsw fs0, -1(a1)"),
    (0x7fff_afa7, "fsw ft11, 2047(t6)"),
    (0x68c5_f543, "fmadd.s fa0, fa1, fa2, fa3"),
    (0x68c5_8543, "fmadd.s fa0, fa1, fa2, fa3, rne"),
    (0x1820_9047, "fmsub.s ft0, ft1, ft2, ft3, rtz"),
    (0x9924_a44b, "fnmsub.s fs0, fs1, fs2, fs3, rdn"),
    (0xb96a_ba4f, "fnmadd.s fs4, fs5, fs6, fs7, rup"),
    (0x00c5_f553, "fadd.s fa0, fa1, fa2"),
    (0x00c5_c553, "fadd.s fa0, fa1, fa2, rmm"),
    (0x09ee_fe53, "fsub.s ft8, ft9, ft10"),
    (0x11ac_9c53, "fmul.s fs8, fs9, fs10, rtz"),
    (0x1918_7dd3, "fdiv.s fs11, fa6, fa7"),
    (0x5802_f253, "fsqrt.s ft4, ft5"),
    (0x5802_9253, "fsqrt.s ft4, ft5, rtz"),
    (0x20c5_8553, "fsgnj.s fa0, fa1, fa2"),
    (0x20f7_16d3, "fsgnjn.s fa3, fa4, fa5"),
    (0x2128_a853, "fsgnjx.s fa6, fa7, fs2"),
    (0x20b5_8553, "fmv.s fa0, fa1"),
    (0x20d6_9653, "fneg.s fa2, fa3"),
    (0x20f7_a753, "fabs.s fa4, fa5"),
    (0x2883_8353, "fmin.s ft6, ft7, fs0"),
    (0x2939_14d3, "fmax.s fs1, fs2, fs3"),
    (0xc005_7553, "fcvt.w.s a0, fa0"),
    (0xc005_1553, "fcvt.w.s a0, fa0, rtz"),
    (0xc015_95d3, "fcvt.wu.s a1, fa1, rtz"),
    (0xe000_02d3, "fmv.x.w t0, ft0"),
    (0xa0b5_2553, "feq.s a0, fa0, fa1"),
    (0xa0d6_1653, "flt.s a2, fa2, fa3"),
    (0xa0f7_0753, "fle.s a4, fa4, fa5"),
    (0xe00d_97d3, "fclass.s a5, fs11"),
    (0xd005_7553, "fcvt.s.w fa0, a0"),
    (0xd005_0553, "fcvt.s.w fa0, a0, rne"),
    (0xd015_f5d3, "fcvt.s.wu fa1, a1"),
    (0xf003_00d3, "fmv.w.x ft1, t1"),
];

#[test]
fn every_f_form_reads_as_it_was_written_on_a_hart_with_f_and_as_data_on_one_without() {
    let f = Extensions { f: true, ..Extensions::default() };
    for (word, text) in F_WORDS {
        assert_eq!(read32_on(f, 0, word), Decoded { length: 4, text: text.into() }, "{word:#010x}");
        assert_eq!(read32(0, word).text, format!(".word 0x{word:08x}"), "{word:#010x} without F");
    }
}

/// One of the bit manipulation extensions.
#[derive(Clone, Copy, Debug)]
enum Zb {
    A,
    B,
    C,
    S,
}

impl Zb {
    /// The extensions with this one alone.
    fn alone(self) -> Extensions {
        self.with(Extensions::default(), true)
    }

    /// Every extension but this one.
    fn all_but(self) -> Extensions {
        self.with(ALL, false)
    }

    fn with(self, mut extensions: Extensions, on: bool) -> Extensions {
        match self {
            Zb::A => extensions.zba = on,
            Zb::B => extensions.zbb = on,
            Zb::C => extensions.zbc = on,
            Zb::S => extensions.zbs = on,
        }
        extensions
    }
}

/// A form of each RV32 instruction of Zba, Zbb, Zbc and Zbs, with its extension.
const B_WORDS: [(Zb, u32, &str); 34] = [
    (Zb::A, 0x20c5_a533, "sh1add a0, a1, a2"),
    (Zb::A, 0x20f7_46b3, "sh2add a3, a4, a5"),
    (Zb::A, 0x2149_e933, "sh3add s2, s3, s4"),
    (Zb::B, 0x4073_72b3, "andn t0, t1, t2"),
    (Zb::B, 0x40a4_e433, "orn s0, s1, a0"),
    (Zb::B, 0x40d6_45b3, "xnor a1, a2, a3"),
    (Zb::B, 0x6007_9713, "clz a4, a5"),
    (Zb::B, 0x6018_9813, "ctz a6, a7"),
    (Zb::B, 0x602b_1a93, "cpop s5, s6"),
    (Zb::B, 0x0b9c_6bb3, "max s7, s8, s9"),
    (Zb::B, 0x0bcd_fd33, "maxu s10, s11, t3"),
    (Zb::B, 0x0bff_4eb3, "min t4, t5, t6"),
    (Zb::B, 0x0a31_50b3, "minu ra, sp, gp"),
    (Zb::B, 0x6042_9213, "sext.b tp, t0"),
    (Zb::B, 0x6053_9313, "sext.h t1, t2"),
    (Zb::B, 0x0804_c433, "zext.h s0, s1"),
    (Zb::B, 0x60c5_9533, "rol a0, a1, a2"),
    (Zb::B, 0x60f7_56b3, "ror a3, a4, a5"),
    (Zb::B, 0x6008_d813, "rori a6, a7, 0"),
    (Zb::B, 0x61f9_d913, "rori s2, s3, 31"),
    (Zb::B, 0x287a_da13, "orc.b s4, s5"),
    (Zb::B, 0x698b_db13, "rev8 s6, s7"),
    (Zb::C, 0x0ac5_9533, "clmul a0, a1, a2"),
    (Zb::C, 0x0af7_36b3, "clmulh a3, a4, a5"),
    (Zb::C, 0x0b28_a833, "clmulr a6, a7, s2"),
    (Zb::S, 0x48c5_9533, "bclr a0, a1, a2"),
    (Zb::S, 0x4807_1693, "bclri a3, a4, 0"),
    (Zb::S, 0x49f7_1693, "bclri a3, a4, 31"),
    (Zb::S, 0x4918_57b3, "bext a5, a6, a7"),
    (Zb::S, 0x4919_d913, "bexti s2, s3, 17"),
    (Zb::S, 0x696a_9a33, "binv s4, s5, s6"),
    (Zb::S, 0x69fc_1b93, "binvi s7, s8, 31"),
    (Zb::S, 0x29bd_1cb3, "bset s9, s10, s11"),
    (Zb::S, 0x281e_9e13, "bseti t3, t4, 1"),
];

#[test]
fn every_bit_manipulation_form_reads_as_written_with_its_extension_and_as_data_with_every_other() {
    for (zb, word, text) in B_WORDS {
        assert_eq!(read32_on(zb.alone(), 0, word), Decoded { length: 4, text: text.into() }, "{word:#010x}");
        assert_eq!(read32_on(zb.all_but(), 0, word).text, format!(".word 0x{word:08x}"), "{word:#010x} without {zb:?}");
    }
}

/// A compressed form of each instruction of Zcf, Zcb, Zcmp and Zcmt, with the extensions it needs,
/// each read as the instruction it expands to where it has one (Zcf and Zcb) and as itself where it
/// has none (Zcmp and Zcmt), with the immediates and register lists at the ends of their ranges.
const ZC_HALFWORDS: [(Extensions, u16, &str); 40] = {
    const F: Extensions = Extensions { f: true, ..NONE };
    const ZCB: Extensions = Extensions { zcb: true, ..NONE };
    const ZCB_ZBB: Extensions = Extensions { zcb: true, zbb: true, ..NONE };
    const ZCMP: Extensions = Extensions { zcmp: true, ..NONE };
    const ZCMT: Extensions = Extensions { zcmt: true, ..NONE };
    const NONE: Extensions =
        Extensions { f: false, zcb: false, zcmp: false, zcmt: false, zba: false, zbb: false, zbc: false, zbs: false };
    [
        (F, 0x6108, "flw fa0, 0(a0)"),
        (F, 0x7c64, "flw fs1, 124(s0)"),
        (F, 0xe33c, "fsw fa5, 64(a4)"),
        (F, 0x6002, "flw ft0, 0(sp)"),
        (F, 0x7dfe, "flw fs11, 252(sp)"),
        (F, 0xfffe, "fsw ft11, 252(sp)"),
        (F, 0xe22a, "fsw fa0, 4(sp)"),
        (ZCB, 0x8188, "lbu a0, 0(a1)"),
        (ZCB, 0x82f0, "lbu a2, 3(a3)"),
        (ZCB, 0x84a0, "lhu s0, 2(s1)"),
        (ZCB, 0x87d8, "lh a4, 0(a5)"),
        (ZCB, 0x85e8, "lh a0, 2(a1)"),
        (ZCB, 0x8ad0, "sb a2, 1(a3)"),
        (ZCB, 0x8824, "sb s1, 2(s0)"),
        (ZCB, 0x8fb8, "sh a4, 2(a5)"),
        (ZCB, 0x9d61, "andi a0, a0, 255"),
        (ZCB_ZBB, 0x9de5, "sext.b a1, a1"),
        (ZCB_ZBB, 0x9c69, "zext.h s0, s0"),
        (ZCB_ZBB, 0x9ced, "sext.h s1, s1"),
        (ZCB, 0x9ff5, "not a5, a5"),
        (ZCB, 0x9e55, "mul a2, a2, a3"),
        (ZCMP, 0xb842, "cm.push {ra}, -16"),
        (ZCMP, 0xb856, "cm.push {ra, s0}, -32"),
        (ZCMP, 0xb86e, "cm.push {ra, s0-s1}, -64"),
        (ZCMP, 0xb8fe, "cm.push {ra, s0-s11}, -112"),
        (ZCMP, 0xb882, "cm.push {ra, s0-s3}, -32"),
        (ZCMP, 0xba72, "cm.pop {ra, s0-s2}, 16"),
        (ZCMP, 0xbace, "cm.pop {ra, s0-s7}, 96"),
        (ZCMP, 0xbe42, "cm.popret {ra}, 16"),
        (ZCMP, 0xbed2, "cm.popret {ra, s0-s8}, 48"),
        (ZCMP, 0xbcee, "cm.popretz {ra, s0-s9}, 96"),
        (ZCMP, 0xbcf2, "cm.popretz {ra, s0-s11}, 64"),
        (ZCMP, 0xac26, "cm.mvsa01 s0, s1"),
        (ZCMP, 0xafaa, "cm.mvsa01 s7, s2"),
        (ZCMP, 0xace2, "cm.mva01s s1, s0"),
        (ZCMP, 0xad6a, "cm.mva01s s2, s2"),
        (ZCMT, 0xa002, "cm.jt 0"),
        (ZCMT, 0xa07e, "cm.jt 31"),
        (ZCMT, 0xa082, "cm.jalt 32"),
        (ZCMT, 0xa3fe, "cm.jalt 255"),
    ]
};

#[test]
fn every_newer_compressed_form_reads_as_written_with_its_extensions_and_as_data_without_them() {
    for (extensions, half, text) in ZC_HALFWORDS {
        assert_eq!(read16_on(extensions, 0, half), Decoded { length: 2, text: text.into() }, "{half:#06x}");
        assert_eq!(read16(0, half).text, format!(".half 0x{half:04x}"), "{half:#06x} without its extensions");
    }
}

#[test]
fn a_zcb_sign_or_zero_extension_reads_as_data_without_zbb_whose_instruction_it_expands_to() {
    let zcb = Extensions { zcb: true, ..Extensions::default() };
    for half in [0x9de5u16, 0x9c69, 0x9ced] {
        assert_eq!(read16_on(zcb, 0, half).text, format!(".half 0x{half:04x}"), "{half:#06x}");
    }
}

/// Encodings the newer extensions leave reserved, a wider floating-point format's, RV64's, and the
/// four custom opcodes a vendor's own extensions take: data with every extension the decoder knows,
/// never another instruction.
#[test]
fn a_reserved_foreign_or_custom_encoding_reads_as_data_with_every_extension() {
    for word in [
        0x00c5_d553u32, // fadd.s with rounding mode 101
        0x00c5_e553,    // fadd.s with rounding mode 110
        0x5815_f553,    // fsqrt.s naming rs2 1
        0x0005_b507,    // fld
        0x0005_9507,    // flh
        0x00c5_b027,    // fsd
        0x6ac5_f543,    // fmadd.d
        0xc025_f553,    // fcvt.l.s, an RV64 instruction
        0xe005_a553,    // fmv.x.w's row with funct3 2
        0xa0c5_b553,    // a comparison with funct3 3
        0x20c5_b553,    // a sign injection with funct3 3
        0x28c5_a553,    // fmin.s's row with funct3 2
        0x02c5_f553,    // fadd.d
        0x6035_9513,    // clz's row naming 3
        0x6065_9513,    // clz's row naming 6
        0x0815_c533,    // zext.h naming rs2 1
        0x6b85_d513,    // rev8 of RV64
        0x0000_000b,    // custom-0
        0x0000_002b,    // custom-1
        0x0000_005b,    // custom-2
        0x0000_007b,    // custom-3
    ] {
        assert_eq!(read32_on(ALL, 0, word), Decoded { length: 4, text: format!(".word 0x{word:08x}") }, "{word:#010x}");
    }
    for half in [
        0xb802u16, // cm.push with rlist 0
        0xb832,    // cm.push with rlist 3
        0xba26,    // cm.pop with rlist 2
        0xb942,    // bits 12:8 11001 of the push and pop row
        0xbb42,    // 11011
        0xbd42,    // 11101
        0xbf42,    // 11111
        0xac22,    // cm.mvsa01 s0, s0
        0xac8a,    // the moves' row with bits 6:5 00
        0xacca,    // the moves' row with bits 6:5 10
        0xa416,    // bits 12:10 001 of Zcmp and Zcmt's row
        0xa816,    // 010
        0xb016,    // 100
        0xb416,    // 101
        0x9088,    // quadrant 0's Zcb row, bits 12:10 100
        0x9488,    // 101
        0x9888,    // 110
        0x9c88,    // 111
        0x8cc8,    // c.sh with bit 6 set
        0x9d71,    // c.zext.w, an RV64 instruction
        0x9d79,    // quadrant 1's Zcb row, bits 4:2 110
        0x9d7d,    // bits 4:2 111
        0x2000,    // C.FLD
        0xa000,    // C.FSD
        0x2102,    // C.FLDSP
    ] {
        assert_eq!(read16_on(ALL, 0, half), Decoded { length: 2, text: format!(".half 0x{half:04x}") }, "{half:#06x}");
    }
}
