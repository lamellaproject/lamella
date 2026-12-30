use super::*;
use crate::esp::boards::{
    application, bootloader, entries_alone, erased, factory, image, pattern, put, shipped, table, update, Entry,
};
use lamella_esp_chip::{CHIPS, ESP32_C6, ESP32_P4, ESP32_S31};

/// What `flash` holds, for `chip`.
fn layout(chip: &EspChip, flash: &[u8]) -> Result<Layout, String> {
    find(chip, flash.len() as u32, &mut |offset, len| Ok(flash[offset as usize..(offset + len) as usize].to_vec()))
}

/// The table that `flash` holds, which a bootloader uses.
fn table_in(chip: &EspChip, flash: &[u8]) -> Table {
    let [table] = <[Table; 1]>::try_from(layout(chip, flash).unwrap().tables).expect("one table");
    table
}

/// **A BOARD's BOOTLOADER, ITS PARTITION TABLE AND THE PROGRAM IT STARTS ARE FOUND IN ITS FLASH**, on each chip from the
/// offset its ROM boots from, with the names they give themselves.
#[test]
fn a_boards_bootloader_its_table_and_its_program_are_found_in_its_flash() {
    for chip in CHIPS {
        let found = layout(chip, &shipped(chip)).unwrap();
        assert_eq!(found.bootloader.as_deref(), Some("the bootloader of ESP-IDF v5.5.2"), "{}", chip.name);
        let [table] = found.tables.as_slice() else { panic!("{}: {:?}", chip.name, found.tables) };
        assert_eq!((table.offset, table.partitions.len(), table.programs()), (0x8000, 4, 1), "{}", chip.name);
        let starts = table.starts().unwrap();
        assert_eq!((starts.name.as_str(), starts.offset, starts.size), ("factory", 0x1_0000, 0x10_0000));
        assert_eq!(table.program.as_deref(), Some("\"demo\" (version 1.2)"));
        assert_eq!(starts.to_string(), "\"factory\" (0x10000 to 0x10ffff)");
    }
}

/// A flash with the table that Espressif's demos for the ESP32-P4X-Function-EV-Board use, at 0x10000, and their program "phone",
/// over a board as it was shipped, whose own table is at 0x8000.
fn with_a_moved_table() -> Vec<u8> {
    let mut flash = shipped(&ESP32_P4);
    let moved: [Entry; 3] =
        [("nvs", 1, 2, 0x1_1000, 0x6000), ("phy_init", 1, 1, 0x1_7000, 0x1000), ("factory", 0, 0, 0x2_0000, 0x20_0000)];
    put(&mut flash, 0x1_0000, &table(&moved));
    put(&mut flash, 0x2_0000, &application(&ESP32_P4, "phone", "3", 0x9000));
    flash
}

/// **A TABLE THAT A PROJECT MOVED IS FOUND WHERE IT IS.**
#[test]
fn a_table_that_a_project_moved_is_found_where_it_is() {
    let mut flash = with_a_moved_table();
    put(&mut flash, 0x8000, &[0xFF; 0x1000]);
    let found = table_in(&ESP32_P4, &flash);
    assert_eq!((found.offset, found.starts().unwrap().offset), (0x1_0000, 0x2_0000));
    assert_eq!(found.program.as_deref(), Some("\"phone\" (version 3)"));
}

