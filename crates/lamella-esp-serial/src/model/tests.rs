use super::*;
use crate::{data_request, deflate, request, SYNC_PAYLOAD};
use lamella_esp_chip::{ESP32_C6, ESP32_P4, ESP32_S31};

/// A chip in its loader with 64 KiB of flash that holds A5h, attached and described.
fn ready(chip: &EspChip) -> Rom {
    let mut rom = Rom::new(chip, [0, 1, 2, 3, 4, 5], (0, 0), alloc::vec![0xA5; 0x1_0000]);
    enter(&mut rom);
    ask(&mut rom, Command::SpiAttach, &[0, 0]);
    ask(&mut rom, Command::SpiSetParams, &[0, 0x1_0000, 0x1_0000, 0x1000, 0x100, 0xFFFF]);
    rom
}

/// Sets the two signals as a host does to bring the chip into its loader, and takes the ROM's text away.
fn enter(rom: &mut Rom) {
    for (dtr, rts) in [(true, false), (true, true), (false, true), (false, false)] {
        rom.set_dtr(dtr);
        rom.set_rts(rts);
        rom.set_dtr(dtr);
    }
    rom.answers.clear();
}

/// The answer to the request `command` with the argument words `args`: its data and its status bytes.
fn ask(rom: &mut Rom, command: Command, args: &[u32]) -> Vec<u8> {
    let data: Vec<u8> = args.iter().flat_map(|word| word.to_le_bytes()).collect();
    taken(rom, &request(command, &data))
}

/// The data and status bytes that `rom` answers `framed` with.
fn taken(rom: &mut Rom, framed: &[u8]) -> Vec<u8> {
    rom.receive(framed);
    let answer = core::mem::take(&mut rom.answers);
    let frames = FrameReader::new().push(&answer);
    frames.first().map(|frame| frame[HEADER_LEN..].to_vec()).unwrap_or_default()
}

/// **THE MODEL ANSWERS AS AN ESP32-S31's ROM DID, BYTE FOR BYTE**: a SYNC, the reads of three registers, the
/// question which chip it is, the flash attached and described.
#[test]
fn the_model_answers_as_an_esp32_s31s_rom_did() {
    let mut rom = Rom::new(&ESP32_S31, [0x1C, 0x29, 0x04, 0xD0, 0xC4, 0x58], (0, 0), alloc::vec![0xFF; 0x100_0000]);
    rom.registers = alloc::vec![(0x2071_5050, 0x04D0_C458), (0x2071_5054, 0xFFFE_1C29), (0x2071_505C, 0x8800_0000)];
    rom.security[10..12].copy_from_slice(&[0x14, 0x14]);
    enter(&mut rom);
    let sync = [0xC0, 1, 8, 4, 0, 7, 7, 0x12, 0x20, 0, 0, 0, 0, 0xC0];
    rom.receive(&request(Command::Sync, &SYNC_PAYLOAD));
    assert_eq!(core::mem::take(&mut rom.answers), sync.repeat(8));
    for (asked, answered) in [
        ("c0000a0400be00000050507120c0", "c0010a040058c4d00400000000c0"),
        ("c0000a0400ba00000054507120c0", "c0010a0400291cfeff00000000c0"),
        ("c0000a0400b20000005c507120c0", "c0010a04000000008800000000c0"),
        ("c000140000ef000000c0", "c0 01141800 00000088 00000000 00 00000000001414 20000000 00000000 00000000 c0"),
        ("c0000d0800ef0000000000000000000000c0", "c0010d04000000008800000000c0"),
        ("c0 000b1800 fe000000 00000000 00000001 00000100 00100000 00010000 ffff0000 c0", "c0010b04000000008800000000c0"),
    ] {
        rom.receive(&bytes(asked));
        assert_eq!(core::mem::take(&mut rom.answers), bytes(answered), "{asked}");
    }
}

/// The bytes that the hexadecimal digits of `text` spell.
fn bytes(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.chars().filter_map(|digit| digit.to_digit(16)).map(|digit| digit as u8).collect();
    digits.chunks_exact(2).map(|pair| pair[0] << 4 | pair[1]).collect()
}

