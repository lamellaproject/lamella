//! A linked program for an Espressif RISC-V chip, laid out as the image the chip's ROM boots from
//! its flash.
//!
//! [`build`] takes the program's linked ELF and one of two forms:
//! - [`Form::InPlace`]: the program runs in place from a board's flash.
//!   - On a chip whose row gives the ROM's direct boot, the flash from the boot offset holds the
//!     direct-boot word twice, then the program at its own place in it. The ROM maps the flash through the
//!     cache and enters the program in place. It loads nothing into RAM, so the program's startup
//!     copies its initialized data out of the flash itself. Each segment goes at its load address
//!     (`p_paddr`) less the window's base.
//!   - On a chip whose row gives a first stage, the image starts with it: an image the ROM loads, which
//!     maps the flash through the MMU as a direct boot does and enters the program. The program follows
//!     at the place the chip's row gives it, in direct boot's shape.
//! - [`Form::RomLoaded`]: the image format the ROM loads into RAM: a header, an extended header,
//!   each segment with its load address and length, the checksum, and an appended SHA-256. Every
//!   segment must run where it is loaded, in the chip's RAM.
//!
//! [`read`](mod@read) goes the other way: it reads an image that is made already, and says which chip it is for
//! and whether the chip's ROM starts it or a bootloader does.
//!
//! The format is the one the "Firmware Image Format" document and the "App Image Format" reference
//! describe for each chip. The chip's facts (its image chip ID, the flash window, its RAM, where
//! direct boot enters, and the code its header gives each flash clock) come from its row of the chip
//! table.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt;

use lamella_elf::{ElfError, LoadSegment};
use lamella_esp_chip::{Boot, EspChip, FirstStage, FlashFrequency, Revisions};

mod first_stage;
pub mod read;

/// The image format's magic, its header's first byte.
const MAGIC: u8 = 0xE9;
/// The value the checksum starts from: the XOR of every segment data byte and this byte.
const CHECKSUM_SEED: u8 = 0xEF;
/// The WP pin field's value for "not set by eFuse": the image's flash pins are the chip's own.
const WP_PIN_DISABLED: u8 = 0xEE;

/// Which image the ROM is to boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// The program runs in place from a board's flash, which the settings describe. The chip's row
    /// says what starts it: the ROM's direct boot, or a first stage, which this form writes ahead of
    /// the program.
    InPlace(FlashSettings),
    /// The ROM loads the program's segments into RAM, reading the flash as `flash` describes it.
    RomLoaded(FlashSettings),
}

/// How the image's header describes the flash the ROM reads it from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlashSettings {
    /// The SPI mode.
    pub mode: SpiMode,
    /// The flash's size.
    pub size: FlashSize,
    /// The flash clock, in MHz. The chip's row gives the header's code for it.
    pub frequency_mhz: u8,
}

/// The header's SPI flash mode (byte 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpiMode {
    /// Quad I/O.
    Qio = 0,
    /// Quad output.
    Qout = 1,
    /// Dual I/O.
    Dio = 2,
    /// Dual output.
    Dout = 3,
}

/// The header's flash size (byte 3, the high four bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashSize {
    /// 1 MB.
    Mb1 = 0,
    /// 2 MB.
    Mb2 = 1,
    /// 4 MB.
    Mb4 = 2,
    /// 8 MB.
    Mb8 = 3,
    /// 16 MB.
    Mb16 = 4,
}

impl FlashSize {
    /// The flash's size, in bytes.
    #[must_use]
    pub const fn bytes(self) -> u32 {
        1 << (20 + self as u32)
    }
}

/// What the ROM boots: the bytes, and where they go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootImage {
    /// The flash offset the bytes are written at: the offset the ROM boots from.
    pub flash_offset: u32,
    /// The image.
    pub bytes: Vec<u8>,
    /// Where the ROM enters the program.
    pub entry: u32,
}

