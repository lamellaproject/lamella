use super::*;
use crate::{build, FlashSettings, FlashSize, Form, SpiMode};
use lamella_esp_chip::{CHIPS, ESP32_C6, ESP32_P4, ESP32_S31};

/// An image for the chip whose number is `chip_id`, entered at `entry`, with its segments, its checksum and its
/// SHA-256, as the format has them.
fn image(chip_id: u16, entry: u32, segments: &[(u32, &[u8])]) -> Vec<u8> {
    let mut bytes = alloc::vec![MAGIC, u8::try_from(segments.len()).unwrap(), 0x02, 0x4F];
    bytes.extend(entry.to_le_bytes());
    bytes.extend([0xEE, 0, 0, 0]);
    bytes.extend(chip_id.to_le_bytes());
    bytes.extend([0, 0x2C, 0x01, 0x8F, 0x01, 0, 0, 0, 0, 1]);
    for (address, data) in segments {
        bytes.extend(address.to_le_bytes());
        bytes.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
        bytes.extend(*data);
    }
    while bytes.len() % 16 != 15 {
        bytes.push(0);
    }
    bytes.push(segments.iter().flat_map(|(_, data)| data.iter()).fold(CHECKSUM_SEED, |sum, byte| sum ^ byte));
    let digest = lamella_pe::sha256::sha256(&bytes);
    bytes.extend(digest);
    bytes
}

/// The RAM where `chip`'s ROM loads an image, from its first address.
fn ram(chip: &EspChip) -> u32 {
    chip.boot.unwrap().image_ram.base
}

/// **AN IMAGE READS AS ITS HEADER SAYS**: the chip's number, the revisions, the entry, and each segment with its
/// address and its place in the file. What follows the image in the file is not counted to it.
#[test]
fn an_image_reads_as_its_header_says() {
    let (first, second) = (0x4FF8_0000, 0x4FF8_1000);
    let mut bytes = image(18, first, &[(first, &[1, 2, 3, 4]), (second, &[5; 24])]);
    let whole = bytes.len();
    bytes.extend([0xFF; 100]);
    let read = read(&bytes).unwrap();
    assert_eq!((read.chip_id, read.entry, read.len), (18, first, whole));
    assert_eq!(read.revisions, Revisions { first: 300, last: 399 });
    assert_eq!(
        read.segments,
        [Segment { address: first, offset: 32, len: 4 }, Segment { address: second, offset: 44, len: 24 }]
    );
}

/// **AN IMAGE THAT THIS CRATE LAYS OUT IS ONE THAT THE CHIP's ROM STARTS**, in both of its forms: one that the ROM
/// loads whole, and a program in place, which the ESP32-C6's ROM starts by its direct boot and the ESP32-S31
/// starts behind its first stage.
#[test]
fn an_image_that_this_crate_lays_out_is_one_that_the_chips_rom_starts() {
    let flash = FlashSettings { mode: SpiMode::Dio, size: FlashSize::Mb8, frequency_mhz: 80 };
    let program = |entry: u32| crate::tests::elf(243, entry, &[(entry, entry, &[0x6F, 0, 0, 0])]);
    for chip in CHIPS {
        let built = build(chip, &program(ram(chip)), Form::RomLoaded(flash)).unwrap();
        assert_eq!(starter(chip, &built.bytes).unwrap().0, Starter::Rom, "{}", chip.name);
        assert_eq!(read(&built.bytes).unwrap().revisions, chip.revisions, "{}", chip.name);
    }
    for (chip, entry) in [(&ESP32_C6, 0x4200_0008), (&ESP32_S31, 0x4000_3008)] {
        let built = build(chip, &program(entry), Form::InPlace(flash)).unwrap();
        assert_eq!(starter(chip, &built.bytes).unwrap().0, Starter::Rom, "{}", chip.name);
    }
}

/// **A SEGMENT IN THE FLASH WINDOW MAKES AN IMAGE A PROGRAM FOR A BOOTLOADER**, wherever it stands among the
/// segments.
#[test]
fn a_segment_in_the_flash_window_makes_an_image_a_program_for_a_bootloader() {
    for chip in CHIPS {
        let boot = chip.boot.unwrap();
        let mapped = boot.flash_window.base + 0x2_0020;
        for segments in [[(mapped, &[7; 8]), (ram(chip), &[8; 8])], [(ram(chip), &[8; 8]), (mapped, &[7; 8])]] {
            let segments: Vec<(u32, &[u8])> = segments.iter().map(|(address, data)| (*address, data.as_slice())).collect();
            let bytes = image(boot.chip_id, ram(chip), &segments);
            assert_eq!(starter(chip, &bytes).unwrap().0, Starter::Bootloader, "{}", chip.name);
        }
    }
}