/// **BETWEEN TWO TABLES NOTHING IS GUESSED**, also where only one of them leads to a program: the other may be the one that the bootloader uses,
/// with its program not written yet. A program for a bootloader is refused, with what each table leads to and how the old one is erased. An image
/// that the ROM starts needs no table.
#[test]
fn between_two_tables_nothing_is_guessed() {
    let chip = &ESP32_P4;
    let boot = chip.boot.unwrap();
    let found = layout(chip, &with_a_moved_table()).unwrap();
    let why = place(&boot, &found, Starter::Bootloader, 100, None).unwrap_err();
    assert_eq!(
        why,
        "it is a program that a bootloader starts, and this board's flash holds more than one partition table, so the partition it belongs in is not \
         known:\n  at 0x8000, which starts nothing, for \"factory\" (0x10000 to 0x10ffff) holds no program for this chip\n  at 0x10000, which starts \
         \"phone\" (version 3), from \"factory\" (0x20000 to 0x21ffff)\nThe bootloader uses the one at the offset that its ESP-IDF project gives \
         (CONFIG_PARTITION_TABLE_OFFSET, 0x8000 unless the project changes it). The other is left from an earlier project. Erase that one with \
         Espressif's esptool, which ESP-IDF installs, and write the program again:\n  esptool erase-region 0x8000 0x1000, if the one at 0x8000 is the \
         old one\n  esptool erase-region 0x10000 0x1000, if the one at 0x10000 is the old one"
    );
    assert_eq!(found.told().last().unwrap(), "in use: one of these tables, and nothing in the flash tells which");
    let said = place(&boot, &found, Starter::Rom, 100, None).unwrap().said.unwrap();
    assert!(said.contains("\"phone\" (version 3) in the partition \"factory\" (0x20000 to 0x21ffff) among them"), "{said}");
}

/// **WHERE NO BOOTLOADER IS, NO TABLE IS IN USE**: an erased flash, a program behind the first stage of this build or behind the ROM's direct
/// boot, with the table of an earlier project still in the flash, and an image for another chip.
#[test]
fn where_no_bootloader_is_no_table_is_in_use() {
    let none = Ok(Layout::default());
    for chip in CHIPS {
        assert_eq!(layout(chip, &erased(4 << 20)), none, "{}", chip.name);
    }
    let words = 0xAEDB_041D_u32.to_le_bytes().repeat(2);
    let mut direct = shipped(&ESP32_C6);
    put(&mut direct, 0, &words);
    assert_eq!(layout(&ESP32_C6, &direct), none, "a program in place, started by the ROM's direct boot");
    let mut staged = shipped(&ESP32_S31);
    put(&mut staged, 0x3000, &words);
    assert_eq!(layout(&ESP32_S31, &staged), none, "a program in place, behind the first stage");
    let mut foreign = shipped(&ESP32_S31);
    put(&mut foreign, 0x2000, &bootloader(&ESP32_P4, "v5.5.2"));
    assert_eq!(layout(&ESP32_S31, &foreign), none, "a bootloader for another chip");
    for chip in CHIPS {
        let boot = chip.boot.unwrap();
        for first in [5, 80] {
            let mut code = pattern(0x2000, 5);
            code[0] = first;
            let ram = boot.image_ram.base;
            let mut flash = shipped(chip);
            put(&mut flash, boot.flash_offset as usize, &image(boot.chip_id, (0, 399), ram, &[(ram, &code)]));
            assert_eq!(layout(chip, &flash), none, "{}: a program that the ROM loads into the RAM", chip.name);
        }
    }
}

/// **A BOOTLOADER THAT DOES NOT DESCRIBE ITSELF IS KNOWN BY WHAT IT LOGS**: ESP-IDF's older ones have no description.
#[test]
fn a_bootloader_that_does_not_describe_itself_is_known_by_what_it_logs() {
    for chip in CHIPS {
        let boot = chip.boot.unwrap();
        let ram = boot.image_ram.base;
        let mut data = pattern(0x1000, 5);
        put(&mut data, 0x123, b"ESP-IDF %s 2nd stage bootloader");
        let mut flash = shipped(chip);
        put(&mut flash, boot.flash_offset as usize, &image(boot.chip_id, (0, 399), ram, &[(ram, &data)]));
        assert_eq!(layout(chip, &flash).unwrap().bootloader.as_deref(), Some("the bootloader"), "{}", chip.name);
        assert_eq!(table_in(chip, &flash).program.as_deref(), Some("\"demo\" (version 1.2)"), "{}", chip.name);
    }
}