/// Why a program cannot be laid out as the image asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// The chip's row of the chip table does not say how its ROM boots an image.
    NoBoot {
        /// The chip.
        chip: &'static str,
    },
    /// The file is not a linked executable.
    NotAnExecutable(ElfError),
    /// The executable carries no bytes to load.
    Empty,
    /// The executable is built for another machine.
    WrongMachine {
        /// Its `e_machine`.
        found: u16,
        /// The chip's.
        expected: u16,
    },
    /// The chip's row gives no code for the flash clock asked for, so the image's header cannot ask
    /// the ROM for it.
    NoFlashClockCode {
        /// The chip.
        chip: &'static str,
        /// The flash clock asked for, in MHz.
        mhz: u8,
        /// The flash clocks the chip's row gives codes for.
        listed: &'static [FlashFrequency],
    },
    /// A direct-boot program must start where the ROM enters it.
    EntryNotWhereTheRomEnters {
        /// The program's entry.
        entry: u32,
        /// Where the ROM enters.
        expected: u32,
    },
    /// A segment overlaps the two words that select direct boot.
    OverlapsTheBootWords {
        /// The segment's load address.
        address: u32,
    },
    /// A segment that runs in RAM has its load address in RAM too, so the flash holds no copy for
    /// the program's startup to take: direct boot loads nothing into RAM.
    NoCopyInFlash {
        /// The segment's load address.
        address: u32,
    },
    /// A segment's load address is outside the window the cache maps the flash through.
    OutsideTheFlashWindow {
        /// The segment's load address.
        address: u32,
        /// Its length.
        len: u32,
    },
    /// A segment the ROM loads would not run where it is loaded.
    LoadedWhereItDoesNotRun {
        /// Its load address.
        loaded: u32,
        /// The address it runs at.
        runs: u32,
    },
    /// A segment the ROM loads lies outside the chip's RAM.
    OutsideTheRam {
        /// The segment's address.
        address: u32,
        /// Its length.
        len: u32,
    },
    /// A segment the ROM loads does not start on a word.
    Unaligned {
        /// The segment's address.
        address: u32,
    },
    /// More segments than the header's count can name.
    TooManySegments {
        /// How many.
        count: usize,
    },
    /// The program's entry is in none of the segments the ROM loads.
    EntryOutsideTheImage {
        /// The entry.
        entry: u32,
    },
    /// Two segments claim the same bytes.
    SegmentsOverlap {
        /// The first segment's load address.
        first: u32,
        /// The second's.
        second: u32,
    },
    /// The chip's row does not say what starts a program in place: it holds neither a direct boot nor a
    /// first stage.
    NoInPlaceStart {
        /// The chip.
        chip: &'static str,
    },
    /// A program behind a first stage must start where the first stage enters it.
    EntryNotWhereTheFirstStageEnters {
        /// The program's entry.
        entry: u32,
        /// Where the first stage enters it.
        expected: u32,
    },
    /// A segment lies before the program's first instruction, where the flash holds the first stage
    /// and the program's two words.
    BeforeTheProgram {
        /// The segment's load address.
        address: u32,
        /// The program's first instruction.
        start: u32,
    },
    /// The program reaches past the end of the board's flash.
    PastTheFlash {
        /// The flash offset where the program ends.
        end: u32,
        /// The size of the board's flash.
        flash: u32,
    },
    /// The board's flash is larger than the first stage's map of it can be.
    FlashLargerThanTheMap {
        /// The size of the board's flash.
        flash: u32,
        /// How many bytes the MMU's entries can map.
        mapped: u32,
    },
    /// The first stage's image does not fit between the offset the ROM boots from and the program.
    FirstStageDoesNotFit {
        /// The first stage's image, in bytes.
        len: u32,
        /// The bytes the chip's row leaves for it.
        room: u32,
    },
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuildError::NoBoot { chip } => write!(f, "the chip table does not say how the {chip}'s ROM boots an image"),
            BuildError::NotAnExecutable(error) => write!(f, "it is not a linked executable ({error:?})"),
            BuildError::Empty => f.write_str("it carries no bytes to load"),
            BuildError::WrongMachine { found, expected } => {
                write!(f, "it is built for ELF machine {found}, and this chip runs machine {expected}")
            }
            BuildError::NoFlashClockCode { chip, mhz, listed } => {
                write!(f, "the {chip}'s image header has no code for a {mhz} MHz flash clock; its row lists ")?;
                match listed {
                    [] => f.write_str("none"),
                    [only] => write!(f, "{} MHz", only.mhz),
                    [rest @ .., last] => {
                        for (index, frequency) in rest.iter().enumerate() {
                            write!(f, "{}{}", if index == 0 { "" } else { ", " }, frequency.mhz)?;
                        }
                        write!(f, " and {} MHz", last.mhz)
                    }
                }
            }
            BuildError::EntryNotWhereTheRomEnters { entry, expected } => write!(
                f,
                "its entry is {entry:#010x}, and the ROM enters a direct-boot program at {expected:#010x}: link its start there"
            ),
            BuildError::OverlapsTheBootWords { address } => write!(
                f,
                "a segment at {address:#010x} overlaps the two words that select direct boot, the first 8 bytes of the flash"
            ),
            BuildError::NoCopyInFlash { address } => write!(
                f,
                "a segment is loaded at {address:#010x}, in RAM, so the flash holds no copy of it, and direct boot loads nothing into RAM: give it a load address in the flash"
            ),
            BuildError::OutsideTheFlashWindow { address, len } => {
                write!(f, "a segment of {len} bytes at {address:#010x} is outside the window the cache maps the flash through")
            }
            BuildError::LoadedWhereItDoesNotRun { loaded, runs } => write!(
                f,
                "a segment is loaded at {loaded:#010x} and runs at {runs:#010x}, and the ROM puts each segment where it is loaded"
            ),
            BuildError::OutsideTheRam { address, len } => {
                write!(f, "a segment of {len} bytes at {address:#010x} is outside the RAM the ROM loads into")
            }
            BuildError::Unaligned { address } => write!(f, "a segment at {address:#010x} does not start on a word"),
            BuildError::TooManySegments { count } => write!(f, "{count} segments are more than an image header can count"),
            BuildError::EntryOutsideTheImage { entry } => write!(f, "its entry {entry:#010x} is in none of its segments"),
            BuildError::SegmentsOverlap { first, second } => {
                write!(f, "the segments at {first:#010x} and {second:#010x} claim the same bytes")
            }
            BuildError::NoInPlaceStart { chip } => {
                write!(f, "this build cannot yet start a linked program in place from the {chip}'s flash")
            }
            BuildError::EntryNotWhereTheFirstStageEnters { entry, expected } => write!(
                f,
                "its entry is {entry:#010x}, and the first stage enters the program at {expected:#010x}, after its two words: link its start there"
            ),
            BuildError::BeforeTheProgram { address, start } => write!(
                f,
                "a segment at {address:#010x} lies before the program's first instruction at {start:#010x}, where the flash holds the first stage and the program's two words"
            ),
            BuildError::PastTheFlash { end, flash } => {
                write!(f, "the program reaches flash offset {end:#x}, and the board's flash ends at {flash:#x}")
            }
            BuildError::FlashLargerThanTheMap { flash, mapped } => {
                write!(f, "the board's flash is {flash:#x} bytes, and the first stage's map can cover only {mapped:#x}")
            }
            BuildError::FirstStageDoesNotFit { len, room } => write!(
                f,
                "the first stage's image is {len} bytes, and the chip's row leaves {room} bytes for it before the program"
            ),
        }
    }
}

