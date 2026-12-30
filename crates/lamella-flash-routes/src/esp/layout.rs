//! What an Espressif board's flash holds before a write: what the chip's ROM starts, and the partition table by
//! which an ESP-IDF bootloader finds its programs.
//!
//! A bootloader's programs lie in partitions, and where those are is not a fact of the board: each ESP-IDF project
//! brings its own partition table, and may move the table itself. So it is read from the flash.

use std::fmt;

use lamella_esp_chip::{Boot, EspChip};
use lamella_esp_image::read::Starter;
use lamella_esp_serial::md5;
use lamella_flash_backend::progress::REPLACES;

use crate::region::RegionSpan;

/// How far into the flash a partition table is looked for.
const TABLES_UP_TO: u32 = 0x2_0000;
/// The flash sector a partition table begins on.
const SECTOR: u32 = 0x1000;
/// The length of one entry of the table.
const ENTRY: usize = 32;
/// The most bytes a table has.
const TABLE: u32 = 0xC00;
/// The first two bytes of a partition's entry, and of the entry that holds the table's MD5.
const PARTITION: [u8; 2] = [0xAA, 0x50];
const CHECK: [u8; 2] = [0xEB, 0xEB];
/// Where a program's or a bootloader's description begins in its image: behind the headers.
const DESCRIPTION: u32 = 32;
/// How many bytes of a description are read: up to the ESP-IDF version of a bootloader's, and up to the name of a
/// program's.
const DESCRIBED: u32 = 80;
/// The word that begins a program's description, and the byte that begins a bootloader's.
const PROGRAM: [u8; 4] = 0xABCD_5432_u32.to_le_bytes();
const BOOTLOADER: u8 = 80;
/// What an ESP-IDF bootloader calls itself in its log, and holds as text.
const BANNER: &[u8] = b"2nd stage bootloader";

/// Reads the flash: the offset, then how many bytes.
pub(super) type Read<'a> = &'a mut dyn FnMut(u32, u32) -> Result<Vec<u8>, String>;

/// A partition of the flash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Partition {
    pub name: String,
    kind: u8,
    subtype: u8,
    pub offset: u32,
    pub size: u32,
}

impl Partition {
    /// One past its last byte.
    pub fn end(&self) -> u32 {
        self.offset.saturating_add(self.size)
    }

    /// The number of the update slot that a program partition is, `ota_0` to `ota_15`.
    fn slot(&self) -> Option<u8> {
        (self.kind == 0 && self.subtype & 0xF0 == 0x10).then_some(self.subtype & 0x0F)
    }

    /// Whether it holds the record of which update slot starts.
    fn chooses(&self) -> bool {
        (self.kind, self.subtype) == (1, 0)
    }
}

impl fmt::Display for Partition {
    /// Its name and its place, as `"factory" (0x10000 to 0x60ffff)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} ({:#x} to {:#x})", self.name, self.offset, self.end().saturating_sub(1))
    }
}

/// A partition table, and the program partition that a bootloader starts by it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Table {
    /// Where the table lies in the flash.
    pub offset: u32,
    pub partitions: Vec<Partition>,
    /// Which of the partitions starts, by its place in the list. A table may have no partition for a program.
    starts: Option<usize>,
    /// The program in that partition, by the name and version that its description gives, or `None` where the partition
    /// holds no image for this chip.
    pub program: Option<String>,
}

impl Table {
    /// The partition that a bootloader starts a program from.
    pub fn starts(&self) -> Option<&Partition> {
        self.starts.map(|at| &self.partitions[at])
    }

    /// The program that a bootloader starts by this table and the partition it is in, or why it starts none.
    fn leads_to(&self) -> String {
        match (self.starts(), &self.program) {
            (Some(partition), Some(program)) => format!("{program}, from {partition}"),
            (Some(partition), None) => format!("nothing, for {partition} holds no program for this chip"),
            (None, _) => String::from("nothing, for no partition is for a program"),
        }
    }

    /// How many partitions hold programs.
    pub fn programs(&self) -> usize {
        self.partitions.iter().filter(|partition| partition.kind == 0).count()
    }
}

/// What a board's flash holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Layout {
    /// The bootloader that the chip's ROM starts, by its description, where one is there.
    pub bootloader: Option<String>,
    /// The partition tables behind it: the one that it uses, and beside that one any that an earlier project left there. Nothing in the
    /// flash tells them apart.
    pub tables: Vec<Table>,
}

