use super::*;
use lamella_esp_chip::{Boot, FirstStage, FlashMmu, CHIPS, ESP32_C6, ESP32_P4, ESP32_S31, ESP32_S31_BOOT};

/// `EM_RISCV`.
const RISCV: u16 = 243;
/// `j .`, a jump to itself.
const J_SELF: [u8; 4] = [0x6F, 0, 0, 0];
/// `c.j 0`, the compressed jump to itself.
const C_J_SELF: [u8; 2] = [0x01, 0xA0];
/// The flash the header describes in [`the_rom_loaded_image_is_the_one_the_c6s_rom_ran`]: DIO, 2 MB,
/// at 80 MHz, the ESP32-C6's code 0.
const DIO_2MB: FlashSettings = FlashSettings { mode: SpiMode::Dio, size: FlashSize::Mb2, frequency_mhz: 80 };
/// The flash the header describes in [`the_rom_loaded_image_is_the_one_the_s31s_rom_ran`]: DIO, 16 MB,
/// at 80 MHz, the ESP32-S31's code `0xF`.
const DIO_16MB_80MHZ: FlashSettings = FlashSettings { mode: SpiMode::Dio, size: FlashSize::Mb16, frequency_mhz: 80 };

/// A linked ELF32 executable for `machine`, entered at `entry`, with one `PT_LOAD` for each
/// `(p_paddr, p_vaddr, bytes)`.
fn elf(machine: u16, entry: u32, segments: &[(u32, u32, &[u8])]) -> Vec<u8> {
    let count = segments.len();
    let mut out = Vec::new();
    out.extend_from_slice(&[0x7F, b'E', b'L', b'F', 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&machine.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&entry.to_le_bytes());
    out.extend_from_slice(&52u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&52u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&u16::try_from(count).unwrap().to_le_bytes());
    out.extend_from_slice(&[40, 0, 0, 0, 0, 0]);
    let mut offset = 52 + 32 * count;
    for (paddr, vaddr, bytes) in segments {
        let len = u32::try_from(bytes.len()).unwrap();
        for word in [1, u32::try_from(offset).unwrap(), *vaddr, *paddr, len, len, 5, 4] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        offset += bytes.len();
    }
    for (_, _, bytes) in segments {
        out.extend_from_slice(bytes);
    }
    out
}

/// **A PROGRAM THE ROM LOADS BECOMES THIS IMAGE, BYTE FOR BYTE**: one segment of four `j .` at
/// `0x4080_0000`, entered there, the header describing a DIO flash of 2 MB at the default clock.
/// The header's chip ID (13) and highest revision (v0.99) are the ESP32-C6's; then the segment,
/// zeros to the 63rd byte, the checksum and the image's SHA-256.
#[test]
fn the_rom_loaded_image_is_the_one_the_c6s_rom_ran() {
    let code = J_SELF.repeat(4);
    let built = build(&ESP32_C6, &elf(RISCV, 0x4080_0000, &[(0x4080_0000, 0x4080_0000, &code)]), Form::RomLoaded(DIO_2MB));
    let image = built.unwrap();
    let mut ran = [0u8; 64];
    ran[..48].copy_from_slice(&[
        0xE9, 0x01, 0x02, 0x10, 0x00, 0x00, 0x80, 0x40, 0xEE, 0x00, 0x00, 0x00, 0x0D, 0x00, 0x00, 0x00, 0x00, 0x63, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x80, 0x40, 0x10, 0x00, 0x00, 0x00, 0x6F, 0x00, 0x00, 0x00, 0x6F, 0x00, 0x00, 0x00,
        0x6F, 0x00, 0x00, 0x00, 0x6F, 0x00, 0x00, 0x00,
    ]);
    ran[63] = 0xEF;
    assert_eq!(&image.bytes[..64], &ran);
    assert_eq!(&image.bytes[64..], &lamella_pe::sha256::sha256(&ran));
    assert_eq!((image.flash_offset, image.entry), (0, 0x4080_0000));
}

/// **THE ESP32-S31's ROM-LOADED IMAGE IS LAID OUT FROM ITS OWN ROW, BYTE FOR BYTE**: one segment of
/// eight `c.j 0` at `0x2F06_A2B0`, entered there, the header describing a DIO flash of 16 MB at 80 MHz,
/// whose code is `0xF` on this chip. The header's chip ID (32) and highest revision (v0.99) are the
/// ESP32-S31's; then the segment, zeros to the 63rd byte, the checksum and the image's SHA-256. The
/// image goes at flash offset `0x2000`.
#[test]
fn the_rom_loaded_image_is_the_one_the_s31s_rom_ran() {
    let code = C_J_SELF.repeat(8);
    let built = build(&ESP32_S31, &elf(RISCV, 0x2F06_A2B0, &[(0x2F06_A2B0, 0x2F06_A2B0, &code)]), Form::RomLoaded(DIO_16MB_80MHZ));
    let image = built.unwrap();
    let mut ran = [0u8; 64];
    ran[..48].copy_from_slice(&[
        0xE9, 0x01, 0x02, 0x4F, 0xB0, 0xA2, 0x06, 0x2F, 0xEE, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x63, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x01, 0xB0, 0xA2, 0x06, 0x2F, 0x10, 0x00, 0x00, 0x00, 0x01, 0xA0, 0x01, 0xA0, 0x01, 0xA0, 0x01, 0xA0,
        0x01, 0xA0, 0x01, 0xA0, 0x01, 0xA0, 0x01, 0xA0,
    ]);
    ran[63] = 0xEF;
    assert_eq!(&image.bytes[..64], &ran);
    assert_eq!(&image.bytes[64..], &lamella_pe::sha256::sha256(&ran));
    assert_eq!((image.flash_offset, image.entry), (0x2000, 0x2F06_A2B0));
}

/// **AN IMAGE SAYS WHICH REVISIONS OF ITS CHIP IT RUNS ON: THE ONES THE CHIP's ROW DESCRIBES.** The
/// ESP32-P4's row describes v3.0 to v3.99, so its image gives 300 as its lowest revision and 399 as its
/// highest, and a loader that checks them does not start it on a chip of revision v1.x, whose memory is
/// laid out another way. The rest of the header is the ESP32-P4's too: chip ID 18, and code `0xF` for a
/// flash clock of 80 MHz.
#[test]
fn an_image_says_which_revisions_of_its_chip_it_runs_on() {
    let at = 0x4FF8_0000;
    let program = elf(RISCV, at, &[(at, at, &J_SELF)]);
    let image = build(&ESP32_P4, &program, Form::RomLoaded(DIO_16MB_80MHZ)).unwrap();
    assert_eq!(image.flash_offset, 0x2000);
    assert_eq!(image.bytes[..4], [0xE9, 1, 2, 0x4F]);
    assert_eq!(image.bytes[12..14], 18u16.to_le_bytes());
    assert_eq!(image.bytes[15..17], 300u16.to_le_bytes(), "the lowest revision");
    assert_eq!(image.bytes[17..19], 399u16.to_le_bytes(), "the highest revision");
}

/// **THE HEADER's FLASH CLOCK CODE IS THE CHIP's OWN**: asked for 80 MHz, the ESP32-C6's image carries
/// code 0 and the ESP32-S31's code `0xF`; asked for 40 MHz, both carry 0; asked for 20 MHz, both 2.
/// Each code sits in the low four bits of the header's fourth byte, under the size in the high four.
#[test]
fn the_headers_flash_clock_code_is_the_chips_own() {
    let program = |entry: u32| elf(RISCV, entry, &[(entry, entry, &J_SELF)]);
    for (chip, entry, mhz, code) in [
        (&ESP32_C6, 0x4080_0000, 80, 0x0),
        (&ESP32_C6, 0x4080_0000, 40, 0x0),
        (&ESP32_C6, 0x4080_0000, 20, 0x2),
        (&ESP32_S31, 0x2F00_0000, 80, 0xF),
        (&ESP32_S31, 0x2F00_0000, 40, 0x0),
        (&ESP32_S31, 0x2F00_0000, 20, 0x2),
    ] {
        let settings = FlashSettings { mode: SpiMode::Dio, size: FlashSize::Mb8, frequency_mhz: mhz };
        let image = build(chip, &program(entry), Form::RomLoaded(settings)).unwrap();
        assert_eq!(image.bytes[3], 0x30 | code, "{} at {mhz} MHz", chip.name);
    }
}

/// **A ROM-LOADED IMAGE IS THE FORMAT's LAYOUT**: the header from the flash settings, the extended
/// header from the chip's row, each segment with its address and its length, its data padded to a
/// whole word, zeros to one byte short of a multiple of 16, the checksum (the XOR of every segment
/// data byte and `0xEF`), then the SHA-256 of everything before it.
#[test]
fn a_rom_loaded_image_is_the_formats_layout() {
    let first = [1u8, 2, 3, 4, 5];
    let second = [0x10u8, 0x20, 0x30, 0x40];
    let settings = FlashSettings { mode: SpiMode::Qio, size: FlashSize::Mb8, frequency_mhz: 20 };
    let segments: [(u32, u32, &[u8]); 2] = [(0x4080_1000, 0x4080_1000, &first), (0x4086_0000, 0x4086_0000, &second)];
    let image = build(&ESP32_C6, &elf(RISCV, 0x4080_1004, &segments), Form::RomLoaded(settings)).unwrap();
    let b = &image.bytes;
    assert_eq!(&b[..8], &[0xE9, 2, 0, 0x32, 0x04, 0x10, 0x80, 0x40]);
    assert_eq!(&b[8..24], &[0xEE, 0, 0, 0, 13, 0, 0, 0, 0, 99, 0, 0, 0, 0, 0, 1]);
    assert_eq!(&b[24..32], &[0x00, 0x10, 0x80, 0x40, 8, 0, 0, 0]);
    assert_eq!(&b[32..40], &[1, 2, 3, 4, 5, 0, 0, 0]);
    assert_eq!(&b[40..48], &[0x00, 0x00, 0x86, 0x40, 4, 0, 0, 0]);
    assert_eq!(&b[48..52], &second);
    assert!(b[52..63].iter().all(|byte| *byte == 0));
    let checksum = first.iter().chain(&second).fold(0xEF, |sum, byte| sum ^ byte);
    assert_eq!(b[63], checksum);
    assert_eq!(&b[64..], &lamella_pe::sha256::sha256(&b[..64]));
    assert_eq!((b.len(), image.entry), (96, 0x4080_1004));
}

/// **A DIRECT-BOOT IMAGE IS THE DIRECT-BOOT WORD TWICE, THEN EACH SEGMENT AT ITS PLACE IN THE
/// FLASH**: the code where the ROM enters, the initialized data at the copy its startup takes into
/// RAM, and FFh, the erased flash, between them.
#[test]
fn a_direct_boot_image_is_the_word_twice_then_each_segment_in_its_place() {
    let code = J_SELF.repeat(2);
    let data = [0xAA, 0xBB, 0xCC, 0xDD];
    let segments: [(u32, u32, &[u8]); 2] = [(0x4200_0008, 0x4200_0008, &code), (0x4200_1000, 0x4080_0000, &data)];
    let image = build(&ESP32_C6, &elf(RISCV, 0x4200_0008, &segments), Form::InPlace(DIO_2MB)).unwrap();
    assert_eq!((image.flash_offset, image.entry), (0, 0x4200_0008));
    assert_eq!(&image.bytes[..8], &[0x1D, 0x04, 0xDB, 0xAE, 0x1D, 0x04, 0xDB, 0xAE]);
    assert_eq!(&image.bytes[8..16], code.as_slice());
    assert!(image.bytes[16..0x1000].iter().all(|byte| *byte == 0xFF));
    assert_eq!(&image.bytes[0x1000..], &data);
}

/// **A DIRECT-BOOT PROGRAM OF ONE `j .` AT THE ENTRY IS THE TWO WORDS AND THAT INSTRUCTION**: twelve
/// bytes, the shortest program direct boot runs.
#[test]
fn a_direct_boot_program_of_one_jump_is_the_two_words_and_the_jump() {
    let image = build(&ESP32_C6, &elf(RISCV, 0x4200_0008, &[(0x4200_0008, 0x4200_0008, &J_SELF)]), Form::InPlace(DIO_2MB)).unwrap();
    assert_eq!(image.bytes, [0x1D, 0x04, 0xDB, 0xAE, 0x1D, 0x04, 0xDB, 0xAE, 0x6F, 0x00, 0x00, 0x00]);
}

/// **EACH RULE OF A FORM REFUSES A PROGRAM THAT BREAKS IT, BY NAME.**
#[test]
fn each_rule_of_a_form_refuses_a_program_that_breaks_it() {
    let code = J_SELF.to_vec();
    let two = J_SELF.repeat(2);
    let direct = |entry, segments: &[(u32, u32, &[u8])]| build(&ESP32_C6, &elf(RISCV, entry, segments), Form::InPlace(DIO_2MB));
    let loaded = |entry, segments: &[(u32, u32, &[u8])]| build(&ESP32_C6, &elf(RISCV, entry, segments), Form::RomLoaded(DIO_2MB));
    assert_eq!(
        direct(0x4200_0020, &[(0x4200_0008, 0x4200_0008, &code)]),
        Err(BuildError::EntryNotWhereTheRomEnters { entry: 0x4200_0020, expected: 0x4200_0008 })
    );
    assert_eq!(direct(0x4200_0008, &[(0x4200_0004, 0x4200_0004, &two)]), Err(BuildError::OverlapsTheBootWords { address: 0x4200_0004 }));
    assert_eq!(
        direct(0x4200_0008, &[(0x4200_0008, 0x4200_0008, &code), (0x4080_0000, 0x4080_0000, &code)]),
        Err(BuildError::NoCopyInFlash { address: 0x4080_0000 })
    );
    assert_eq!(
        direct(0x4200_0008, &[(0x4200_0008, 0x4200_0008, &code), (0x5000_0000, 0x5000_0000, &code)]),
        Err(BuildError::OutsideTheFlashWindow { address: 0x5000_0000, len: 4 })
    );
    assert_eq!(
        direct(0x4200_0008, &[(0x4200_0008, 0x4200_0008, &two), (0x4200_000C, 0x4200_000C, &code)]),
        Err(BuildError::SegmentsOverlap { first: 0x4200_0008, second: 0x4200_000C })
    );
    assert_eq!(direct(0x4200_0008, &[(0x4200_0010, 0x4200_0010, &code)]), Err(BuildError::EntryOutsideTheImage { entry: 0x4200_0008 }));
    assert_eq!(
        loaded(0x4080_0000, &[(0x4200_0000, 0x4080_0000, &code)]),
        Err(BuildError::LoadedWhereItDoesNotRun { loaded: 0x4200_0000, runs: 0x4080_0000 })
    );
    assert_eq!(loaded(0x4200_0000, &[(0x4200_0000, 0x4200_0000, &code)]), Err(BuildError::OutsideTheRam { address: 0x4200_0000, len: 4 }));
    assert_eq!(loaded(0x4087_FFFC, &[(0x4087_FFFC, 0x4087_FFFC, &two)]), Err(BuildError::OutsideTheRam { address: 0x4087_FFFC, len: 8 }));
    assert_eq!(loaded(0x4080_0002, &[(0x4080_0002, 0x4080_0002, &code)]), Err(BuildError::Unaligned { address: 0x4080_0002 }));
    assert_eq!(loaded(0x4080_1000, &[(0x4080_0000, 0x4080_0000, &code)]), Err(BuildError::EntryOutsideTheImage { entry: 0x4080_1000 }));
    assert_eq!(loaded(0x4080_0004, &[(0x4080_0000, 0x4080_0000, &code)]), Err(BuildError::EntryOutsideTheImage { entry: 0x4080_0004 }));
    assert_eq!(
        build(&ESP32_C6, &elf(40, 0x4200_0008, &[(0x4200_0008, 0x4200_0008, &code)]), Form::InPlace(DIO_2MB)),
        Err(BuildError::WrongMachine { found: 40, expected: 243 })
    );
    let no_direct_boot = EspChip { boot: Some(Boot { direct_boot: None, ..ESP32_C6.boot.unwrap() }), ..ESP32_C6 };
    assert_eq!(
        build(&no_direct_boot, &elf(RISCV, 0x4200_0008, &[(0x4200_0008, 0x4200_0008, &code)]), Form::InPlace(DIO_2MB)),
        Err(BuildError::NoInPlaceStart { chip: "ESP32-C6" })
    );
    assert_eq!(build(&ESP32_C6, b"not an executable", Form::InPlace(DIO_2MB)), Err(BuildError::NotAnExecutable(ElfError::NotExecutableElf32)));
    assert_eq!(build(&ESP32_C6, &elf(RISCV, 0x4200_0008, &[]), Form::InPlace(DIO_2MB)), Err(BuildError::Empty));
}

/// **A FORM THE CHIP CANNOT TAKE IS REFUSED BEFORE THE PROGRAM IS READ**: a program in place on a chip
/// whose row gives neither a direct boot nor a first stage, and a flash clock the chip's row gives no
/// code for. Bytes that are no executable are refused for the chip, not for themselves.
#[test]
fn a_form_the_chip_cannot_take_is_refused_before_the_program_is_read() {
    let program = elf(RISCV, 0x2F00_0000, &[(0x2F00_0000, 0x2F00_0000, &J_SELF)]);
    let not_one = b"not an executable".to_vec();
    let no_direct_boot = EspChip { boot: Some(Boot { direct_boot: None, ..ESP32_C6.boot.unwrap() }), ..ESP32_C6 };
    for bytes in [&program, &not_one] {
        assert_eq!(build(&no_direct_boot, bytes, Form::InPlace(DIO_2MB)), Err(BuildError::NoInPlaceStart { chip: "ESP32-C6" }));
        let at_26 = FlashSettings { frequency_mhz: 26, ..DIO_16MB_80MHZ };
        assert_eq!(
            build(&ESP32_S31, bytes, Form::RomLoaded(at_26)),
            Err(BuildError::NoFlashClockCode { chip: "ESP32-S31", mhz: 26, listed: ESP32_S31_BOOT.flash_frequencies })
        );
    }
    assert_eq!(
        BuildError::NoFlashClockCode { chip: "ESP32-S31", mhz: 26, listed: ESP32_S31_BOOT.flash_frequencies }.to_string(),
        "the ESP32-S31's image header has no code for a 26 MHz flash clock; its row lists 80, 40 and 20 MHz"
    );
}

/// **A REFUSAL SAYS WHAT TO CHANGE IN WORDS**, naming the address it is about.
#[test]
fn a_refusal_says_what_to_change() {
    let message = BuildError::EntryNotWhereTheRomEnters { entry: 0x4200_0020, expected: 0x4200_0008 }.to_string();
    assert!(message.contains("0x42000020") && message.contains("0x42000008") && message.contains("link its start there"), "{message}");
    let message = BuildError::NoCopyInFlash { address: 0x4080_0000 }.to_string();
    assert!(message.contains("0x40800000") && message.contains("load address in the flash"), "{message}");
}

/// **A CHIP WHOSE ROW DOES NOT SAY HOW ITS ROM BOOTS AN IMAGE IS REFUSED FIRST**, before the program
/// is read: bytes that are no executable are refused for the chip, not for themselves, and the
/// refusal names the chip and the fact the table lacks. The row here is the ESP32-S31's without its
/// boot group.
#[test]
fn a_chip_whose_row_does_not_say_how_its_rom_boots_is_refused_before_the_program_is_read() {
    let no_boot = EspChip { boot: None, ..ESP32_S31 };
    for program in [b"not an executable".to_vec(), elf(RISCV, 0x4200_0008, &[(0x4200_0008, 0x4200_0008, &[0x6F, 0, 0, 0])])] {
        for form in [Form::InPlace(DIO_2MB), Form::RomLoaded(DIO_2MB)] {
            assert_eq!(build(&no_boot, &program, form), Err(BuildError::NoBoot { chip: "ESP32-S31" }));
        }
    }
    assert_eq!(
        BuildError::NoBoot { chip: "ESP32-S31" }.to_string(),
        "the chip table does not say how the ESP32-S31's ROM boots an image"
    );
}

/// The ESP32-S31's first stage for 16 MiB of flash, from the facts of its row, one word for each
/// instruction.
const S31_FIRST_STAGE_16MB: [u32; 55] = [
    0x0080_0293,
    0x3002_B073,
    0x2050_02B7,
    0x3842_8293,
    0x0002_A303,
    0x0033_5313,
    0x0033_7313,
    0x0020_0393,
    0x0A73_1C63,
    0x2050_02B7,
    0x3802_8293,
    0x2050_0337,
    0x37C3_0313,
    0x0000_0393,
    0x1000_0E13,
    0x4000_0E93,
    0x0000_1F37,
    0x0072_A023,
    0x0000_0F93,
    0x01C3_F463,
    0x007F_6FB3,
    0x01F3_2023,
    0x0013_8393,
    0xFFD3_E4E3,
    0x0FF0_000F,
    0x2C00_02B7,
    0x0A02_8293,
    0x0130_0313,
    0x0062_A023,
    0x2C00_02B7,
    0x0A42_8293,
    0x4000_0337,
    0x0062_A023,
    0x2C00_02B7,
    0x0A82_8293,
    0x0100_0337,
    0x0062_A023,
    0x2C00_02B7,
    0x09C2_8293,
    0x0010_0313,
    0x0062_A023,
    0x0002_A303,
    0x0113_7313,
    0x0100_0393,
    0xFE73_1AE3,
    0x0FF0_000F,
    0x4000_32B7,
    0x0002_A303,
    0x0042_A383,
    0xAEDB_0E37,
    0x41DE_0E13,
    0x01C3_1663,
    0x01C3_9463,
    0x0082_8067,
    0x0000_006F,
];

/// **THE ESP32-S31's FIRST STAGE IS ITS LISTING, WORD FOR WORD**, for 16 MiB of flash, from the facts
/// of the S31's row. It turns interrupts off, and goes on only if the MMU's pages are 64 KiB. It writes
/// every entry of the MMU: the first 256 map flash pages 0 to 255, and the rest are not valid. After
/// a fence, it invalidates every cache over the mapped 16 MiB and waits until that is done. After
/// another fence, it checks the two words at the program's start and jumps past them. If a check
/// fails, it stops in a loop.
#[test]
fn the_s31s_first_stage_is_its_listing_word_for_word() {
    let code = first_stage::code(&ESP32_S31_BOOT, &ESP32_S31_BOOT.first_stage.unwrap(), 16 << 20);
    let words: Vec<u32> = code.chunks(4).map(|word| u32::from_le_bytes(word.try_into().unwrap())).collect();
    assert_eq!(words, S31_FIRST_STAGE_16MB);
}

/// **ON THE ESP32-S31 A PROGRAM RUNS IN PLACE BEHIND A FIRST STAGE**: one image from flash offset
/// `0x2000`. It holds the first stage as an image the ROM loads at `0x2F06_A2B0` (one segment, DIO,
/// 16 MB, the 80 MHz code `0xF`), then FFh to `0x3000`, then the direct-boot word twice and the
/// program at its place in the flash: the byte for window address A at image offset A less the
/// window's base less `0x2000`. The program is entered at `0x4000_3008`.
#[test]
fn on_the_s31_a_program_runs_in_place_behind_our_first_stage() {
    let code = J_SELF.repeat(2);
    let data = [0xAA, 0xBB, 0xCC, 0xDD];
    let segments: [(u32, u32, &[u8]); 2] = [(0x4000_3008, 0x4000_3008, &code), (0x4000_4000, 0x2F00_0000, &data)];
    let image = build(&ESP32_S31, &elf(RISCV, 0x4000_3008, &segments), Form::InPlace(DIO_16MB_80MHZ)).unwrap();
    assert_eq!((image.flash_offset, image.entry), (0x2000, 0x4000_3008));
    let stage: Vec<u8> = S31_FIRST_STAGE_16MB.iter().flat_map(|word| word.to_le_bytes()).collect();
    let loaded = elf(RISCV, 0x2F06_A2B0, &[(0x2F06_A2B0, 0x2F06_A2B0, &stage)]);
    let stage_image = build(&ESP32_S31, &loaded, Form::RomLoaded(DIO_16MB_80MHZ)).unwrap().bytes;
    assert_eq!(&image.bytes[..8], &[0xE9, 0x01, 0x02, 0x4F, 0xB0, 0xA2, 0x06, 0x2F]);
    assert_eq!(&image.bytes[..stage_image.len()], stage_image.as_slice());
    assert!(image.bytes[stage_image.len()..0x1000].iter().all(|byte| *byte == 0xFF));
    assert_eq!(&image.bytes[0x1000..0x1008], &[0x1D, 0x04, 0xDB, 0xAE, 0x1D, 0x04, 0xDB, 0xAE]);
    assert_eq!(&image.bytes[0x1008..0x1010], code.as_slice());
    assert!(image.bytes[0x1010..0x2000].iter().all(|byte| *byte == 0xFF));
    assert_eq!(&image.bytes[0x2000..], &data);
}

/// **ON THE ESP32-C6 A PROGRAM THAT RUNS IN PLACE IS ITS DIRECT-BOOT IMAGE, WHATEVER THE BOARD's FLASH
/// MODE AND CLOCK**: the chip's ROM starts the program itself and reads no image header, so the
/// board's flash settings only bound the image by their size.
#[test]
fn on_the_c6_a_program_in_place_is_its_direct_boot_image() {
    let code = J_SELF.repeat(2);
    let program = elf(RISCV, 0x4200_0008, &[(0x4200_0008, 0x4200_0008, &code)]);
    let dio = FlashSettings { mode: SpiMode::Dio, size: FlashSize::Mb8, frequency_mhz: 40 };
    let qio = FlashSettings { mode: SpiMode::Qio, size: FlashSize::Mb4, frequency_mhz: 80 };
    let image = build(&ESP32_C6, &program, Form::InPlace(dio)).unwrap();
    assert_eq!(image.bytes, [0x1D, 0x04, 0xDB, 0xAE, 0x1D, 0x04, 0xDB, 0xAE, 0x6F, 0, 0, 0, 0x6F, 0, 0, 0]);
    assert_eq!(build(&ESP32_C6, &program, Form::InPlace(qio)), Ok(image));
}

/// **EACH RULE OF RUNNING IN PLACE REFUSES A PROGRAM THAT BREAKS IT, BY NAME**: on the ESP32-S31, an
/// entry other than the one the first stage jumps to, a segment before the program's first
/// instruction, and a segment in RAM; on both chips, a program that reaches past the board's flash.
#[test]
fn each_rule_of_running_in_place_refuses_a_program_that_breaks_it() {
    let code = J_SELF.to_vec();
    let two = J_SELF.repeat(2);
    let s31 = |entry, segments: &[(u32, u32, &[u8])]| build(&ESP32_S31, &elf(RISCV, entry, segments), Form::InPlace(DIO_16MB_80MHZ));
    assert_eq!(
        s31(0x4000_3010, &[(0x4000_3008, 0x4000_3008, &two)]),
        Err(BuildError::EntryNotWhereTheFirstStageEnters { entry: 0x4000_3010, expected: 0x4000_3008 })
    );
    assert_eq!(
        s31(0x4000_3008, &[(0x4000_3004, 0x4000_3004, &two)]),
        Err(BuildError::BeforeTheProgram { address: 0x4000_3004, start: 0x4000_3008 })
    );
    assert_eq!(
        s31(0x4000_3008, &[(0x4000_3008, 0x4000_3008, &code), (0x2F00_0000, 0x2F00_0000, &code)]),
        Err(BuildError::NoCopyInFlash { address: 0x2F00_0000 })
    );
    assert_eq!(
        s31(0x4000_3008, &[(0x4000_3008, 0x4000_3008, &two), (0x4000_300C, 0x4000_300C, &code)]),
        Err(BuildError::SegmentsOverlap { first: 0x4000_3008, second: 0x4000_300C })
    );
    let one_mb = FlashSettings { size: FlashSize::Mb1, ..DIO_16MB_80MHZ };
    let past = [(0x4000_3008, 0x4000_3008, code.as_slice()), (0x4010_0000, 0x4010_0000, code.as_slice())];
    assert_eq!(
        build(&ESP32_S31, &elf(RISCV, 0x4000_3008, &past), Form::InPlace(one_mb)),
        Err(BuildError::PastTheFlash { end: 0x10_0004, flash: 0x10_0000 })
    );
    let past = [(0x4200_0008, 0x4200_0008, code.as_slice()), (0x4210_0000, 0x4210_0000, code.as_slice())];
    assert_eq!(
        build(&ESP32_C6, &elf(RISCV, 0x4200_0008, &past), Form::InPlace(one_mb)),
        Err(BuildError::PastTheFlash { end: 0x10_0004, flash: 0x10_0000 })
    );
    let message = BuildError::PastTheFlash { end: 0x10_0004, flash: 0x10_0000 }.to_string();
    assert!(message.contains("0x100004") && message.contains("0x100000"), "{message}");
    let message = BuildError::EntryNotWhereTheFirstStageEnters { entry: 0x4000_3010, expected: 0x4000_3008 }.to_string();
    assert!(message.contains("0x40003010") && message.contains("0x40003008") && message.contains("link its start there"), "{message}");
}

/// **A REQUEST TO RUN IN PLACE THAT THE CHIP OR THE BOARD CANNOT TAKE IS REFUSED BEFORE THE PROGRAM IS
/// READ**: a row that neither has a direct boot nor holds a first stage; a flash clock the row gives
/// no code for, which the first stage's header must carry; and a flash larger than the first stage's
/// map can cover, here a made-up row whose MMU has 8 entries.
#[test]
fn a_request_to_run_in_place_the_chip_cannot_take_is_refused_before_the_program_is_read() {
    let stage = ESP32_S31_BOOT.first_stage.unwrap();
    let neither = EspChip { boot: Some(Boot { first_stage: None, ..ESP32_S31_BOOT }), ..ESP32_S31 };
    let small_map = FirstStage { mmu: FlashMmu { entries: 8, ..stage.mmu }, ..stage };
    let small = EspChip { boot: Some(Boot { first_stage: Some(small_map), ..ESP32_S31_BOOT }), ..ESP32_S31 };
    let program = elf(RISCV, 0x4000_3008, &[(0x4000_3008, 0x4000_3008, &J_SELF)]);
    let not_one = b"not an executable".to_vec();
    for bytes in [&program, &not_one] {
        assert_eq!(build(&neither, bytes, Form::InPlace(DIO_16MB_80MHZ)), Err(BuildError::NoInPlaceStart { chip: "ESP32-S31" }));
        let at_26 = FlashSettings { frequency_mhz: 26, ..DIO_16MB_80MHZ };
        assert_eq!(
            build(&ESP32_S31, bytes, Form::InPlace(at_26)),
            Err(BuildError::NoFlashClockCode { chip: "ESP32-S31", mhz: 26, listed: ESP32_S31_BOOT.flash_frequencies })
        );
        let one_mb = FlashSettings { size: FlashSize::Mb1, ..DIO_16MB_80MHZ };
        assert_eq!(
            build(&small, bytes, Form::InPlace(one_mb)),
            Err(BuildError::FlashLargerThanTheMap { flash: 0x10_0000, mapped: 0x8_0000 })
        );
    }
    assert_eq!(
        BuildError::NoInPlaceStart { chip: "ESP32-S31" }.to_string(),
        "the chip table does not say how the ESP32-S31 starts a program in place: its row holds neither a direct boot nor a first stage"
    );
}

/// **A SEGMENT THE ROM LOADS MUST LIE IN THE RAM THE ROM LEAVES AN IMAGE**, not only in the chip's
/// SRAM: one in the ROM's own stack is refused, on the ESP32-S31 at `0x2F07_B000`, on the ESP32-C6 at
/// `0x4087_D000` and on the ESP32-P4 at `0x4FFB_B000`, and so is one where the ESP32-P4's L2 cache may
/// be, at `0x4FF4_0000`.
#[test]
fn a_segment_the_rom_loads_must_lie_in_the_ram_the_rom_leaves() {
    for (chip, address) in
        [(&ESP32_S31, 0x2F07_B000), (&ESP32_C6, 0x4087_D000), (&ESP32_P4, 0x4FFB_B000), (&ESP32_P4, 0x4FF4_0000)]
    {
        let program = elf(RISCV, address, &[(address, address, &J_SELF)]);
        assert_eq!(
            build(chip, &program, Form::RomLoaded(DIO_16MB_80MHZ)),
            Err(BuildError::OutsideTheRam { address, len: 4 }),
            "{}",
            chip.name
        );
    }
}

/// **EVERY ROW's FIRST STAGE FITS BEFORE ITS PROGRAM AND LOADS IN THE RAM ITS ROM LEAVES**, for the
/// largest flash an image's header describes: a program of one `j .` builds in place on 16 MB.
#[test]
fn every_rows_first_stage_fits_before_its_program() {
    for chip in CHIPS {
        let Some(boot) = chip.boot else { continue };
        let Some(stage) = boot.first_stage else { continue };
        let start = boot.flash_window.base + stage.program_offset + 8;
        let flash = FlashSettings { mode: SpiMode::Dio, size: FlashSize::Mb16, frequency_mhz: boot.flash_frequencies[0].mhz };
        let built = build(chip, &elf(RISCV, start, &[(start, start, &J_SELF)]), Form::InPlace(flash));
        assert!(built.is_ok(), "{}: {built:?}", chip.name);
    }
}