/// Lays `elf` out as the image `chip`'s ROM boots in `form`.
///
/// A form the chip cannot take is refused before the program is read: a chip whose row does not say
/// how its ROM boots an image, a program in place on a chip where nothing would start it, a flash clock
/// the chip's row gives no code for, and a flash larger than the first stage's map of it can be.
///
/// # Errors
/// [`BuildError`]: each says which rule of the form the program breaks.
pub fn build(chip: &EspChip, elf: &[u8], form: Form) -> Result<BootImage, BuildError> {
    let Some(boot) = chip.boot else {
        return Err(BuildError::NoBoot { chip: chip.name });
    };
    let form = match form {
        Form::InPlace(flash) => match (boot.direct_boot, boot.first_stage) {
            (Some(direct), _) => Checked::InPlace(direct, flash),
            (None, Some(stage)) => {
                let code = flash_clock_code(chip, &boot, flash)?;
                let mapped = u64::from(stage.mmu.entries) * u64::from(stage.mmu.page_size);
                if u64::from(flash.size.bytes()) > mapped {
                    let mapped = u32::try_from(mapped).unwrap_or(u32::MAX);
                    return Err(BuildError::FlashLargerThanTheMap { flash: flash.size.bytes(), mapped });
                }
                Checked::BehindTheFirstStage(stage, flash, code)
            }
            (None, None) => return Err(BuildError::NoInPlaceStart { chip: chip.name }),
        },
        Form::RomLoaded(flash) => Checked::RomLoaded(flash, flash_clock_code(chip, &boot, flash)?),
    };
    let header = lamella_elf::executable_header(elf).map_err(BuildError::NotAnExecutable)?;
    if header.machine != boot.elf_machine {
        return Err(BuildError::WrongMachine { found: header.machine, expected: boot.elf_machine });
    }
    match form {
        Checked::InPlace(direct, flash) => {
            let image = direct_boot(&boot, direct, elf, header.entry)?;
            let end = boot.flash_offset.saturating_add(u32::try_from(image.bytes.len()).unwrap_or(u32::MAX));
            if end > flash.size.bytes() {
                return Err(BuildError::PastTheFlash { end, flash: flash.size.bytes() });
            }
            Ok(image)
        }
        Checked::BehindTheFirstStage(stage, flash, code) => {
            behind_the_first_stage(&boot, stage, elf, header.entry, Header { revisions: chip.revisions, flash, frequency_code: code })
        }
        Checked::RomLoaded(flash, frequency_code) => {
            rom_loaded(&boot, elf, header.entry, Header { revisions: chip.revisions, flash, frequency_code })
        }
    }
}

