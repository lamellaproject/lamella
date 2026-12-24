//! The deploy store of the ESP32-C6 firmwares: the part of the board's flash that keeps a deployed
//! program, so that the program runs again after the board is reset or powered off and on.
//!
//! The firmware runs in place from the flash, through the cache, so code that runs from the flash
//! cannot write it: while the flash pins are switched to GPIO, or while the flash is busy with an
//! erase or a program, a fetch from the flash would read garbage. The store's block, which `build.rs`
//! encodes from `store/routines.rs`, does each erase or program from RAM, puts the pins back and
//! invalidates the cache over the whole flash window. This module decides what to erase and what to
//! program, stages the page records the block programs, runs the block through a [`Chip`], and
//! checks what the flash then reads.
//!
//! A firmware binary includes this file with `#[path]` and gives the store a [`Chip`] that runs the
//! block from its RAM. The store's tests give it the flash route's model of an ESP32-C6 instead.

extern crate alloc;

use alloc::vec::Vec;

/// The flash's program page, in bytes.
pub const PAGE: usize = 256;
/// The flash's erase sector, in bytes.
pub const SECTOR: usize = 4096;
/// The flash's Page Program command, the first byte of each page record the block programs.
pub const PAGE_PROGRAM: u8 = 0x02;
/// The bytes of one page record: the Page Program command, the page's address in three bytes, most
/// significant first, and then the page.
pub const RECORD: usize = 4 + PAGE;
/// The block's operation that erases whole sectors.
pub const ERASE: u32 = 0;
/// The block's operation that programs staged page records.
pub const PROGRAM: u32 = 1;
/// What the block returns in its low byte when it carried out the operation.
pub const DONE: u32 = 0;
/// The words of RAM the block keeps the flash pins' registers in while it runs, and leaves its counts
/// of the cache controller's control reads in.
pub const SCRATCH_WORDS: usize = 26;
/// The most pages one run of the block programs: one sector's, so that a chunk of any size is staged
/// one sector's records at a time.
const PAGES_PER_RUN: usize = SECTOR / PAGE;

/// What the store needs from the chip whose flash it writes.
pub trait Chip {
    /// Runs the store's block from RAM: `operation` over the `len` bytes of the flash from flash
    /// offset `offset`, with the page `records` to program (none for an erase). Returns what the
    /// block returns, which holds [`DONE`] in its low byte when the operation was carried out.
    fn run(&mut self, operation: u32, offset: u32, len: u32, records: &[u32]) -> u32;

    /// The store's window as the chip reads it now, through the cache.
    fn window(&self) -> &[u8];
}

/// The deploy store: the window of the flash that starts `base` bytes into the flash, written
/// through its chip.
pub struct Store<C> {
    /// The chip that runs the block and reads the window.
    pub chip: C,
    /// Where the window starts in the flash: a whole number of sectors from the flash's start.
    base: u32,
}

impl<C: Chip> Store<C> {
    /// The store over `chip`, with its window starting `base` bytes into the flash.
    pub fn new(chip: C, base: u32) -> Self {
        Self { chip, base }
    }

    /// The window's length in bytes.
    pub fn window_len(&self) -> usize {
        self.chip.window().len()
    }

    /// Erases `len` bytes of the window from `offset`, both whole sectors. Returns whether they then
    /// read erased. A range that is not whole sectors, or that leaves the window, erases nothing and
    /// returns `false`.
    pub fn erase_range(&mut self, offset: usize, len: usize) -> bool {
        let Some(end) = offset.checked_add(len).filter(|&end| end <= self.window_len()) else {
            return false;
        };
        if !offset.is_multiple_of(SECTOR) || !len.is_multiple_of(SECTOR) {
            return false;
        }
        if len == 0 {
            return true;
        }
        self.run(ERASE, offset, len, &[]) && reads_erased(&self.chip.window()[offset..end])
    }

    /// Writes `chunk` at `offset` in the window: one chunk of an image of `total` bytes, which a host
    /// sends in order from offset 0. Returns whether the window then reads the chunk back.
    ///
    /// The sectors that start inside the chunk are erased first, unless they already read erased. A
    /// sector that the chunk starts partway into belongs to the chunk before it, which erased it. A
    /// chunk that does not start on a page, or that reaches past its image or the window, writes
    /// nothing and returns `false`.
    pub fn program_chunk(&mut self, offset: usize, chunk: &[u8], total: usize) -> bool {
        let Some(end) = offset.checked_add(chunk.len()) else {
            return false;
        };
        if total > self.window_len() || end > total || !offset.is_multiple_of(PAGE) {
            return false;
        }
        let erase_from = offset.next_multiple_of(SECTOR);
        let erase_to = end.next_multiple_of(SECTOR).min(self.window_len());
        if erase_to > erase_from
            && !reads_erased(&self.chip.window()[erase_from..erase_to])
            && !self.erase_range(erase_from, erase_to - erase_from)
        {
            return false;
        }
        for (index, piece) in chunk.chunks(PAGES_PER_RUN * PAGE).enumerate() {
            let at = offset + index * PAGES_PER_RUN * PAGE;
            let records = stage(self.base + at as u32, piece);
            if !self.run(PROGRAM, at, piece.len().next_multiple_of(PAGE), &records) {
                return false;
            }
        }
        self.chip.window()[offset..end] == *chunk
    }

    /// Writes `image` from the window's start, erasing each sector it covers unless the sector already
    /// reads erased. Returns whether the window then reads the image back. An empty image, or one
    /// larger than the window, writes nothing and returns `false`.
    pub fn program(&mut self, image: &[u8]) -> bool {
        if image.is_empty() || image.len() > self.window_len() {
            return false;
        }
        image.chunks(SECTOR).enumerate().all(|(index, piece)| self.program_chunk(index * SECTOR, piece, image.len()))
    }

    /// Erases the window's first sector, which holds the start of any stored program, so that the
    /// next boot finds no program there.
    pub fn erase(&mut self) {
        let _ = self.erase_range(0, SECTOR);
    }

    /// Runs the block over the `len` bytes of the window from `offset`. Returns whether it carried out
    /// the operation.
    fn run(&mut self, operation: u32, offset: usize, len: usize, records: &[u32]) -> bool {
        self.chip.run(operation, self.base + offset as u32, len as u32, records) & 0xFF == DONE
    }
}

/// The page records for `data`, to be programmed from flash offset `offset`, which starts a page: one
/// record for each page `data` touches, as little-endian words for RAM. The last record is padded
/// with FFh, which leaves those bits erased.
pub fn stage(offset: u32, data: &[u8]) -> Vec<u32> {
    let mut words = Vec::with_capacity(data.len().div_ceil(PAGE) * RECORD / 4);
    for (index, page) in data.chunks(PAGE).enumerate() {
        let at = offset as usize + index * PAGE;
        words.push(u32::from_le_bytes([PAGE_PROGRAM, (at >> 16) as u8, (at >> 8) as u8, at as u8]));
        for word in 0..PAGE / 4 {
            let byte = |n: usize| page.get(4 * word + n).copied().unwrap_or(0xFF);
            words.push(u32::from_le_bytes([byte(0), byte(1), byte(2), byte(3)]));
        }
    }
    words
}

/// Whether every byte reads erased (FFh).
fn reads_erased(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte == 0xFF)
}