/// **AMONG SEVERAL PROGRAMS THE ONE THAT THE BOOTLOADER STARTS IS FOUND BY ITS OWN RECORD**: the factory program while the record of
/// updates is erased, or the first slot where there is no factory one; else the slot that the latest whole record of a working update
/// names, counted round the slots. An update that was started once and has not said that it works is given up at the next start, and that
/// is the start which follows a write.
#[test]
fn among_several_programs_the_one_that_starts_is_found_by_the_bootloaders_own_record() {
    let slots: [Entry; 3] =
        [("otadata", 1, 0, 0xD000, 0x2000), ("ota_0", 0, 0x10, 0x11_0000, 0x1_0000), ("ota_1", 0, 0x11, 0x21_0000, 0x1_0000)];
    let with_factory: Vec<Entry> = slots.into_iter().chain([("factory", 0, 0, 0x1_0000, 0x1_0000)]).collect();
    let damaged = |mut record: Vec<u8>| {
        record[28] ^= 1;
        record
    };
    let starts = |entries: &[Entry], first: &[u8], second: &[u8]| {
        let mut flash = erased(4 << 20);
        put(&mut flash, 0x2000, &bootloader(&ESP32_P4, "v5.5.2"));
        put(&mut flash, 0x8000, &table(entries));
        put(&mut flash, 0xD000, first);
        put(&mut flash, 0xE000, second);
        table_in(&ESP32_P4, &flash).starts().unwrap().name.clone()
    };
    let (none, one, two, three) = (vec![], update(1, u32::MAX), update(2, 2), update(3, 2));
    assert_eq!(starts(&with_factory, &none, &none), "factory");
    assert_eq!(starts(&slots, &none, &none), "ota_0");
    assert_eq!(starts(&with_factory, &one, &none), "ota_0");
    assert_eq!(starts(&with_factory, &one, &two), "ota_1", "the later of two");
    assert_eq!(starts(&with_factory, &three, &two), "ota_0", "the third update went round to the first slot");
    assert_eq!(starts(&with_factory, &one, &damaged(two.clone())), "ota_0");
    assert_eq!(starts(&with_factory, &damaged(one.clone()), &none), "factory");
    for (state, name) in [(0, "ota_1"), (1, "ota_0"), (2, "ota_1"), (3, "ota_0"), (4, "ota_0")] {
        assert_eq!(starts(&with_factory, &one, &update(2, state)), name, "state {state}");
    }
    assert_eq!(starts(&with_factory, &update(1, 1), &none), "factory", "an update that has not said that it works");
    let tests: [Entry; 1] = [("test", 0, 0x20, 0x1_0000, 0x1_0000)];
    assert_eq!(starts(&tests, &none, &none), "test");
}

/// **ONLY A WHOLE TABLE IS TAKEN FOR ONE**: its entries end in their MD5 or, in a table made without one, in an erased entry, and every
/// partition lies inside the flash.
#[test]
fn only_a_whole_table_is_taken_for_one() {
    let entries = factory(0x10_0000);
    let good = table(&entries);
    assert_eq!(parse(&good[..0xC00], 4 << 20).unwrap().len(), 3);
    assert_eq!(parse(&good[..0xC00], 1 << 20), None, "a partition past the end of the flash");
    for at in [4, 13, 0x60, 0x70] {
        let mut damaged = good[..0xC00].to_vec();
        damaged[at] ^= 0x10;
        assert_eq!(parse(&damaged, 4 << 20), None, "byte {at:#x}");
    }
    let mut unsigned = entries_alone(&entries);
    unsigned.resize(0xC00, 0xFF);
    assert_eq!(parse(&unsigned, 4 << 20).unwrap().len(), 3);
    unsigned.truncate(0x60);
    assert_eq!(parse(&unsigned, 4 << 20), None, "it does not end");
    assert_eq!(parse(&[0xFF; 0xC00], 4 << 20), None);
}

/// **THE CHECKSUM OF AN UPDATE's RECORD IS ESP-IDF's.**
#[test]
fn the_checksum_of_an_updates_record_is_esp_idfs() {
    assert_eq!([1u32, 2, 3].map(|sequence| crc(&sequence.to_le_bytes())), [0x4743_989A, 0x55F6_3774, 0xED4A_5011]);
}