/// A form the chip can take, with what the chip's row gives it.
enum Checked {
    /// A program in place, which the chip's ROM starts by its direct boot, on a board's flash.
    InPlace(lamella_esp_chip::DirectBoot, FlashSettings),
    /// A program in place behind the first stage, on a board's flash, with the code the first
    /// stage's header gives the flash clock.
    BehindTheFirstStage(FirstStage, FlashSettings, u8),
    /// An image the ROM loads, with the header's code for the flash clock asked for.
    RomLoaded(FlashSettings, u8),
}

/// What the header of an image the ROM loads says, beside where its segments go.
#[derive(Clone, Copy)]
struct Header {
    /// The chip revisions the image runs on: the ones the chip's row describes.
    revisions: Revisions,
    /// How the ROM is to read the flash.
    flash: FlashSettings,
    /// The chip's code for the flash clock that `flash` asks for.
    frequency_code: u8,
}

/// The code an image's header gives the flash clock `flash` asks for, from the chip's row.
fn flash_clock_code(chip: &EspChip, boot: &Boot, flash: FlashSettings) -> Result<u8, BuildError> {
    match boot.flash_frequencies.iter().find(|frequency| frequency.mhz == flash.frequency_mhz) {
        Some(frequency) => Ok(frequency.code),
        None => Err(BuildError::NoFlashClockCode { chip: chip.name, mhz: flash.frequency_mhz, listed: boot.flash_frequencies }),
    }
}

/// The program's segments that carry bytes, refusing a program with none.
fn loads(elf: &[u8]) -> Result<Vec<LoadSegment<'_>>, BuildError> {
    let segments = lamella_elf::load_segments(elf).map_err(BuildError::NotAnExecutable)?;
    if segments.is_empty() {
        return Err(BuildError::Empty);
    }
    Ok(segments)
}

/// Refuses two of `spans`, each an address and a length, that claim the same bytes.
fn refuse_overlaps(spans: &[(u32, u32)]) -> Result<(), BuildError> {
    let mut sorted: Vec<(u32, u32)> = spans.to_vec();
    sorted.sort_unstable();
    for pair in sorted.windows(2) {
        let ((first, len), (second, _)) = (pair[0], pair[1]);
        if u64::from(first) + u64::from(len) > u64::from(second) {
            return Err(BuildError::SegmentsOverlap { first, second });
        }
    }
    Ok(())
}