impl Layout {
    /// The layout in a person's words, a line at a time.
    pub fn told(&self) -> Vec<String> {
        let bootloader = self.bootloader.as_deref().unwrap_or("no bootloader").trim_start_matches("the ");
        let mut lines = vec![format!("bootloader: {bootloader}")];
        if self.tables.is_empty() {
            lines.push(String::from("partition table: none in use"));
        }
        for table in &self.tables {
            lines.push(format!("partition table: at {:#x}", table.offset));
            lines.extend(table.partitions.iter().map(|partition| format!("  {partition}")));
            lines.push(format!("starts: {}", table.leads_to()));
        }
        if self.tables.len() > 1 {
            lines.push(String::from("in use: one of these tables, and nothing in the flash tells which"));
        }
        lines
    }
}

/// What `chip`'s flash of `flash_size` bytes holds, which `read` reads.
///
/// # Errors
/// A read that fails.
pub(super) fn find(chip: &EspChip, flash_size: u32, read: Read<'_>) -> Result<Layout, String> {
    let Some(boot) = chip.boot else {
        return Ok(Layout::default());
    };
    let head = read(boot.flash_offset, DESCRIPTION + DESCRIBED)?;
    let image = is_image(&head, boot.chip_id);
    let in_place = match boot.first_stage {
        Some(stage) if image => read(stage.program_offset, 8)? == [stage.magic.to_le_bytes(); 2].concat(),
        _ => false,
    };
    if !image || in_place {
        return Ok(Layout::default());
    }
    let mut tables = Vec::new();
    for offset in (boot.flash_offset + SECTOR..=TABLES_UP_TO).step_by(SECTOR as usize) {
        if read(offset, ENTRY as u32)?.starts_with(&PARTITION)
            && let Some(partitions) = parse(&read(offset, TABLE)?, flash_size)
        {
            let starts = starting(&partitions, read)?;
            let program = match starts {
                Some(at) => described(&read(partitions[at].offset, DESCRIPTION + DESCRIBED)?, boot.chip_id),
                None => None,
            };
            tables.push(Table { offset, partitions, starts, program });
        }
    }
    let description = &head[DESCRIPTION as usize..];
    let version = text(&description[8..40]);
    if description[0] == BOOTLOADER && !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Ok(Layout { bootloader: Some(format!("the bootloader of ESP-IDF {version}")), tables });
    }
    if let Some(table) = tables.first() {
        let there = read(boot.flash_offset, table.offset - boot.flash_offset)?;
        if there.windows(BANNER.len()).any(|text| text == BANNER) {
            return Ok(Layout { bootloader: Some(String::from("the bootloader")), tables });
        }
    }
    Ok(Layout::default())
}

/// Where an image goes in the flash, and what a person is told of it before anything is erased.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Place {
    pub base: u32,
    pub said: Option<String>,
}