/// **A PROGRAM THAT RUNS FROM EXTERNAL RAM IS ONE FOR A BOOTLOADER TOO**, though it has no segment in the flash window: the bootloader sets
/// that RAM up and copies the program there. So is an image with a segment anywhere else outside the RAM that the chip's ROM loads
/// an image into, or one that begins there and ends past it.
#[test]
fn a_program_that_runs_from_external_ram_is_one_for_a_bootloader_too() {
    for (chip, external) in [(&ESP32_S31, 0x5000_0000), (&ESP32_P4, 0x4800_0000)] {
        let (boot, at) = (chip.boot.unwrap(), ram(chip));
        let code = external + 0x1D_0020;
        let segments: [(u32, &[u8]); 5] =
            [(external + 0x20, &[1; 40]), (0, &[0; 12]), (0x3010_0000, &[2; 8]), (at, &[3; 60]), (code, &[4; 64])];
        let bytes = image(boot.chip_id, at, &segments);
        assert_eq!(starter(chip, &bytes).unwrap().0, Starter::Bootloader, "{}", chip.name);
    }
    for chip in CHIPS {
        let boot = chip.boot.unwrap();
        let end = boot.sram.base + boot.sram.len;
        for (address, for_the_rom) in [(end - 8, true), (end - 4, false), (end, false), (boot.sram.base - 4, false)] {
            let bytes = image(boot.chip_id, ram(chip), &[(ram(chip), &[8; 8]), (address, &[7; 8])]);
            assert_eq!(starter(chip, &bytes).unwrap().0 == Starter::Rom, for_the_rom, "{}: {address:#x}", chip.name);
        }
    }
}

/// **AN IMAGE RUNS ON THE REVISIONS ITS HEADER GIVES**: both ends hold for a program that a bootloader starts, the lower one
/// alone for an image that the ROM starts, and an upper end of 0 or 65535 is none.
#[test]
fn an_image_runs_on_the_revisions_its_header_gives() {
    let at = ram(&ESP32_P4);
    let mut read = read(&image(18, at, &[(at, &[0; 4])])).unwrap();
    let program = Starter::Bootloader;
    let runs = |image: &Image, starter| [(1, 3), (3, 0), (3, 99), (4, 0)].map(|revision| image.runs_on(revision, starter));
    assert_eq!(runs(&read, program), [false, true, true, false]);
    assert_eq!(runs(&read, Starter::Rom), [false, true, true, true]);
    for open in [0, u16::MAX] {
        read.revisions.last = open;
        assert_eq!(runs(&read, program), [false, true, true, true]);
    }
}

/// **AN IMAGE FOR ANOTHER CHIP IS NAMED BY THE CHIP IT IS FOR**, or by its number where the tools do not name the
/// chip.
#[test]
fn an_image_for_another_chip_is_named_by_the_chip_it_is_for() {
    let at = ram(&ESP32_S31);
    let said = |number| starter(&ESP32_S31, &image(number, at, &[(at, &[0; 4])])).unwrap_err().to_string();
    assert_eq!(said(18), "the image in it is for the ESP32-P4, and this board's chip is the ESP32-S31");
    assert_eq!(said(9), "the image in it is for another chip, whose number is 9, and this board's chip is the ESP32-S31");
}

/// **NO DAMAGE TO AN IMAGE IS TAKEN FOR AN IMAGE**: whichever bit of it is turned over, and wherever it is cut off,
/// the read refuses it. The one exception is the byte that says whether a SHA-256 follows: without it the checksum
/// alone speaks for the image.
#[test]
fn no_damage_to_an_image_is_taken_for_an_image() {
    let at = ram(&ESP32_P4);
    let whole = image(18, at, &[(at, &[0x13, 0, 0, 0, 0x6F, 0, 0, 0]), (at + 64, &[9; 12])]);
    assert!(read(&whole).is_ok());
    for bit in 0..whole.len() * 8 {
        let mut damaged = whole.clone();
        damaged[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(read(&damaged).is_ok(), bit == 23 * 8, "byte {}, bit {}", bit / 8, bit % 8);
    }
    for len in 0..whole.len() {
        let refused = read(&whole[..len]).unwrap_err();
        assert_eq!(refused == ReadError::NoHeader, len == 0, "{len} bytes: {refused:?}");
    }
    assert_eq!(read(&whole[..whole.len() - 1]), Err(ReadError::CutShort { needs: whole.len(), has: whole.len() - 1 }));
}

/// **BYTES THAT BEGIN WITH NO IMAGE ARE REFUSED**, and on a chip whose ROM has a direct boot the refusal names that
/// too. The two words that select it are taken on that chip alone, and one of them is not enough.
#[test]
fn bytes_that_begin_with_no_image_are_refused() {
    let words = [0x1D, 0x04, 0xDB, 0xAE, 0x1D, 0x04, 0xDB, 0xAE, 0x6F, 0, 0, 0];
    assert_eq!(starter(&ESP32_C6, &words), Ok((Starter::Rom, None)));
    let no_image = |chip: &EspChip, direct_boot| {
        Err(NotStartable::NoImage { chip: chip.name, why: ReadError::NoHeader, direct_boot })
    };
    assert_eq!(starter(&ESP32_S31, &words), no_image(&ESP32_S31, false));
    assert_eq!(starter(&ESP32_C6, &words[4..]), no_image(&ESP32_C6, true));
    for bytes in [&[][..], &[0xFF; 64], &[1, 2, 3, 4]] {
        assert_eq!(starter(&ESP32_P4, bytes), no_image(&ESP32_P4, false));
    }
    let said = starter(&ESP32_C6, &[0xFF; 64]).unwrap_err().to_string();
    assert!(said.contains("0xE9") && said.contains("direct boot"), "{said}");
}

/// **A HEADER THAT COUNTS NO SEGMENT, OR MORE THAN AN IMAGE MAY HAVE, IS REFUSED** by its count, before anything
/// behind it is read.
#[test]
fn a_header_that_counts_no_segment_or_too_many_is_refused() {
    let mut bytes = image(18, 0, &[(ram(&ESP32_P4), &[0; 4])]);
    for count in [0, 17, 255] {
        bytes[1] = count;
        assert_eq!(read(&bytes), Err(ReadError::SegmentCount { count }));
    }
}
