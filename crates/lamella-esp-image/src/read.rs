//! An image that a toolchain has made already, read by its own header: the chip it is for, where each of
//! its segments goes, and what starts it.
//!
//! An image is started in one of two ways. The chip's ROM copies each segment into the chip's own RAM and enters
//! the image. A bootloader does more: it maps segments in the flash window, the addresses through which the cache
//! reads the flash, or copies them into external RAM that it has set up. So an image with a segment anywhere but
//! in the RAM that the ROM loads into is a program for a bootloader, such as an application that ESP-IDF builds,
//! and the ROM cannot start it.

use alloc::vec::Vec;
use core::fmt;

use lamella_esp_chip::{chip_by_number, Boot, EspChip, Revisions};

use crate::{CHECKSUM_SEED, MAGIC};

/// The length of the header and the extended header, after which the first segment begins.
const HEADERS: usize = 24;
/// The length of the SHA-256 that an image may carry after its checksum.
const DIGEST: usize = 32;
/// The most segments that an image may have (the "App Image Format" reference, `ESP_IMAGE_MAX_SEGMENTS`).
const MOST_SEGMENTS: u8 = 16;

/// An image in the format that an Espressif chip's ROM and its bootloaders read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    /// The number of the chip that the image is for.
    pub chip_id: u16,
    /// The revisions of the chip that its header says it runs on, as the header gives them.
    pub revisions: Revisions,
    /// Where the image is entered.
    pub entry: u32,
    /// Its segments, in the order the file holds them.
    pub segments: Vec<Segment>,
    /// How many bytes the image takes, to the end of its checksum and of the SHA-256 after it. A file may
    /// hold more behind it.
    pub len: usize,
}

/// One segment of an [`Image`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    /// The address it is loaded or mapped at.
    pub address: u32,
    /// Where its bytes begin in the image.
    pub offset: usize,
    /// How many bytes it has.
    pub len: u32,
}

/// What starts an image on its chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Starter {
    /// The chip's ROM, from the flash offset that it boots an image from.
    Rom,
    /// A bootloader, because a part of the image runs outside the RAM that the ROM loads an image into.
    Bootloader,
}

/// Why bytes are not an image that can be started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// They do not begin with an image's header.
    NoHeader,
    /// Their header counts no segment, or more than an image may have.
    SegmentCount {
        /// How many it counts.
        count: u8,
    },
    /// They end before the image does.
    CutShort {
        /// How many bytes the image takes.
        needs: usize,
        /// How many there are.
        has: usize,
    },
    /// The checksum over the segments is another than the image states.
    Checksum {
        /// The one it states.
        stated: u8,
        /// The one its bytes give.
        found: u8,
    },
    /// The SHA-256 of the image is another than the one it carries.
    Digest,
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::NoHeader => write!(f, "it does not begin with an image's header, whose first byte is {MAGIC:#04X}"),
            ReadError::SegmentCount { count } => {
                write!(f, "its header counts {count} segments, and an image has 1 to {MOST_SEGMENTS}")
            }
            ReadError::CutShort { needs, has } => write!(f, "the image in it takes {needs} bytes, and it holds {has}: it is cut short"),
            ReadError::Checksum { stated, found } => write!(
                f,
                "the image in it states the checksum {stated:#04X} and its segments give {found:#04X}: it is damaged"
            ),
            ReadError::Digest => f.write_str("the image in it carries a SHA-256 that is not the one of its bytes: it is damaged"),
        }
    }
}