/// A program for a bootloader.
const PROGRAM_FOR_A_BOOTLOADER: Starter = Starter::Bootloader;

/// **A PROGRAM FOR A BOOTLOADER GOES INTO THE PARTITION THAT THE BOARD's BOOTLOADER STARTS**, and the person is told what stays, where the
/// program goes, and what it takes the place of.
#[test]
fn a_program_for_a_bootloader_goes_into_the_partition_that_starts() {
    let chip = &ESP32_P4;
    let boot = chip.boot.unwrap();
    let mut flash = shipped(chip);
    let found = place(&boot, &layout(chip, &flash).unwrap(), PROGRAM_FOR_A_BOOTLOADER, 0x10_0000, None).unwrap();
    assert_eq!(found.base, 0x1_0000);
    assert_eq!(
        found.said.unwrap(),
        "Keeping the bootloader of ESP-IDF v5.5.2 at 0x2000 and the partition table at 0x8000. The program goes into the \
         partition \"factory\" (0x10000 to 0x10ffff), in place of \"demo\" (version 1.2)."
    );
    let several: [Entry; 3] =
        [("otadata", 1, 0, 0xD000, 0x2000), ("ota_0", 0, 0x10, 0x11_0000, 0x1_0000), ("ota_1", 0, 0x11, 0x21_0000, 0x1_0000)];
    put(&mut flash, 0x8000, &table(&several));
    put(&mut flash, 0xD000, &update(2, 2));
    put(&mut flash, 0xE000, &[0xFF; 32]);
    let found = place(&boot, &layout(chip, &flash).unwrap(), PROGRAM_FOR_A_BOOTLOADER, 100, Some(0x21_0000)).unwrap();
    assert_eq!(found.base, 0x21_0000);
    let said = found.said.unwrap();
    assert!(said.contains("\"ota_1\" (0x210000 to 0x21ffff), the one of 2 program partitions that the bootloader starts"), "{said}");
}

/// **A PROGRAM FOR A BOOTLOADER THAT HAS NO PLACE ON THE BOARD IS REFUSED, SAYING WHY**: no bootloader, no table, no partition for a program, one
/// that is too small, and a record that gives another offset.
#[test]
fn a_program_for_a_bootloader_that_has_no_place_on_the_board_is_refused_saying_why() {
    let chip = &ESP32_P4;
    let boot = chip.boot.unwrap();
    let refused = |flash: &[u8], len: usize, stated| {
        place(&boot, &layout(chip, flash).unwrap(), PROGRAM_FOR_A_BOOTLOADER, len, stated).unwrap_err()
    };
    let whole = shipped(chip);
    let why = refused(&erased(4 << 20), 100, None);
    assert!(why.contains("no bootloader at 0x2000") && why.contains("ESP-IDF once"), "{why}");
    let mut without_table = whole.clone();
    put(&mut without_table, 0x8000, &[0xFF; 0x1000]);
    let why = refused(&without_table, 100, None);
    assert!(why.contains("a bootloader at 0x2000, and no partition table"), "{why}");
    let mut without_program = whole.clone();
    put(&mut without_program, 0x8000, &table(&factory(0x10_0000)[..2]));
    let why = refused(&without_program, 100, None);
    assert!(why.contains("the partition table at 0x8000") && why.contains("no partition for one"), "{why}");
    let why = refused(&whole, 0x10_0001, None);
    assert!(why.contains("it is 1048577 B") && why.contains("\"factory\"") && why.contains("holds 1048576 B"), "{why}");
    let why = refused(&whole, 100, Some(0x2_0000));
    assert_eq!(why, "the image's record says that it belongs at 0x20000 in the flash, and this board's bootloader starts it from 0x10000");
}