/// **THE SIGNALS BRING THE CHIP INTO ITS LOADER AND OUT OF IT**, one reset for each, whether or not a host repeats a
/// signal, and the text of each boot says which it is.
#[test]
fn the_signals_bring_the_chip_into_its_loader_and_out_of_it() {
    let mut rom = Rom::new(&ESP32_P4, [0; 6], (3, 2), Vec::new());
    rom.program_says = b"hello\r\n".to_vec();
    for (into, text) in [(ResetInto::DownloadMode, "waiting for download"), (ResetInto::Flash, "hello")] {
        for action in crate::reset_sequence(crate::Connector::ChipUsbSerial, into) {
            match action {
                crate::Action::SetDtr(on) => rom.set_dtr(on),
                crate::Action::SetRts(on) => rom.set_rts(on),
                _ => {}
            }
        }
        assert_eq!(rom.events.last(), Some(&Event::Reset(into)));
        assert_eq!(rom.runs(), into == ResetInto::Flash);
        let said = String::from_utf8(core::mem::take(&mut rom.answers)).unwrap();
        assert!(said.starts_with("ESP-ROM:esp32p4") && said.trim_end().ends_with(text), "{said}");
    }
    assert_eq!(rom.events.len(), 2);
}

/// **EACH LIMIT OF THE LOADER IS ANSWERED WITH ITS ERROR**: a declaration of four words, a packet larger than it takes,
/// a write that begins inside a sector or ends past the flash, and a read of more than 64 bytes or past the end.
#[test]
fn each_limit_of_the_loader_is_answered_with_its_error() {
    let mut rom = ready(&ESP32_C6);
    for (command, args, error) in [
        (Command::FlashBegin, &[4096, 1, 4096, 0][..], 0x05),
        (Command::FlashDeflBegin, &[4096, 1, 0x1804, 0, 0], 0x05),
        (Command::FlashDeflBegin, &[4096, 1, 4096, 0, 1], 0x64),
        (Command::FlashBegin, &[4096, 1, 4096, 0x100, 0], 0x06),
        (Command::FlashBegin, &[0x2000, 2, 4096, 0xF000, 0], 0x06),
        (Command::ReadFlash, &[0, 65], 0x0A),
        (Command::ReadFlash, &[0xFFFF, 2], 0x09),
        (Command::SpiFlashMd5, &[0xFFFF, 2, 0, 0], 0x09),
    ] {
        assert_eq!(ask(&mut rom, command, args), [1, error, 0, 0], "{command:?} {args:?}");
    }
    assert!(rom.flash.iter().all(|byte| *byte == 0xA5), "no refused request touched the flash");
    let read = ask(&mut rom, Command::ReadFlash, &[0xFFFF, 1]);
    assert_eq!((read.len(), read[0]), (68, 0xA5), "an answer has 64 bytes of data, however few are asked for");
}

/// **A WRITE NEEDS ITS SECTORS ERASED, AND ITS PACKETS IN ORDER AND WHOLE**: one that was not declared, a packet out of
/// its turn, and one with another checksum are refused, and bits that are not set cannot be set by a write.
#[test]
fn a_write_needs_its_sectors_erased_and_its_packets_in_order() {
    let mut rom = ready(&ESP32_C6);
    let packet = |n: u32, data: &[u8]| {
        let header: Vec<u8> = [data.len() as u32, n, 0, 0].iter().flat_map(|word| word.to_le_bytes()).collect();
        data_request(Command::FlashData, &header, data)
    };
    assert_eq!(taken(&mut rom, &packet(0, &[1; 8])), [1, 0x05, 0, 0], "nothing was declared");
    assert_eq!(ask(&mut rom, Command::FlashBegin, &[5000, 2, 4096, 0x1000, 0]), [0; 4]);
    assert_eq!(rom.events.last(), Some(&Event::Erased { offset: 0x1000, len: 0x2000 }));
    assert_eq!(taken(&mut rom, &packet(1, &[1; 8])), [1, 0x05, 0, 0], "the second packet first");
    assert_eq!(taken(&mut rom, &packet(0, &[1; 8])), [0; 4]);
    assert_eq!(rom.flash[0x1000..0x100A], [1, 1, 1, 1, 1, 1, 1, 1, 0xFF, 0xFF]);
    let mut wrong = packet(1, &[1; 8]);
    wrong[5] ^= 1;
    assert_eq!(taken(&mut rom, &wrong), [1, 0x07, 0, 0], "another checksum");
    assert_eq!(rom.program(0x1000, &[0xFF; 4]), Err(0x08), "a write sets no bit");
}