/// The four bytes of `bytes` from `at` as a little-endian word.
fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// The two bytes of `bytes` from `at` as a little-endian number.
fn half(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

/// The image that `bytes` begin with: its header, its segments, and its checksum and SHA-256, which must be
/// those of its bytes.
///
/// # Errors
/// [`ReadError`]: each says why the bytes are no image that can be started.
pub fn read(bytes: &[u8]) -> Result<Image, ReadError> {
    if bytes.first() != Some(&MAGIC) {
        return Err(ReadError::NoHeader);
    }
    let has = bytes.len();
    let short = |needs: usize| ReadError::CutShort { needs, has };
    if has < HEADERS {
        return Err(short(HEADERS));
    }
    let count = bytes[1];
    if count == 0 || count > MOST_SEGMENTS {
        return Err(ReadError::SegmentCount { count });
    }
    let mut segments = Vec::with_capacity(usize::from(count));
    let mut at = HEADERS;
    let mut checksum = CHECKSUM_SEED;
    for _ in 0..count {
        let (Some(address), Some(len)) = (word(bytes, at), word(bytes, at + 4)) else {
            return Err(short(at + 8));
        };
        let offset = at + 8;
        let end = offset.saturating_add(len as usize);
        let data = bytes.get(offset..end).ok_or(short(end))?;
        checksum = data.iter().fold(checksum, |sum, byte| sum ^ byte);
        segments.push(Segment { address, offset, len });
        at = end;
    }
    let summed = (at + 1).next_multiple_of(16);
    let hashed = bytes[23] != 0;
    let len = summed + if hashed { DIGEST } else { 0 };
    if has < len {
        return Err(short(len));
    }
    let stated = bytes[summed - 1];
    if stated != checksum {
        return Err(ReadError::Checksum { stated, found: checksum });
    }
    if hashed && lamella_pe::sha256::sha256(&bytes[..summed]) != bytes[summed..len] {
        return Err(ReadError::Digest);
    }
    let field = |at| half(bytes, at).unwrap_or_default();
    Ok(Image {
        chip_id: field(12),
        revisions: Revisions { first: field(15), last: field(17) },
        entry: word(bytes, 4).unwrap_or_default(),
        segments,
        len,
    })
}

impl Image {
    /// What starts the image on a chip that boots as `boot` says: the chip's ROM only where every segment lies whole in
    /// the RAM that the ROM loads into.
    ///
    /// **An image that the ROM starts takes the place of a board's bootloader.** So whatever is not surely one of those
    /// is a bootloader's program.
    #[must_use]
    pub fn started_by(&self, boot: &Boot) -> Starter {
        let loads = |segment: &Segment| boot.sram.holds(segment.address, segment.len);
        if self.segments.iter().all(loads) { Starter::Rom } else { Starter::Bootloader }
    }

    /// Whether the image runs on its chip's revision vM.X, given as (M, X), by the lowest and the highest revision
    /// that its header gives. A bootloader holds a program to both. The highest is not held against an image that
    /// the ROM starts, and it is no limit where the header leaves it 0 or at 65535.
    #[must_use]
    pub fn runs_on(&self, (major, minor): (u8, u8), starter: Starter) -> bool {
        let revision = u16::from(major) * 100 + u16::from(minor);
        let capped = starter == Starter::Bootloader && !matches!(self.revisions.last, 0 | u16::MAX);
        revision >= self.revisions.first && !(capped && revision > self.revisions.last)
    }
}

/// Why nothing on `chip` starts what a file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotStartable {
    /// The chip's row of the chip table does not say how its ROM boots an image.
    NoBoot {
        /// The chip.
        chip: &'static str,
    },
    /// The file holds no whole image.
    NoImage {
        /// The chip.
        chip: &'static str,
        /// Why not.
        why: ReadError,
        /// Whether the chip's ROM also starts a program behind the two words that select a direct boot.
        direct_boot: bool,
    },
    /// The image is for another chip.
    AnotherChip {
        /// The chip.
        chip: &'static str,
        /// The number that the image gives.
        number: u16,
    },
}

impl fmt::Display for NotStartable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NotStartable::NoBoot { chip } => write!(f, "the chip table does not say how the {chip}'s ROM boots an image"),
            NotStartable::NoImage { chip, why, direct_boot } => {
                write!(f, "it holds no image that starts on the {chip}: {why}")?;
                if *direct_boot {
                    f.write_str(". Nor does it begin with the two words that select the ROM's direct boot")?;
                }
                Ok(())
            }
            NotStartable::AnotherChip { chip, number } => {
                write!(f, "the image in it is for ")?;
                match chip_by_number(*number) {
                    Some(other) => write!(f, "the {}", other.name)?,
                    None => write!(f, "another chip, whose number is {number}")?,
                }
                write!(f, ", and this board's chip is the {chip}")
            }
        }
    }
}

/// What starts what `bytes` hold on `chip`: its ROM, for an image that the ROM loads, with whatever follows it,
/// and, on a chip whose ROM has one, for a program of its direct boot; or a bootloader. An image comes with the
/// answer where the bytes begin with one, which a program for a direct boot does not.
///
/// # Errors
/// [`NotStartable`]: bytes that are no whole image, and an image for another chip.
pub fn starter(chip: &EspChip, bytes: &[u8]) -> Result<(Starter, Option<Image>), NotStartable> {
    let Some(boot) = chip.boot else {
        return Err(NotStartable::NoBoot { chip: chip.name });
    };
    if let Some(direct) = boot.direct_boot
        && word(bytes, 0) == Some(direct.magic)
        && word(bytes, 4) == Some(direct.magic)
    {
        return Ok((Starter::Rom, None));
    }
    let image = read(bytes).map_err(|why| NotStartable::NoImage { chip: chip.name, why, direct_boot: boot.direct_boot.is_some() })?;
    if image.chip_id != boot.chip_id {
        return Err(NotStartable::AnotherChip { chip: chip.name, number: image.chip_id });
    }
    Ok((image.started_by(&boot), Some(image)))
}

#[cfg(test)]
mod tests;