/// Where an image of `len` bytes that `starter` starts goes in a flash that holds `layout`, on a chip that boots as
/// `boot` says. `stated` is the offset that the image's record gives, where it has one.
///
/// # Errors
/// A program for a bootloader on a board that has none, or more than one partition table, or no partition for it, or too small a one;
/// and a record that gives another offset than the one where the image would start.
pub(super) fn place(boot: &Boot, layout: &Layout, starter: Starter, len: usize, stated: Option<u32>) -> Result<Place, String> {
    let at = boot.flash_offset;
    let agreed = |base: u32, whose: &str| match stated {
        Some(stated) if stated != base => Err(format!(
            "the image's record says that it belongs at {stated:#x} in the flash, and {whose} starts it from {base:#x}"
        )),
        _ => Ok(base),
    };
    if starter == Starter::Rom {
        let programs = layout.tables.iter().filter_map(|table| {
            Some(format!("{} in the partition {}", table.program.as_ref()?, table.starts()?))
        });
        let lost = match programs.collect::<Vec<_>>().join(" and ") {
            none if none.is_empty() => none,
            programs => format!(", {programs} among them"),
        };
        let said = layout.bootloader.as_ref().map(|bootloader| {
            format!(
                "{REPLACES}{bootloader} at {at:#x} in the flash. The programs that it starts will not start any \
                 more{lost}.\nTo have one back, flash its project again with ESP-IDF, which writes the bootloader and \
                 the partition table with it.{}",
                data_under(layout, at, len)
            )
        });
        return Ok(Place { base: agreed(at, "the chip's ROM")?, said });
    }
    let again = "Flash its project with ESP-IDF once, which writes both with the program.";
    let Some(bootloader) = &layout.bootloader else {
        return Err(format!(
            "it is a program that a bootloader starts, and this board's flash has no bootloader at {at:#x}, and no \
             partition table that tells where the program goes. {again}"
        ));
    };
    let table = match layout.tables.as_slice() {
        [table] => table,
        [] => {
            return Err(format!(
                "it is a program that a bootloader starts, and this board's flash has a bootloader at {at:#x}, and no \
                 partition table that tells where the program goes. {again}"
            ));
        }
        several => return Err(undecided(several)),
    };
    let Some(partition) = table.starts() else {
        return Err(format!(
            "it is a program that a bootloader starts, and the partition table at {:#x} in this board's flash has no \
             partition for one",
            table.offset
        ));
    };
    if len as u64 > u64::from(partition.size) {
        return Err(format!(
            "it is {len} B, and the partition {partition}, which this board's bootloader starts a program from, holds {} B",
            partition.size
        ));
    }
    let chosen = match table.programs() {
        0 | 1 => String::new(),
        several => format!(", the one of {several} program partitions that the bootloader starts"),
    };
    let replaced = table.program.as_ref().map(|program| format!(", in place of {program}")).unwrap_or_default();
    let said = format!(
        "Keeping {bootloader} at {at:#x} and the partition table at {:#x}. The program goes into the partition \
         {partition}{chosen}{replaced}.",
        table.offset
    );
    Ok(Place { base: agreed(partition.offset, "this board's bootloader")?, said: Some(said) })
}

/// What a person is told of the partitions with data that an image of `len` bytes at `at` reaches over: nothing where it reaches over none.
fn data_under(layout: &Layout, at: u32, len: usize) -> String {
    let end = (u64::from(at) + len as u64).next_multiple_of(u64::from(SECTOR));
    let partitions = layout.tables.iter().flat_map(|table| &table.partitions);
    let mut data: Vec<&Partition> =
        partitions.filter(|partition| partition.kind != 0 && u64::from(partition.offset) < end && at < partition.end()).collect();
    data.sort_by_key(|partition| partition.offset);
    data.dedup();
    if data.is_empty() {
        return String::new();
    }
    let named: Vec<String> = data.iter().map(ToString::to_string).collect();
    format!(
        "\nThe image also reaches over {}. What is stored there, such as settings, is erased with it, and does not come back with the \
         project.",
        named.join(", ")
    )
}

/// The refusal of a program for a bootloader on a board whose flash holds more than one partition table: what each leads to, and how the old one is
/// erased.
fn undecided(tables: &[Table]) -> String {
    let told: String = tables.iter().map(|table| format!("\n  at {:#x}, which starts {}", table.offset, table.leads_to())).collect();
    let erased: String = tables
        .iter()
        .map(|table| format!("\n  esptool erase-region {0:#x} {SECTOR:#x}, if the one at {0:#x} is the old one", table.offset))
        .collect();
    format!(
        "it is a program that a bootloader starts, and this board's flash holds more than one partition table, so the partition it belongs in \
         is not known:{told}\nThe bootloader uses the one at the offset that its ESP-IDF project gives (CONFIG_PARTITION_TABLE_OFFSET, 0x8000 \
         unless the project changes it). The other is left from an earlier project. Erase that one with Espressif's esptool, which ESP-IDF \
         installs, and write the program again:{erased}"
    )
}

/// Whether `region` can be written beside what the flash keeps: it must cover no partition of the board's own table, and
/// not `image`, the span of the image of the same write.
///
/// # Errors
/// What it would cover.
pub(super) fn clear_of(region: &RegionSpan, layout: &Layout, image: Option<(u32, u32)>) -> Result<(), String> {
    let (start, end) = (region.base, region.base.saturating_add(u32::try_from(region.bytes.len()).unwrap_or(u32::MAX)));
    let covers = |from: u32, to: u32| from < end && start < to;
    let what = if let Some((from, to)) = image.filter(|(from, to)| covers(*from, *to)) {
        format!("the image of this write, which takes {from:#x} to {:#x}", to - 1)
    } else {
        let partitions = layout.tables.iter().flat_map(|table| &table.partitions);
        match partitions.filter(|partition| covers(partition.offset, partition.end())).min_by_key(|partition| partition.offset) {
            Some(partition) => format!("the partition {partition} of the board's own partition table"),
            None => return Ok(()),
        }
    };
    Err(format!("{} goes to {start:#x} to {:#x} in the flash, over {what}", region.name, end - 1))
}