/// **A COMPRESSED WRITE REACHES THE FLASH AS IT IS INFLATED**, 32 KiB at a time, whatever the packets' length, for both kinds
/// of block that the compressor writes, and it leaves the flash as the image is.
#[test]
fn a_compressed_write_reaches_the_flash_as_it_is_inflated() {
    let image: Vec<u8> = (0..40_000u32).map(|n| (n * n / 7 % 251) as u8).collect();
    for method in [deflate::Method::Stored, deflate::Method::Fixed] {
        for size in [97, 4096] {
            let mut rom = ready(&ESP32_P4);
            let stream = deflate::zlib(&image, method);
            let packets: Vec<&[u8]> = stream.chunks(size).collect();
            assert_eq!(ask(&mut rom, Command::FlashDeflBegin, &[40_960, packets.len() as u32, size as u32, 0, 0]), [0; 4]);
            for (n, data) in packets.iter().enumerate() {
                let header: Vec<u8> = [data.len() as u32, n as u32, 0, 0].iter().flat_map(|word| word.to_le_bytes()).collect();
                assert_eq!(taken(&mut rom, &data_request(Command::FlashDeflData, &header, data)), [0; 4], "{method:?} {n}");
            }
            assert_eq!(rom.flash[..image.len()], image);
            assert!(rom.flash[image.len()..40_960].iter().all(|byte| *byte == 0xFF));
            assert!(rom.flash[40_960..].iter().all(|byte| *byte == 0xA5), "nothing past the declared sectors");
            assert_eq!(rom.events[rom.events.len() - 2..], [
                Event::Written { offset: 0, len: 0x8000 },
                Event::Written { offset: 0x8000, len: 40_000 - 0x8000 },
            ]);
        }
    }
}

/// **THE ROM CHANGES THE BITS OF THE MASK AND KEEPS THE OTHERS**, for one entry of a request after the other, and a watchdog's
/// configuration takes a change only while it is unlocked. An address where the chip has nothing stops the ROM.
#[test]
fn the_rom_changes_the_bits_of_the_mask_and_keeps_the_others() {
    let mut rom = ready(&ESP32_C6);
    let (config, lock) = (0x600B_1C00, 0x600B_1C18);
    assert_eq!(ask(&mut rom, Command::WriteReg, &[config, 0xFFFF_FFFF, 0xFF, 0]), [0; 4]);
    assert_eq!(rom.word(config), Some(0), "locked");
    let entries = [lock, WATCHDOG_KEY, u32::MAX, 0, config, 0x1234, 0xF0F0, 0, lock, 0, u32::MAX, 0, config, 0, u32::MAX, 0];
    assert_eq!(ask(&mut rom, Command::WriteReg, &entries), [0; 4]);
    assert_eq!((rom.word(config), rom.word(lock)), (Some(0x1030), Some(0)), "in order, and locked again before the last");
    assert_eq!(ask(&mut rom, Command::WriteReg, &[ESP32_P4.watchdogs.rtc, 0, 0, 0]), [], "an address of another chip");
    assert_eq!(ask(&mut rom, Command::GetSecurityInfo, &[]), [], "the ROM has stopped");
}