/// Whether `entry` is inside one of `spans`.
fn holds_entry(spans: &[(u32, u32)], entry: u32) -> bool {
    spans.iter().any(|(address, len)| entry >= *address && u64::from(entry) < u64::from(*address) + u64::from(*len))
}

/// A segment's length as the image's 32-bit fields carry it.
fn length(segment: &LoadSegment<'_>) -> Result<u32, BuildError> {
    u32::try_from(segment.bytes.len()).map_err(|_| BuildError::OutsideTheFlashWindow { address: segment.address, len: u32::MAX })
}

fn direct_boot(boot: &Boot, direct: lamella_esp_chip::DirectBoot, elf: &[u8], entry: u32) -> Result<BootImage, BuildError> {
    if entry != direct.entry {
        return Err(BuildError::EntryNotWhereTheRomEnters { entry, expected: direct.entry });
    }
    let segments = loads(elf)?;
    let window = boot.flash_window;
    let mut spans = Vec::with_capacity(segments.len());
    for segment in &segments {
        let len = length(segment)?;
        if boot.sram.holds(segment.address, len) {
            return Err(BuildError::NoCopyInFlash { address: segment.address });
        }
        if !window.holds(segment.address, len) {
            return Err(BuildError::OutsideTheFlashWindow { address: segment.address, len });
        }
        if segment.address < window.base + 8 {
            return Err(BuildError::OverlapsTheBootWords { address: segment.address });
        }
        spans.push((segment.address, len));
    }
    refuse_overlaps(&spans)?;
    if !holds_entry(&spans, entry) {
        return Err(BuildError::EntryOutsideTheImage { entry });
    }
    let end = spans.iter().map(|(address, len)| address - window.base + len).max().unwrap_or(8);
    let mut bytes = alloc::vec![0xFF; end as usize];
    bytes[..4].copy_from_slice(&direct.magic.to_le_bytes());
    bytes[4..8].copy_from_slice(&direct.magic.to_le_bytes());
    for segment in &segments {
        let at = (segment.address - window.base) as usize;
        bytes[at..at + segment.bytes.len()].copy_from_slice(segment.bytes);
    }
    Ok(BootImage { flash_offset: boot.flash_offset, bytes, entry })
}

/// The program behind the first stage, as one image from the offset the ROM boots from: the first
/// stage as an image the ROM loads, FFh up to the program's place in the flash, the direct-boot word
/// twice, and then each of the program's segments at its own place in the flash.
fn behind_the_first_stage(
    boot: &Boot,
    stage: FirstStage,
    elf: &[u8],
    entry: u32,
    header: Header,
) -> Result<BootImage, BuildError> {
    let window = boot.flash_window;
    let start = window.base + stage.program_offset + 8;
    if entry != start {
        return Err(BuildError::EntryNotWhereTheFirstStageEnters { entry, expected: start });
    }
    let segments = loads(elf)?;
    let mut spans = Vec::with_capacity(segments.len());
    for segment in &segments {
        let len = length(segment)?;
        if boot.sram.holds(segment.address, len) {
            return Err(BuildError::NoCopyInFlash { address: segment.address });
        }
        if !window.holds(segment.address, len) {
            return Err(BuildError::OutsideTheFlashWindow { address: segment.address, len });
        }
        if segment.address < start {
            return Err(BuildError::BeforeTheProgram { address: segment.address, start });
        }
        spans.push((segment.address, len));
    }
    refuse_overlaps(&spans)?;
    if !holds_entry(&spans, entry) {
        return Err(BuildError::EntryOutsideTheImage { entry });
    }
    let end = spans.iter().map(|(address, len)| address - window.base + len).max().unwrap_or(0);
    let flash_bytes = header.flash.size.bytes();
    if end > flash_bytes {
        return Err(BuildError::PastTheFlash { end, flash: flash_bytes });
    }
    let code = first_stage::code(boot, &stage, flash_bytes);
    let first = rom_loaded_segments(boot, &[(stage.load_address, &code)], stage.load_address, header)?;
    let room = stage.program_offset.saturating_sub(boot.flash_offset);
    let len = u32::try_from(first.len()).unwrap_or(u32::MAX);
    if len > room {
        return Err(BuildError::FirstStageDoesNotFit { len, room });
    }
    let mut bytes = alloc::vec![0xFF; (end - boot.flash_offset) as usize];
    bytes[..first.len()].copy_from_slice(&first);
    let words = room as usize;
    bytes[words..words + 4].copy_from_slice(&stage.magic.to_le_bytes());
    bytes[words + 4..words + 8].copy_from_slice(&stage.magic.to_le_bytes());
    for segment in &segments {
        let at = (segment.address - window.base - boot.flash_offset) as usize;
        bytes[at..at + segment.bytes.len()].copy_from_slice(segment.bytes);
    }
    Ok(BootImage { flash_offset: boot.flash_offset, bytes, entry })
}