/// **AN IMAGE THAT THE ROM STARTS SAYS WHAT IT TAKES THE PLACE OF, AND HOW TO HAVE IT BACK**, and says nothing on a board that has no
/// bootloader.
#[test]
fn an_image_that_the_rom_starts_says_what_it_takes_the_place_of() {
    let chip = &ESP32_P4;
    let boot = chip.boot.unwrap();
    let mut flash = shipped(chip);
    let found = place(&boot, &layout(chip, &flash).unwrap(), Starter::Rom, 100, None).unwrap();
    assert_eq!(found.base, 0x2000);
    assert_eq!(
        found.said.unwrap(),
        "This replaces the bootloader of ESP-IDF v5.5.2 at 0x2000 in the flash. The programs that it starts will not start any more, \
         \"demo\" (version 1.2) in the partition \"factory\" (0x10000 to 0x10ffff) among them.\nTo have one back, flash its project again \
         with ESP-IDF, which writes the bootloader and the partition table with it."
    );
    put(&mut flash, 0x1_0000, &[0xFF; 32]);
    let said = place(&boot, &layout(chip, &flash).unwrap(), Starter::Rom, 100, None).unwrap().said.unwrap();
    assert!(said.contains("will not start any more.\n"), "{said}");
    let nothing = place(&boot, &layout(chip, &erased(4 << 20)).unwrap(), Starter::Rom, 100, Some(0x2000)).unwrap();
    assert_eq!(nothing, Place { base: 0x2000, said: None });
    let why = place(&boot, &layout(chip, &flash).unwrap(), Starter::Rom, 100, Some(0x1_0000)).unwrap_err();
    assert!(why.contains("belongs at 0x10000") && why.contains("the chip's ROM starts it from 0x2000"), "{why}");
}

/// **AN IMAGE THAT REACHES OVER PARTITIONS WITH DATA NAMES THEM**: what a program stored there, such as its settings, does not come back with the
/// project.
#[test]
fn an_image_that_reaches_over_partitions_with_data_names_them() {
    let chip = &ESP32_P4;
    let boot = chip.boot.unwrap();
    let layout = layout(chip, &shipped(chip)).unwrap();
    let said = |len: usize| place(&boot, &layout, Starter::Rom, len, None).unwrap().said.unwrap();
    assert!(said(0x7000).ends_with("the partition table with it."), "it ends where \"nvs\" begins: {}", said(0x7000));
    let one = said(0x7001);
    assert!(
        one.ends_with(
            "the partition table with it.\nThe image also reaches over \"nvs\" (0x9000 to 0xefff). What is stored there, such as settings, is \
             erased with it, and does not come back with the project."
        ),
        "{one}"
    );
    let more = said(0x10_F000);
    assert!(
        more.contains("over \"nvs\" (0x9000 to 0xefff), \"phy_init\" (0xf000 to 0xffff), \"storage\" (0x110000 to 0x20ffff). What"),
        "{more}"
    );
}

/// **A REGION COVERS NEITHER A PARTITION OF THE BOARD's OWN TABLE NOR THE IMAGE BESIDE IT**, and what it would cover is named.
#[test]
fn a_region_covers_neither_a_partition_nor_the_image() {
    let layout = layout(&ESP32_P4, &shipped(&ESP32_P4)).unwrap();
    let region = |base: u32, len: usize| RegionSpan {
        name: String::from("code.region.bin"),
        base,
        bytes: pattern(len, 9),
        sha256: [0; 32],
        header: 0x1000,
        notices: Vec::new(),
    };
    assert_eq!(clear_of(&region(0x21_0000, 0x1000), &layout, Some((0x1_0000, 0x2_0000))), Ok(()));
    let why = clear_of(&region(0x20_F000, 0x1000), &layout, None).unwrap_err();
    assert_eq!(
        why,
        "code.region.bin goes to 0x20f000 to 0x20ffff in the flash, over the partition \"storage\" (0x110000 to 0x20ffff) of the board's \
         own partition table"
    );
    let why = clear_of(&region(0x21_0000, 0x2000), &layout, Some((0x21_1000, 0x21_2000))).unwrap_err();
    assert!(why.contains("over the image of this write, which takes 0x211000 to 0x211fff"), "{why}");
}