/// **A WATCHDOG THAT THE PROGRAM LEFT RUNNING RESETS THE CHIP OUT OF ITS LOADER**, once the requests that it was given are
/// taken, whether or not the chip was reset into the loader in between, and one that is stopped does not.
#[test]
fn a_watchdog_that_the_program_left_running_resets_the_chip_out_of_its_loader() {
    for stopped in [false, true] {
        let mut rom = Rom::new(&ESP32_S31, [0; 6], (0, 0), alloc::vec![0xFF; 0x1000]);
        rom.leave_the_watchdog_running(2);
        enter(&mut rom);
        let clear = [0x2080_1018, WATCHDOG_KEY, u32::MAX, 0, 0x2080_1000, 0, WATCHDOG_RUNS, 0];
        let asked = if stopped { ask(&mut rom, Command::WriteReg, &clear) } else { ask(&mut rom, Command::SpiAttach, &[0, 0]) };
        assert_eq!(asked, [0; 4]);
        for _ in 0..3 {
            ask(&mut rom, Command::SpiAttach, &[0, 0]);
        }
        assert_eq!(rom.runs(), !stopped);
        assert_eq!(rom.events.last(), Some(&Event::Reset(if stopped { ResetInto::DownloadMode } else { ResetInto::Flash })));
    }
}

/// **A FLASH WITHOUT ITS SUPPLY IS NOT SAID TO BE WITHOUT IT**: from revision v3.1 of the ESP32-P4 on, the loader answers every command
/// for the flash with success, erases and writes nothing, and gives another digest of the same bytes each time. On an earlier revision
/// the flash has its supply.
#[test]
fn a_flash_without_its_supply_is_not_said_to_be_without_it() {
    for (revision, supplied) in [((3, 0), true), ((3, 1), false), ((3, 2), false)] {
        let mut rom = Rom::new(&ESP32_P4, [0; 6], revision, alloc::vec![0xA5; 0x1_0000]);
        enter(&mut rom);
        assert_eq!(ask(&mut rom, Command::SpiAttach, &[0, 0]), [0; 4]);
        assert_eq!(ask(&mut rom, Command::SpiSetParams, &[0, 0x1_0000, 0x1_0000, 0x1000, 0x100, 0xFFFF]), [0; 4]);
        let mut digests: Vec<Vec<u8>> = (0..3).map(|_| ask(&mut rom, Command::SpiFlashMd5, &[0, 0x1000, 0, 0])).collect();
        digests.sort();
        digests.dedup();
        assert_eq!(digests.len(), if supplied { 1 } else { 3 }, "{revision:?}");
        assert_eq!(ask(&mut rom, Command::FlashDeflBegin, &[4096, 1, 4096, 0, 0]), [0; 4], "{revision:?}");
        assert_eq!(rom.flash[..0x1000], [if supplied { 0xFF } else { 0xA5 }; 0x1000], "{revision:?}");
        assert_eq!(rom.events.len(), if supplied { 2 } else { 1 }, "{revision:?}: the reset, and the erase that was one");
    }
}

/// **IN ITS SECURE DOWNLOAD MODE THE ROM NAMES THE CHIP AND READS NOTHING BACK**, and a read of an address where the chip
/// has nothing stops the ROM until the next reset.
#[test]
fn in_its_secure_download_mode_the_rom_reads_nothing_back() {
    let mut rom = ready(&ESP32_P4);
    rom.security[0] = 0b100;
    assert_eq!(ask(&mut rom, Command::GetSecurityInfo, &[])[12..16], [18, 0, 0, 0]);
    for command in [Command::ReadReg, Command::WriteReg, Command::ReadFlash, Command::SpiFlashMd5] {
        assert_eq!(ask(&mut rom, command, &[ESP32_P4.mac_low, 4, 0, 0]), [1, 0x05, 0, 0], "{command:?}");
    }
    rom.security[0] = 0;
    assert_eq!(ask(&mut rom, Command::ReadReg, &[ESP32_C6.mac_low]), [], "an address of another chip");
    assert_eq!(ask(&mut rom, Command::GetSecurityInfo, &[]), [], "the ROM has stopped");
    enter(&mut rom);
    assert_eq!(ask(&mut rom, Command::GetSecurityInfo, &[])[12..16], [18, 0, 0, 0]);
}