fn rom_loaded(boot: &Boot, elf: &[u8], entry: u32, header: Header) -> Result<BootImage, BuildError> {
    let segments = loads(elf)?;
    let mut parts = Vec::with_capacity(segments.len());
    for segment in &segments {
        if segment.address != segment.virtual_address {
            return Err(BuildError::LoadedWhereItDoesNotRun { loaded: segment.address, runs: segment.virtual_address });
        }
        parts.push((segment.address, segment.bytes));
    }
    let bytes = rom_loaded_segments(boot, &parts, entry, header)?;
    Ok(BootImage { flash_offset: boot.flash_offset, bytes, entry })
}

/// The image the ROM loads, for `segments`, each its address and the bytes that load there: every
/// segment must lie in the RAM the ROM leaves an image, start on a word, and run where it is loaded.
fn rom_loaded_segments(
    boot: &Boot,
    segments: &[(u32, &[u8])],
    entry: u32,
    header: Header,
) -> Result<Vec<u8>, BuildError> {
    let mut spans = Vec::with_capacity(segments.len());
    for (address, data) in segments {
        let len = u32::try_from(data.len()).unwrap_or(u32::MAX).next_multiple_of(4);
        if !boot.image_ram.holds(*address, len) {
            return Err(BuildError::OutsideTheRam { address: *address, len });
        }
        if address % 4 != 0 {
            return Err(BuildError::Unaligned { address: *address });
        }
        spans.push((*address, len));
    }
    let count = u8::try_from(segments.len()).map_err(|_| BuildError::TooManySegments { count: segments.len() })?;
    refuse_overlaps(&spans)?;
    if !holds_entry(&spans, entry) {
        return Err(BuildError::EntryOutsideTheImage { entry });
    }

    let Header { revisions, flash, frequency_code } = header;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&[MAGIC, count, flash.mode as u8, ((flash.size as u8) << 4) | frequency_code]);
    bytes.extend_from_slice(&entry.to_le_bytes());
    bytes.extend_from_slice(&[WP_PIN_DISABLED, 0, 0, 0]);
    bytes.extend_from_slice(&boot.chip_id.to_le_bytes());
    bytes.push(0);
    bytes.extend_from_slice(&revisions.first.to_le_bytes());
    bytes.extend_from_slice(&revisions.last.to_le_bytes());
    bytes.extend_from_slice(&[0, 0, 0, 0, 1]);
    let mut checksum = CHECKSUM_SEED;
    for ((address, data), (_, len)) in segments.iter().zip(&spans) {
        bytes.extend_from_slice(&address.to_le_bytes());
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(data);
        bytes.resize(bytes.len() + (*len as usize - data.len()), 0);
        checksum = data.iter().fold(checksum, |sum, byte| sum ^ byte);
    }
    while bytes.len() % 16 != 15 {
        bytes.push(0);
    }
    bytes.push(checksum);
    let digest = lamella_pe::sha256::sha256(&bytes);
    bytes.extend_from_slice(&digest);
    Ok(bytes)
}

#[cfg(test)]
mod tests;
