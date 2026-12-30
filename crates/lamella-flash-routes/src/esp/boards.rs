//! What the flash of an Espressif board holds, made up for the tests of what reads and writes it.

use lamella_esp_chip::EspChip;

/// A flash of `size` erased bytes.
pub(crate) fn erased(size: usize) -> Vec<u8> {
    vec![0xFF; size]
}

/// Puts `bytes` into `flash` at `offset`.
pub(crate) fn put(flash: &mut [u8], offset: usize, bytes: &[u8]) {
    flash[offset..offset + bytes.len()].copy_from_slice(bytes);
}

/// An image in Espressif's format, for the chip whose number is `chip_id` and for its revisions from `first` to
/// `last`: the header, which gives `entry`, each segment with its load address, the checksum and the SHA-256.
pub(crate) fn image(chip_id: u16, (first, last): (u16, u16), entry: u32, segments: &[(u32, &[u8])]) -> Vec<u8> {
    let mut image = vec![0xE9, u8::try_from(segments.len()).unwrap(), 0x02, 0x4F];
    image.extend(entry.to_le_bytes());
    image.extend([0xEE, 0, 0, 0]);
    image.extend(chip_id.to_le_bytes());
    image.push(0);
    image.extend(first.to_le_bytes());
    image.extend(last.to_le_bytes());
    image.extend([0, 0, 0, 0, 1]);
    for (address, bytes) in segments {
        assert_eq!(bytes.len() % 4, 0, "a segment is whole words");
        image.extend(address.to_le_bytes());
        image.extend(u32::try_from(bytes.len()).unwrap().to_le_bytes());
        image.extend(*bytes);
    }
    while image.len() % 16 != 15 {
        image.push(0);
    }
    image.push(segments.iter().flat_map(|(_, bytes)| bytes.iter()).fold(0xEF, |sum, byte| sum ^ byte));
    let digest = lamella_pe::sha256::sha256(&image);
    image.extend(digest);
    image
}

/// `len` bytes, a multiple of four, that differ from one place to the next and from one `seed` to another.
pub(crate) fn pattern(len: usize, seed: u32) -> Vec<u8> {
    (0..len as u32).map(|n| (n.wrapping_mul(2_654_435_761).rotate_left(seed % 31) >> 13) as u8 ^ seed as u8).collect()
}

/// `text` in a field of `len` bytes, ended by a zero.
fn field(text: &str, len: usize) -> Vec<u8> {
    let mut field = text.as_bytes().to_vec();
    field.resize(len, 0);
    field
}

/// An ESP-IDF application for `chip` that takes a little more than `len` bytes, with the name and the version of its
/// project.
pub(crate) fn application(chip: &EspChip, name: &str, version: &str, len: usize) -> Vec<u8> {
    application_for(chip, (chip.revisions.first, chip.revisions.last), name, version, len)
}

/// [`application`], built for the chip's revisions from the first to the last of `revisions`.
pub(crate) fn application_for(chip: &EspChip, revisions: (u16, u16), name: &str, version: &str, len: usize) -> Vec<u8> {
    application_at(chip, chip.boot.unwrap().flash_window.base, revisions, name, version, len)
}

/// [`application`], built to run from the external RAM that the chip has at `external`: its bootloader copies it there, and no part of it
/// runs in the flash window.
pub(crate) fn application_in_external_ram(chip: &EspChip, external: u32, name: &str, version: &str, len: usize) -> Vec<u8> {
    application_at(chip, external, (chip.revisions.first, chip.revisions.last), name, version, len)
}

/// [`application_for`], whose constants and code run from the addresses that begin at `window`.
fn application_at(chip: &EspChip, window: u32, revisions: (u16, u16), name: &str, version: &str, len: usize) -> Vec<u8> {
    let boot = chip.boot.unwrap();
    let mut constants = 0xABCD_5432_u32.to_le_bytes().to_vec();
    constants.extend([0; 12]);
    constants.extend(field(version, 32));
    constants.extend(field(name, 32));
    constants.resize(256, 0);
    let code = pattern(len.next_multiple_of(4), version.len() as u32 + 7);
    let ram = boot.image_ram.base;
    image(boot.chip_id, revisions, ram, &[(window + 0x20, &constants), (ram, &[0x13, 0, 0, 0]), (window + 0x1_0020, &code)])
}