/// Whether `head` begins as an image for the chip whose number is `chip_id`.
fn is_image(head: &[u8], chip_id: u16) -> bool {
    head.first() == Some(&0xE9) && head.get(12..14) == Some(&chip_id.to_le_bytes())
}

/// The program that begins with `head`, by the name and the version of its description, where it is an image for the
/// chip whose number is `chip_id`.
fn described(head: &[u8], chip_id: u16) -> Option<String> {
    let description = is_image(head, chip_id).then(|| &head[DESCRIPTION as usize..])?;
    let named = description.starts_with(&PROGRAM).then(|| (text(&description[48..80]), text(&description[16..48])));
    Some(match named {
        Some((name, version)) if !name.is_empty() && !version.is_empty() => format!("{name:?} (version {version})"),
        Some((name, _)) if !name.is_empty() => format!("{name:?}"),
        _ => String::from("a program that gives no name"),
    })
}

/// The text in `field`, which a zero byte ends.
fn text(field: &[u8]) -> String {
    let end = field.iter().position(|byte| *byte == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// The little-endian word of `bytes` at `at`.
fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The partitions that `sector` lists, or `None` where it is no whole table: entries up to one that holds the MD5 of the
/// ones before it, or up to an erased one, each inside a flash of `flash_size` bytes.
fn parse(sector: &[u8], flash_size: u32) -> Option<Vec<Partition>> {
    let mut partitions = Vec::new();
    for (at, entry) in sector.chunks_exact(ENTRY).enumerate() {
        if entry.starts_with(&PARTITION) {
            let (offset, size) = (word(entry, 4), word(entry, 8));
            offset.checked_add(size).filter(|end| *end <= flash_size)?;
            partitions.push(Partition { name: text(&entry[12..28]), kind: entry[2], subtype: entry[3], offset, size });
        } else if entry.starts_with(&CHECK) {
            return (entry[16..] == md5(&sector[..at * ENTRY])).then_some(partitions);
        } else {
            return (at > 0 && entry.iter().all(|byte| *byte == 0xFF)).then_some(partitions);
        }
    }
    None
}

/// Which of `partitions` a bootloader starts a program from: the update slot that the record of the last update names, where
/// a table has both; else the factory partition, the first update slot or the test partition, in this order.
fn starting(partitions: &[Partition], read: Read<'_>) -> Result<Option<usize>, String> {
    let position = |is: &dyn Fn(&Partition) -> bool| partitions.iter().position(is);
    let slots = partitions.iter().filter_map(Partition::slot).count() as u32;
    if slots != 0
        && let Some(chooser) = partitions.iter().find(|partition| partition.chooses())
    {
        let records = [read(chooser.offset, ENTRY as u32)?, read(chooser.offset + SECTOR, ENTRY as u32)?];
        if let Some(sequence) = records.iter().filter_map(|record| update(record)).max() {
            let slot = ((sequence - 1) % slots) as u8;
            if let Some(chosen) = position(&|partition| partition.slot() == Some(slot)) {
                return Ok(Some(chosen));
            }
        }
    }
    Ok(position(&|partition| (partition.kind, partition.subtype) == (0, 0))
        .or_else(|| position(&|partition| partition.slot() == Some(0)))
        .or_else(|| position(&|partition| partition.slot().is_some()))
        .or_else(|| position(&|partition| (partition.kind, partition.subtype) == (0, 0x20))))
}

/// The number of the update that `record` stands for, or `None` for an erased record, a damaged one, and one whose program
/// the bootloader does not start: it was found not to work, or it was started once and has not said that it works.
fn update(record: &[u8]) -> Option<u32> {
    let (sequence, state) = (word(record, 0), word(record, 24));
    let taken = !matches!(sequence, 0 | u32::MAX) && !matches!(state, 1 | 3 | 4) && word(record, 28) == crc(&record[..4]);
    taken.then_some(sequence)
}

/// The checksum of an update's record: CRC-32, begun with zero.
fn crc(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(0u32, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| crc >> 1 ^ if crc & 1 != 0 { 0xEDB8_8320 } else { 0 })
    })
}

#[cfg(test)]
mod tests;