/// A bootloader of ESP-IDF `version` for `chip`, about as large as they are.
pub(crate) fn bootloader(chip: &EspChip, version: &str) -> Vec<u8> {
    let boot = chip.boot.unwrap();
    let mut data = vec![80, 0, 0, 0, 1, 0, 0, 0];
    data.extend(field(version, 32));
    data.extend(field("Dec 28 2026 06:00:00", 24));
    data.resize(0x1000, 0x5A);
    let ram = boot.image_ram.base;
    image(boot.chip_id, (chip.revisions.first, chip.revisions.last), ram + 0x2000, &[(ram, &data), (ram + 0x2000, &pattern(0x4000, 3))])
}

/// An entry of a partition table: the partition's name, its type and subtype, its offset and its size.
pub(crate) type Entry = (&'static str, u8, u8, u32, u32);

/// The partition table with `entries`, one sector of the flash, with the MD5 of its entries behind them.
pub(crate) fn table(entries: &[Entry]) -> Vec<u8> {
    let mut table = entries_alone(entries);
    let digest = lamella_esp_serial::md5(&table);
    table.extend([0xEB, 0xEB]);
    table.extend([0xFF; 14]);
    table.extend(digest);
    table.resize(0x1000, 0xFF);
    table
}

/// The entries of a partition table, with nothing behind them.
pub(crate) fn entries_alone(entries: &[Entry]) -> Vec<u8> {
    let mut table = Vec::new();
    for (name, kind, subtype, offset, size) in entries {
        table.extend([0xAA, 0x50, *kind, *subtype]);
        table.extend(offset.to_le_bytes());
        table.extend(size.to_le_bytes());
        table.extend(field(name, 16));
        table.extend([0; 4]);
    }
    table
}

/// The partitions of ESP-IDF's "single factory app" table, with a factory partition of `size` bytes.
pub(crate) const fn factory(size: u32) -> [Entry; 3] {
    [("nvs", 1, 2, 0x9000, 0x6000), ("phy_init", 1, 1, 0xF000, 0x1000), ("factory", 0, 0, 0x1_0000, size)]
}

/// A board as it comes from its maker, with 4 MB of flash: ESP-IDF's bootloader, its table with a factory partition of
/// 1 MB, the program "demo" in it, and a file system behind it.
pub(crate) fn shipped(chip: &EspChip) -> Vec<u8> {
    let mut flash = erased(4 << 20);
    put(&mut flash, chip.boot.unwrap().flash_offset as usize, &bootloader(chip, "v5.5.2"));
    let [nvs, phy, factory] = factory(0x10_0000);
    put(&mut flash, 0x8000, &table(&[nvs, phy, factory, ("storage", 1, 0x82, 0x11_0000, 0x10_0000)]));
    put(&mut flash, 0x9000, &pattern(0x6000, 1));
    put(&mut flash, 0x1_0000, &application(chip, "demo", "1.2", 0x1_2000));
    put(&mut flash, 0x11_0000, &pattern(0x10_0000, 2));
    flash
}

/// The record of an update: its number and its state, with the checksum of the number.
pub(crate) fn update(sequence: u32, state: u32) -> Vec<u8> {
    let mut record = sequence.to_le_bytes().to_vec();
    record.extend([0xFF; 20]);
    record.extend(state.to_le_bytes());
    record.extend(checksum(sequence).to_le_bytes());
    record
}

/// The checksum that an update's record carries for each number the tests use.
fn checksum(sequence: u32) -> u32 {
    match sequence {
        1 => 0x4743_989A,
        2 => 0x55F6_3774,
        3 => 0xED4A_5011,
        other => panic!("no checksum is given here for {other}"),
    }
}
