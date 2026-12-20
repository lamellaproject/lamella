//! STMicroelectronics STM32 flash programming over a Lamella debug probe.

//! The H7 lives in its own module rather than beside the others, because its controller shares
//! almost nothing with them -- a 32-byte write granule, a queue flag that is not `BSY`, and two
//! banks with two register sets. Keeping it here would have invited exactly the constant-swapping
//! that makes a flash algorithm subtly wrong.
//! The C0 is likewise its own module, and for a reason that reads as a coincidence until it
//! bites: it shares the F0's 2 KB page and NOT its programming granule (64-bit double words against
//! the F0's 16 bits). Two families that agree on the easy fact and differ on the hard one are
//! exactly the pair worth keeping apart.
mod c0;
pub use c0::{
    STM32C0_DBGMCU_IDCODE, STM32C0_DOUBLE_WORD, STM32C0_ERASED_VALUE, STM32C0_FLASH_BASE,
    STM32C0_FLASH_SIZE_REG, STM32C0_PAGE, STM32C0_PARTS, Stm32C0Device, Stm32C0Flash,
    stm32c0_dev_id,
};

/// The U5 gets its own module again: 8 KB pages, a 128-bit quad-word granule, two banks selected
/// by a `BKER` bit, and TrustZone-aliased registers. Four families in this crate now have four
/// different programming granules -- 16, 64, 128 and 256 bits -- which is the fact most likely to be
/// copied from a neighbour and the one that only fails on silicon.
mod u5;
pub use u5::{
    STM32U5_DBGMCU_IDCODE, STM32U5_FLASH_BASE, STM32U5_FLASH_SIZE_REG, STM32U5_PAGE, STM32U5_MAX_PAGES_PER_BANK, STM32U5_PARTS, STM32U5_QUAD_WORD, Stm32U5Flash,
};

mod h7;
pub use h7::{
    STM32H7_BANK2_BASE, STM32H7_DBGMCU_IDC, STM32H7_FLASH_BASE, STM32H7_FLASH_WORD, STM32H7_PARTS,
    STM32H7_SECTOR, Stm32H7Flash,
};

/// The L4 gets its own module DESPITE sharing the C0's register block, which is the argument for
/// the split rather than against it: same base, same offsets, same keys, same `PG`/`PER`/`STRT`
/// bits, same 2 KB page and 8-byte granule -- and two banks whose page numbers RESTART, an eight-bit
/// `PNB` where the C0 has seven, no `CFGBSY`, and two error flags the C0 does not report. A driver
/// that shared the code would share the parts that match and be wrong about the parts that decide
/// which 2 KB gets erased.
mod l4;
pub use l4::{
    STM32L4_BANK, STM32L4_DBGMCU_IDCODE, STM32L4_DOUBLE_WORD, STM32L4_ERASED_WORD,
    STM32L4_FLASH_BASE, STM32L4_FLASH_SIZE_REG, STM32L4_PAGE, STM32L4_PARTS, Stm32L4Flash,
};

/// The quad-SPI NOR flash an F7 board fits outside the chip. Its own module because it is not a
/// flash controller of the chip's at all: the chip's QUADSPI block is the bus, and the flash part
/// on the other end is a board's choice, recognized by its identity.
pub mod qspi;

use lamella_probe_core::{CallFrame, ProbeError, TargetAccess};

/// **Where each ST family keeps the flash size the FACTORY programmed into it.**
///
/// A host tool cannot see how much flash the part in front of it has. It can be told on the command
/// line, and then it is being told what somebody believes rather than what is true -- which is how
/// an image gets erased and programmed past the end of an array, one page at a time, reporting
/// success on every page that happened to exist. **The part knows, and every one of these families
/// has a register that says so**, factory-programmed and read-only.
///
/// Each address is read out of that family's own reference manual rather than inferred from a
/// neighbour, because they share no pattern at all:
///
/// | family | register | manual |
/// |---|---|---|
/// | STM32F0 | `0x1FFF_F7CC` | RM0091 33.2, "Flash memory size data register" |
/// | STM32F4 | `0x1FFF_7A22` | RM0090 39.2, "Flash size" |
/// | STM32F7 | `0x1FF0_F442` | RM0385 41.2, "Flash size" |
/// | STM32H7 | `0x1FF1_E880` | RM0399 64.2, "Flash size" |
/// | STM32L0 | `0x1FF8_007C` | RM0377 and RM0367 34.1.1, "Flash size register" |
/// | STM32U5 | `0x0BFA_07A0` | RM0456 76.2, "Flash size data register" |
/// | STM32C0 | `0x1FFF_75A0` | RM0490 31.2, "Flash memory size data register (FSIZER)" |
///
/// **Note how little the addresses have in common**: six families, six unrelated addresses, and the
/// STM32C0's is nowhere near the STM32F0's despite both being Cortex-M0-class parts with 2 KB
/// pages. There is no pattern here to infer a seventh from.
pub const STM32F0_FLASH_SIZE_REG: u32 = 0x1FFF_F7CC;
/// See [`STM32F0_FLASH_SIZE_REG`].
pub const STM32F4_FLASH_SIZE_REG: u32 = 0x1FFF_7A22;
/// See [`STM32F0_FLASH_SIZE_REG`].
pub const STM32F7_FLASH_SIZE_REG: u32 = 0x1FF0_F442;
/// See [`STM32F0_FLASH_SIZE_REG`].
pub const STM32H7_FLASH_SIZE_REG: u32 = 0x1FF1_E880;
/// See [`STM32F0_FLASH_SIZE_REG`].
pub const STM32L0_FLASH_SIZE_REG: u32 = 0x1FF8_007C;

/// Reads one of the [`STM32F0_FLASH_SIZE_REG`] family of registers and returns the size in BYTES.
///
/// **The register is sixteen bits and three of these addresses are not word aligned** -- the F4's
/// ends in `0x22` and the F7's in `0x42`. A 32-bit read of an unaligned address is not a way to get
/// the halfword: the MEM-AP either faults it or answers for a different address. So the aligned word
/// containing it is read and the correct half taken, which is also why this is a function rather
/// than six call sites doing their own shift.
///
/// Refuses a reading of zero or `0xffff`. Those are what an unmapped read and a floating bus
/// produce, and both would otherwise decode as a plausible-looking part -- zero flash, or 64 MB.
pub fn stm32_flash_size_bytes<A: TargetAccess>(
    target: &mut A,
    register: u32,
) -> Result<u32, ProbeError> {
    let word = target.read_word(register & !3)?;
    let kb = if register & 2 != 0 { (word >> 16) & 0xffff } else { word & 0xffff };
    if kb == 0 || kb == 0xffff {
        return Err(ProbeError::Device(
            "the flash-size register reads blank -- is this the right part for --part?",
        ));
    }
    Ok(kb * 1024)
}

/// Which of the two questions a flash status-register poll is asking.
///
/// **They are two different questions.** An error bit in an STM32 flash status register is
/// write-1-to-clear, so it outlives the host tool that caused it: a board can be attached already
/// holding a flag from a session that has ended. Whether that flag is an error depends entirely on
/// which question is being asked of it.
///
/// Reporting a latched flag before anything has been commanded names an operation that never ran.
/// It is also self-erasing, because the reporting path clears the flags on its way out -- so the
/// retry succeeds, and **a guard that fails once and then passes protects nothing while costing one
/// confusing failure**. That is the shape that gets blamed on the probe or the cable.
///
/// The distinction is made at the CALL SITE rather than inside the poll, so that reading an erase
/// or program routine shows which question each of its waits is asking.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FlashWait {
    /// Before anything has been commanded: wait for the controller, then DISCARD whatever the
    /// previous session left latched. A stale flag is not this operation's error.
    BeforeOperation,
    /// After an operation has been commanded: wait for it to finish, then report what it latched
    /// as that operation's error.
    AfterOperation,
}

const FLASH_KEYR: u32 = 0x4002_3C04;
const FLASH_SR: u32 = 0x4002_3C0C;
const FLASH_CR: u32 = 0x4002_3C10;
const KEY1: u32 = 0x4567_0123;
const KEY2: u32 = 0xCDEF_89AB;
const SR_BSY: u32 = 1 << 16;
const SR_EOP: u32 = 1 << 0;
/// Every error flag `FLASH_SR` latches for a program or an erase, at the positions all three manuals
/// give them: `OPERR` 1, `WRPERR` 4, `PGAERR` 5, `PGPERR` 6, and bit 7 -- `PGSERR` in RM0090 and
/// `ERSERR` in RM0385 and RM0410, one condition under two names. `RDERR` (bit 8) is not included.
pub(crate) const F4_SR_ERRORS: u32 = (1 << 1) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 7);
const CR_PG: u32 = 1 << 0;
const CR_SER: u32 = 1 << 1;
const CR_SNB_SHIFT: u32 = 3;
/// The largest sector index `FLASH_CR.SNB` can carry on any part this trait drives.
///
/// The field is FOUR bits on an F4/F74x ([6:3]) and FIVE on an F76x ([7:3], RM0410), which needs
/// them for a dual-bank part's 24 sectors. This is the wider of the two, so it bounds the register
/// rather than the part -- see the refusal in `erase_sector` for why a bound belongs here at all.
const SNB_MAX: u32 = 0b1_1111;
/// Words handed to the probe between status polls: 16 KB, the SMALLEST erase unit any supported
/// F4 or F7 has (an F429's first four sectors).
///
/// So one failed chunk is at most one sector's worth of bytes to re-erase on every geometry this
/// crate carries, whichever table the caller is using. It is a recovery bound rather than a
/// hardware one -- see the note in `program_words`.
const F4_WORDS_PER_POLL: usize = 16 * 1024 / 4;
const CR_PSIZE_X32: u32 = 0b10 << 8;
const CR_STRT: u32 = 1 << 16;
const CR_LOCK: u32 = 1 << 31;

/// STM32F4 embedded-flash programming, added to ANY [`TargetAccess`] probe. Halt the core before
/// erasing or writing so it is not fetching from flash during the operation, and program only
/// erased (0xFF) flash.
///
/// **NOT CMSIS-DAP-ONLY, whatever this crate is called.** The impl below is blanket over
/// `TargetAccess`, so an ST-Link gets these methods too -- `lamella_stlink::StLink` implements that
/// trait directly, and `lamella-stlink`'s `stlink-flash` example is the composition with no glue.
pub trait Stm32F4Flash {
    /// Unlocks `FLASH_CR` for erase/program. Idempotent, and checked: the two `FLASH_KEYR` keys are
    /// written only to a register whose `LOCK` bit is set, and a register still locked afterwards is
    /// an error.
    fn unlock_flash(&mut self) -> Result<(), ProbeError>;
    /// Re-locks `FLASH_CR`.
    fn lock_flash(&mut self) -> Result<(), ProbeError>;
    /// Erases flash `sector` (its size is part-dependent: sector 0-3 = 16 KB, 4 = 64 KB, 5+ =
    /// 128 KB on a 1 MB F4). The controller must be unlocked.
    fn erase_sector(&mut self, sector: u32) -> Result<(), ProbeError>;
    /// Programs consecutive 32-bit `words` to flash from `address` (which, with its span, must lie
    /// in already-erased sectors). The controller must be unlocked.
    fn program_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError>;
}

impl<A: TargetAccess> Stm32F4Flash for A {
    fn unlock_flash(&mut self) -> Result<(), ProbeError> {
        if self.read_word(FLASH_CR)? & CR_LOCK == 0 {
            return Ok(());
        }
        self.write_word(FLASH_KEYR, KEY1)?;
        self.write_word(FLASH_KEYR, KEY2)?;
        if self.read_word(FLASH_CR)? & CR_LOCK != 0 {
            return Err(ProbeError::Device(
                "STM32F4/F7 flash stayed locked after the key sequence, and FLASH_CR now stays locked until the next reset",
            ));
        }
        Ok(())
    }

    fn lock_flash(&mut self) -> Result<(), ProbeError> {
        let cr = self.read_word(FLASH_CR)?;
        self.write_word(FLASH_CR, cr | CR_LOCK)
    }

    fn erase_sector(&mut self, sector: u32) -> Result<(), ProbeError> {
        if sector > SNB_MAX {
            return Err(ProbeError::Device(
                "STM32 sector index does not fit the FLASH_CR SNB field -- refusing rather than erasing a different sector",
            ));
        }
        f4_wait_idle(self, FlashWait::BeforeOperation)?;
        let base = CR_PSIZE_X32 | CR_SER | (sector << CR_SNB_SHIFT);
        self.write_word(FLASH_CR, base)?;
        self.write_word(FLASH_CR, base | CR_STRT)?;
        let erased = f4_wait_idle(self, FlashWait::AfterOperation);
        let cleared = self.write_word(FLASH_CR, CR_PSIZE_X32);
        erased?;
        cleared
    }

    fn program_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        f4_wait_idle(self, FlashWait::BeforeOperation)?;
        self.write_word(FLASH_CR, CR_PSIZE_X32 | CR_PG)?;

        let mut written = Ok(());
        for (index, chunk) in words.chunks(F4_WORDS_PER_POLL).enumerate() {
            let at = address + (index * F4_WORDS_PER_POLL * 4) as u32;
            written = self.write_words(at, chunk);
            if written.is_ok() {
                written = f4_wait_idle(self, FlashWait::AfterOperation);
            }
            if written.is_err() {
                break;
            }
        }

        let cleared = self.write_word(FLASH_CR, CR_PSIZE_X32);
        written?;
        cleared
    }
}

const F0_FLASH_BASE: u32 = 0x4002_2000;
const F0_KEYR: u32 = F0_FLASH_BASE + 0x04;
const F0_SR: u32 = F0_FLASH_BASE + 0x0c;
const F0_CR: u32 = F0_FLASH_BASE + 0x10;
const F0_AR: u32 = F0_FLASH_BASE + 0x14;
const F0_KEY1: u32 = 0x4567_0123;
const F0_KEY2: u32 = 0xcdef_89ab;
const F0_CR_PER: u32 = 1 << 1;
const F0_CR_STRT: u32 = 1 << 6;
const F0_CR_LOCK: u32 = 1 << 7;
const F0_SR_BSY: u32 = 1 << 0;
const F0_SR_PGERR: u32 = 1 << 2;
const F0_SR_WRPRTERR: u32 = 1 << 4;
const F0_SR_EOP: u32 = 1 << 5;

/// The sector sizes of an STM32F4 with 1 MB of flash, in order from sector 0: four of 16 KB, one
/// of 64 KB, then seven of 128 KB (RM0090).
///
/// THE TABLE HAS TO DESCRIBE THE WHOLE PART, AND A SHORT ONE IS A LIVE UNDER-ERASE.
/// `sectors_covering` saturates at the end of the table, so an image reaching past the last entry
/// erases the sectors the table knows about, is told those were all of them, and then programs its
/// tail into flash that was never erased. Nothing reports it: the trigger is simply "the firmware
/// grew past what the table covers".
///
/// A 2 MB STM32F42x or F43x (the F429ZI among them) has a SECOND bank of twelve more sectors. This
/// table stays one bank's, and [`STM32F42X_SECTOR_SIZES_DUAL_BANK`] is the map of both.
pub const STM32F4_SECTOR_SIZES: [usize; 12] = [
    16 * 1024, 16 * 1024, 16 * 1024, 16 * 1024,
    64 * 1024,
    128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024,
];

/// Where an STM32F4 maps its main flash for a probe to write it: sector 0 begins at `0x0800 0000`
/// in RM0090 Tables 5 and 6.
pub const STM32F4_FLASH_BASE: u32 = 0x0800_0000;

/// `DBGMCU_IDCODE` on an STM32F4, which RM0090 38.6.1 places "in the external PPB memory map at
/// address 0xE0042000". An STM32F7 and an STM32L4 answer at the same address, and the `DEV_ID` read
/// there tells the families apart.
pub const STM32F4_DBGMCU_IDCODE: u32 = 0xE004_2000;

/// The `DEV_ID` of the STM32F42x and F43x, `0x419`, with what it names (RM0090 38.6.1).
///
/// RM0090 gives the F405, F407, F415 and F417 the `DEV_ID` `0x413`, and that id is not listed here.
/// Their flash is one bank, and no board in the catalog carries one of those parts.
pub const STM32F4_PARTS: &[(u32, &str)] = &[(
    0x419,
    "an STM32F42x or F43x -- the DEV_ID, which every part in that group answers, not this board",
)];

/// `FLASH_OPTCR` on an STM32F42x or F43x: the register at offset `0x14` in the flash interface,
/// whose registers begin at `0x4002 3C00` (RM0090 3.9.10, and Table 1 for the base).
pub const STM32F4_OPTCR: u32 = 0x4002_3C14;

/// `FLASH_OPTCR.DB1M`, bit 30 (RM0090 3.9.10). When it is set, the flash of a 1 MB STM32F42x or F43x
/// is two banks of 512 KB, and bank 2's sectors are numbered 12 to 19 (RM0090 Table 7).
pub const STM32F4_OPTCR_DB1M: u32 = 1 << 30;

/// The sector sizes of a 2 MB STM32F42x or F43x, in address order from sector 0: two banks of 1 MB,
/// each with four sectors of 16 KB, one of 64 KB and seven of 128 KB. Bank 2 begins at `0x0810 0000`
/// with sector 12 (RM0090 Table 6).
///
/// **A SECTOR's NUMBER IN THIS MAP IS NOT THE VALUE AN ERASE WRITES FOR IT.** RM0090 3.9.8 commands
/// sector 12 with the `SNB` value `0b10000`, so an erase writes [`stm32f42x_sector_field`] of the
/// number.
pub const STM32F42X_SECTOR_SIZES_DUAL_BANK: [usize; 24] = [
    16 * 1024, 16 * 1024, 16 * 1024, 16 * 1024,
    64 * 1024,
    128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024,
    16 * 1024, 16 * 1024, 16 * 1024, 16 * 1024,
    64 * 1024,
    128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024, 128 * 1024,
];

/// The value `FLASH_CR.SNB` takes to erase sector `sector` of an STM32F42x or F43x, or `None` for a
/// sector number that no part of theirs has.
///
/// Bank 1's sectors 0 to 11 are commanded by their own numbers. Bank 2's sectors 12 to 23 are
/// commanded as `0b10000` to `0b11011`, and RM0090 3.9.8 marks the values 12 to 15 "not allowed".
#[must_use]
pub fn stm32f42x_sector_field(sector: u32) -> Option<u32> {
    match sector {
        0..=11 => Some(sector),
        12..=23 => Some(0b1_0000 | (sector - 12)),
        _ => None,
    }
}

/// Which sector map an STM32F42x or F43x is using, from the `DEV_ID` it answers, the flash it
/// reports fitted (`fitted`, in bytes) and its `FLASH_OPTCR` (`optcr`).
///
/// A 2 MB part answers [`STM32F42X_SECTOR_SIZES_DUAL_BANK`]. A part of 1 MB or less answers
/// [`STM32F4_SECTOR_SIZES`], one bank, whose walk is bounded by the flash the part reports. RM0090
/// 3.4 gives two banks only to its 1 MB and 2 MB parts, and a 1 MB part has them only while `DB1M`
/// is set.
///
/// # Errors
/// For a `DEV_ID` that is not the F42x's and F43x's, and for a 1 MB part with `DB1M` set. That part's
/// bank 2 is numbered from 12 (RM0090 Table 7), and the note in RM0090 3.9.10 says that an erase which
/// commands its sector 12 as sector 8 is not performed. So its map is refused rather than walked by
/// the one-bank numbering.
pub fn stm32f4_sector_sizes(dev_id: u32, fitted: u32, optcr: u32) -> Result<&'static [usize], &'static str> {
    const MEGABYTE: u32 = 1024 * 1024;
    match dev_id {
        0x419 if fitted > MEGABYTE => Ok(&STM32F42X_SECTOR_SIZES_DUAL_BANK[..]),
        0x419 if fitted == MEGABYTE && optcr & STM32F4_OPTCR_DB1M != 0 => Err(
            "this STM32F42x/F43x has 1 MB of flash and DB1M set in FLASH_OPTCR, so its flash is two banks whose sectors are numbered 0 to 7 and 12 to 19 -- a map this driver does not carry, so it refuses rather than erase by the one-bank numbering",
        ),
        0x419 => Ok(&STM32F4_SECTOR_SIZES[..]),
        _ => Err("this part answers no DEV_ID of an STM32F42x or F43x, so its sector map is not known"),
    }
}

/// Reads [`STM32F4_DBGMCU_IDCODE`], the flash size and [`STM32F4_OPTCR`] from the part, and answers
/// its sector map. See [`stm32f4_sector_sizes`] for how the answer is chosen.
///
/// # Errors
/// When a register cannot be read, and for the refusals [`stm32f4_sector_sizes`] makes.
pub fn stm32f4_read_sector_sizes<A: TargetAccess>(
    target: &mut A,
) -> Result<&'static [usize], ProbeError> {
    let (dev_id, _) = stm32_dev_id(target, STM32F4_DBGMCU_IDCODE)?;
    let fitted = stm32_flash_size_bytes(target, STM32F4_FLASH_SIZE_REG)?;
    let optcr = target.read_word(STM32F4_OPTCR)?;
    stm32f4_sector_sizes(dev_id, fitted, optcr).map_err(ProbeError::Device)
}

/// The sector sizes of an STM32F74x/F75x with 1 MB of flash, in order from sector 0 (RM0385).
///
/// THE F7 SHARES THE F4'S FLASH CONTROLLER AND NOT ITS GEOMETRY -- the only place the two
/// diverge, and the easiest to miss. Verified against RM0385 rather than assumed: the register
/// block sits at the same base with the same offsets (`ACR/KEYR/OPTKEYR/SR/CR` =
/// `0x00/0x04/0x08/0x0C/0x10`), the same two keys, the same `CR` bit positions (`PG` 0, `SER` 1,
/// `MER` 2, `SNB` [6:3], `PSIZE` [9:8], `STRT` 16, `LOCK` 31) and `SR.BSY` at 16. **So
/// [`Stm32F4Flash`] IS the F7's sequence**, and is reused deliberately rather than copied under a
/// second name. What differs is the geometry: an F4 starts with four 16 KB sectors and tails in
/// 128 KB; an F7 starts with four of 32 KB and tails in 256 KB.
///
/// Getting this wrong in the SMALL direction is the dangerous one -- too few sectors erased
/// leaves part of an image programmed into flash that was never erased, which corrupts or fails
/// per word rather than failing up front.
pub const STM32F7_SECTOR_SIZES: [usize; 8] = [
    32 * 1024, 32 * 1024, 32 * 1024, 32 * 1024, 128 * 1024, 256 * 1024, 256 * 1024, 256 * 1024,
];

/// The sector sizes of an STM32F76x/F77x with 2 MB of flash **in single-bank mode**, in order from
/// sector 0: four of 32 KB, one of 128 KB, then seven of 256 KB (RM0410).
///
/// THE GEOMETRY OF THIS PART IS NOT FIXED BY ITS PART NUMBER -- IT IS SET BY AN OPTION BIT, AND
/// THAT IS THE WHOLE FINDING. `FLASH_OPTCR.nDBANK` (bit 29) selects between this layout and a
/// DUAL-bank one of two 1 MB banks, each 4x16 KB + 1x64 KB + 7x128 KB. Same silicon, same order
/// code, two different sector maps. **A table chosen from the part number would be right or wrong
/// depending on a bit nobody looked at**, which is the same shape as a chip id being unable to tell
/// a populated board from a bare one.
///
/// A caller can tell which layout it is holding without guessing: `nDBANK` SET in `FLASH_OPTCR`
/// (`0xffffaafd` on a part in single-bank mode) selects this table, and the flash-size register at
/// `0x1ff0f442` gives the total in KB -- `0x0800` is 2048 KB, which this table's entries sum to.
///
/// The DUAL-bank layout is deliberately NOT added here yet. It needs its own sector NUMBERING
/// (RM0410 says dual-bank numbering differs from single-bank), and a table without the bit that
/// selects it would be an invitation to pick the wrong one.
pub const STM32F76X_SECTOR_SIZES_SINGLE_BANK: [usize; 12] = [
    32 * 1024, 32 * 1024, 32 * 1024, 32 * 1024,
    128 * 1024,
    256 * 1024, 256 * 1024, 256 * 1024, 256 * 1024, 256 * 1024, 256 * 1024, 256 * 1024,
];

/// `FLASH_OPTCR`, whose bit 29 (`nDBANK`) decides which of the two F76x geometries applies.
pub const STM32F7_OPTCR: u32 = 0x4002_3C14;
/// `FLASH_OPTCR.nDBANK`: SET means single bank, CLEAR means dual.
pub const STM32F7_OPTCR_NDBANK: u32 = 1 << 29;

/// Where an STM32F7 maps its main flash for a probe to write it: sector 0 begins at `0x0800 0000` on
/// the AXIM interface in both RM0385 Table 3 and RM0410 Table 3.
///
/// The same array also appears at `0x0020 0000` through ITCM. That is an execution alias, not the
/// address an image is written from.
pub const STM32F7_FLASH_BASE: u32 = 0x0800_0000;

/// `DBGMCU_IDCODE` on an STM32F7, which RM0385 40.6.1 and RM0410 44.6.1 each place "in the external
/// PPB memory map at address 0xE0042000". The STM32L4 answers at the same address; the two families
/// are told apart by the `DEV_ID` read there.
pub const STM32F7_DBGMCU_IDCODE: u32 = 0xE004_2000;

/// The `DEV_ID` values the two STM32F7 manuals give, with what each names: `0x449` for the F74x and
/// F75x (RM0385), `0x451` for the F76x and F77x (RM0410). An F7 answering anything else has no sector
/// map here.
pub const STM32F7_PARTS: &[(u32, &str)] = &[
    (
        0x449,
        "an STM32F74x or F75x -- the DEV_ID, which every part in that group answers, not this board",
    ),
    (
        0x451,
        "an STM32F76x or F77x -- the DEV_ID, which every part in that group answers, not this board",
    ),
];

/// Which sector map an STM32F7 is using, from the `DEV_ID` it answers and its `FLASH_OPTCR`.
///
/// An F74x or F75x answers [`STM32F7_SECTOR_SIZES`]. An F76x or F77x with `nDBANK` set answers
/// [`STM32F76X_SECTOR_SIZES_SINGLE_BANK`]: one bank of 4x32 KB, 1x128 KB and 7x256 KB sectors,
/// numbered 0 to 11 (RM0410 3.3.1, Table 3). A walk over either map is bounded by the flash size the
/// part reports, not by the map's length.
///
/// # Errors
/// For a `DEV_ID` neither manual gives, and for an F76x or F77x in dual-bank mode (`nDBANK` clear),
/// whose sector numbering neither map describes.
pub fn stm32f7_sector_sizes(dev_id: u32, optcr: u32) -> Result<&'static [usize], &'static str> {
    match dev_id {
        0x449 => Ok(&STM32F7_SECTOR_SIZES[..]),
        0x451 if optcr & STM32F7_OPTCR_NDBANK != 0 => Ok(&STM32F76X_SECTOR_SIZES_SINGLE_BANK[..]),
        0x451 => Err(
            "this STM32F76x/F77x has nDBANK clear in FLASH_OPTCR, so its flash is two banks whose sectors are numbered from 12 in bank 2 -- a map this driver does not carry, so it refuses rather than erase by the single-bank numbering",
        ),
        _ => Err("this part answers no DEV_ID the STM32F7 manuals give, so its sector map is not known"),
    }
}

/// Reads [`STM32F7_DBGMCU_IDCODE`] and [`STM32F7_OPTCR`] from the part and answers its sector map.
/// See [`stm32f7_sector_sizes`] for how the answer is chosen.
///
/// # Errors
/// When either register cannot be read, and for the refusals [`stm32f7_sector_sizes`] makes.
pub fn stm32f7_read_sector_sizes<A: TargetAccess>(
    target: &mut A,
) -> Result<&'static [usize], ProbeError> {
    let (dev_id, _) = stm32_dev_id(target, STM32F7_DBGMCU_IDCODE)?;
    let optcr = target.read_word(STM32F7_OPTCR)?;
    stm32f7_sector_sizes(dev_id, optcr).map_err(ProbeError::Device)
}

/// `DBGMCU_APB1_FZ` on an STM32F7, the register that says which peripherals stop while the core is
/// halted. RM0385 40.16.5 and RM0410 44.16.5 both give "Address: 0xE004 2008".
pub const STM32F7_DBGMCU_APB1_FZ: u32 = 0xE004_2008;

/// `DBG_IWDG_STOP`, bit 12 of [`STM32F7_DBGMCU_APB1_FZ`] in both manuals. While it is clear, "the
/// independent watchdog counter clock continues even if the core is halted".
pub const STM32F7_DBG_IWDG_STOP: u32 = 1 << 12;

/// `DBG_WWDG_STOP`, bit 11 of [`STM32F7_DBGMCU_APB1_FZ`] in both manuals: the same, for the window
/// watchdog.
pub const STM32F7_DBG_WWDG_STOP: u32 = 1 << 11;

/// `DBGMCU_CR` on an STM32F7, whose low three bits keep a debugger connection working while the
/// part is in a low-power mode. RM0385 40.16.4 and RM0410 44.16.4 both give "Address: 0xE004 2004"
/// and "Only 32-bit access supported".
///
/// A power-on reset clears it and a system reset does not: both manuals say it "is asynchronously
/// reset by the PORESET (and not the system reset). It can be written by the debugger under system
/// reset." (RM0385 40.16.3, RM0410 44.16.3). Bits set here stay set through every system reset
/// until the part next loses power.
pub const STM32F7_DBGMCU_CR: u32 = 0xE004_2004;

/// `DBG_SLEEP`, bit 0 of [`STM32F7_DBGMCU_CR`]. While it is clear, in Sleep mode "HCLK is
/// disabled"; while it is set, "HCLK is fed by the same clock that is provided to FCLK" (RM0410
/// 44.16.4).
pub const STM32F7_DBG_SLEEP: u32 = 1 << 0;

/// `DBG_STOP`, bit 1 of [`STM32F7_DBGMCU_CR`]. While it is set, "FCLK and HCLK are provided by the
/// internal RC oscillator which remains active in STOP mode" (RM0410 44.16.4).
pub const STM32F7_DBG_STOP: u32 = 1 << 1;

/// `DBG_STANDBY`, bit 2 of [`STM32F7_DBGMCU_CR`]. While it is set, "the digital part is not
/// unpowered and FCLK and HCLK are provided by the internal RC oscillator which remains active"
/// (RM0410 44.16.4).
pub const STM32F7_DBG_STANDBY: u32 = 1 << 2;

/// The three low-power debug bits of [`STM32F7_DBGMCU_CR`]: what an attach sets so a debugger
/// connection keeps its clocks through Sleep, Stop and Standby mode.
///
/// RM0410 44.16.1: "The core does not allow FCLK or HCLK to be turned off during a debug session.
/// As these are required for the debugger connection, during a debug, they must remain active."
/// For Sleep mode it adds that `DBG_SLEEP` "must be previously set by the debugger", and for Stop
/// mode that `DBG_STOP` must be.
///
/// Setting them keeps clocks running in modes that otherwise stop them, and keeps the digital part
/// powered in Standby, until the next power-on reset clears the register.
pub const STM32F7_DBGMCU_CR_LOW_POWER_DEBUG: u32 =
    STM32F7_DBG_SLEEP | STM32F7_DBG_STOP | STM32F7_DBG_STANDBY;

/// How many sectors from 0 an image of `len` bytes spans, given a family's sector `sizes`.
///
/// Saturates at `sizes.len()`: a part with more flash than the table describes is a table that
/// needs extending, and quietly erasing fewer sectors than an image needs is exactly the failure
/// this exists to prevent.
#[must_use]
pub fn sectors_covering(len: usize, sizes: &[usize]) -> u32 {
    let mut covered = 0usize;
    for (index, size) in sizes.iter().enumerate() {
        covered += size;
        if covered >= len {
            return index as u32 + 1;
        }
    }
    sizes.len() as u32
}

/// Page size on the parts this drives (RM0091 Table 5: 2 KB pages; an F091 has 128 of them).
pub const STM32F0_PAGE: u32 = 2048;
/// Where main flash is mapped.
pub const STM32F0_FLASH_BASE: u32 = 0x0800_0000;

/// `DBGMCU_IDCODE` on an STM32F0, at the peripheral address RM0091 32.4.1 gives it, "Address:
/// 0x40015800". It is not the Cortex address an F4 or F7 answers at.
pub const STM32F0_DBGMCU_IDCODE: u32 = 0x4001_5800;

/// The `DEV_ID` values of the STM32F0 groups whose flash is in 2 KB pages, with what each names:
/// `0x448` for the F07x and `0x442` for the F09x (RM0091 32.4.1, Table 138).
///
/// RM0091 3.2.1 gives the F07x and F09x pages of 2 Kbytes, and the F03x, F04x and F05x pages of
/// 1 Kbyte. [`STM32F0_PAGE`] is 2 KB, so the 1 KB groups (`0x444`, `0x445` and `0x440`) are not
/// listed: a walk at a 2 KB stride would erase every other page of theirs.
pub const STM32F0_PARTS: &[(u32, &str)] = &[
    (
        0x448,
        "an STM32F07x -- the DEV_ID, which every part in that group answers, not this board",
    ),
    (
        0x442,
        "an STM32F09x -- the DEV_ID, which every part in that group answers, not this board",
    ),
];

/// The programming loader, assembled from `f0-loader.s` in this directory (`arm-none-eabi-as
/// -mcpu=cortex-m0`), kept beside it so the machine code is reproducible rather than hand-encoded.
///
/// It exists because of a PORTABILITY constraint, not a performance one. These controllers program
/// 16 bits at a time, and a probe cannot be relied on to issue a genuine 16-bit BUS cycle -- an
/// ST-Link has no 16-bit access at all, so `write_halfword` there is two byte writes. Running the
/// stores ON THE CORE makes the access width the core's business, and the driver then behaves
/// identically through every probe family.
const F0_LOADER: [u32; 14] = [
    0x2501_691c, 0x611c_432c, 0xd00c_2a00, 0x800c_8804, 0x2601_68dd, 0xd1fb_4235, 0x4235_2614,
    0x3002_d105, 0x3a01_3102, 0x2000_e7f0, 0x0028_e000, 0x2501_691c, 0x611c_43ac, 0x46c0_4770,
];

/// Where the loader, its scratch and its buffer live in target RAM while programming.
///
/// The whole window is clobbered, so the core must be halted and is not resumable afterward without
/// a reset. Chosen to sit at the base of SRAM, which every STM32F0 maps at 0x2000_0000 with at least
/// 16 KB -- an F091 has 32.
const F0_TRAP: u32 = 0x2000_0000;
const F0_LOADER_ADDR: u32 = 0x2000_0010;
const F0_BUFFER: u32 = 0x2000_0100;
const F0_STACK_TOP: u32 = 0x2000_2000;
/// Bytes staged per loader invocation. One page at a time keeps RAM use modest and matches the
/// erase granule, so a caller reasoning in pages sees one buffer fill per page.
const F0_CHUNK: usize = STM32F0_PAGE as usize;

/// STM32 F0 embedded-flash programming (RM0091). See the scope note above before assuming another
/// family shares this controller -- the L0 does not.
///
/// Halt the core before erasing or writing: programming runs a loader in target RAM, which clobbers
/// the low SRAM window and leaves the core unable to resume without a reset.
pub trait Stm32F0Flash {
    /// Unlocks `FLASH_CR` for erase and program (the two-key sequence). Idempotent.
    fn f0_unlock_flash(&mut self) -> Result<(), ProbeError>;
    /// Re-locks `FLASH_CR`.
    fn f0_lock_flash(&mut self) -> Result<(), ProbeError>;
    /// Erases the 2 KB page containing `address`.
    fn f0_erase_page(&mut self, address: u32) -> Result<(), ProbeError>;
    /// Programs `data` to `address`, which must be half-word aligned, as must the length. The pages
    /// spanned must already be erased.
    fn f0_program(&mut self, address: u32, data: &[u8]) -> Result<(), ProbeError>;
}

impl<A: TargetAccess> Stm32F0Flash for A {
    fn f0_unlock_flash(&mut self) -> Result<(), ProbeError> {
        self.write_word(F0_KEYR, F0_KEY1)?;
        self.write_word(F0_KEYR, F0_KEY2)?;
        if self.read_word(F0_CR)? & F0_CR_LOCK != 0 {
            return Err(ProbeError::Device("STM32F0 flash stayed locked after the key sequence"));
        }
        Ok(())
    }

    fn f0_lock_flash(&mut self) -> Result<(), ProbeError> {
        let cr = self.read_word(F0_CR)?;
        self.write_word(F0_CR, cr | F0_CR_LOCK)
    }

    fn f0_erase_page(&mut self, address: u32) -> Result<(), ProbeError> {
        f0_wait_idle(self, FlashWait::BeforeOperation)?;
        self.write_word(F0_CR, F0_CR_PER)?;
        self.write_word(F0_AR, address & !(STM32F0_PAGE - 1))?;
        self.write_word(F0_CR, F0_CR_PER | F0_CR_STRT)?;
        f0_wait_idle(self, FlashWait::AfterOperation)?;
        self.write_word(F0_CR, 0)
    }

    fn f0_program(&mut self, address: u32, data: &[u8]) -> Result<(), ProbeError> {
        if address % 2 != 0 || data.len() % 2 != 0 {
            return Err(ProbeError::Device("STM32F0 programming is half-word granular"));
        }
        f0_wait_idle(self, FlashWait::BeforeOperation)?;
        self.write_words(F0_LOADER_ADDR, &F0_LOADER)?;

        let frame = CallFrame::new(F0_STACK_TOP, F0_TRAP);
        let mut address = address;
        for chunk in data.chunks(F0_CHUNK) {
            let mut words = Vec::with_capacity(chunk.len().div_ceil(4));
            for group in chunk.chunks(4) {
                let mut buf = [0xffu8; 4];
                buf[..group.len()].copy_from_slice(group);
                words.push(u32::from_le_bytes(buf));
            }
            self.write_words(F0_BUFFER, &words)?;

            let halfwords = (chunk.len() / 2) as u32;
            let status = self.call_target(
                F0_LOADER_ADDR | 1,
                &[F0_BUFFER, address, halfwords, F0_FLASH_BASE],
                &frame,
            )?;
            if status != 0 {
                return Err(if status & F0_SR_WRPRTERR != 0 {
                    ProbeError::Device("STM32F0 program hit write protection (WRPRTERR)")
                } else {
                    ProbeError::Device("STM32F0 programming error (PGERR) -- is the page erased?")
                });
            }
            address += chunk.len() as u32;
        }
        Ok(())
    }
}

/// Waits for the controller to go idle, then reports any error the last operation left latched.
/// Error flags are write-1-to-clear and persist, so they are cleared here rather than left to
/// poison the next operation's status read.
///
/// On [`FlashWait::BeforeOperation`] the latched flags are cleared and NOT reported -- see the
/// enum, which records the board this distinction was measured on.
fn f0_wait_idle<A: TargetAccess>(target: &mut A, phase: FlashWait) -> Result<(), ProbeError> {
    for _ in 0..100_000 {
        let sr = target.read_word(F0_SR)?;
        if sr & F0_SR_BSY != 0 {
            continue;
        }
        if sr & (F0_SR_PGERR | F0_SR_WRPRTERR | F0_SR_EOP) != 0 {
            target.write_word(F0_SR, F0_SR_PGERR | F0_SR_WRPRTERR | F0_SR_EOP)?;
        }
        if phase == FlashWait::BeforeOperation {
            return Ok(());
        }
        if sr & F0_SR_WRPRTERR != 0 {
            return Err(ProbeError::Device("STM32F0 flash write protection error (WRPRTERR)"));
        }
        if sr & F0_SR_PGERR != 0 {
            return Err(ProbeError::Device("STM32F0 flash programming error (PGERR)"));
        }
        return Ok(());
    }
    Err(ProbeError::Timeout("STM32F0 flash controller busy"))
}

const L0_BASE: u32 = 0x4002_2000;
const L0_PECR: u32 = L0_BASE + 0x04;
const L0_PEKEYR: u32 = L0_BASE + 0x0c;
const L0_PRGKEYR: u32 = L0_BASE + 0x10;
const L0_SR: u32 = L0_BASE + 0x18;
const L0_PEKEY1: u32 = 0x89ab_cdef;
const L0_PEKEY2: u32 = 0x0203_0405;
const L0_PRGKEY1: u32 = 0x8c9d_aebf;
const L0_PRGKEY2: u32 = 0x1314_1516;
const L0_PECR_PELOCK: u32 = 1 << 0;
const L0_PECR_PRGLOCK: u32 = 1 << 1;
/// `PECR.PROG`: selects the program memory, for a page erase or a half-page program.
const L0_PECR_PROG: u32 = 1 << 3;
/// `PECR.ERASE`: the operation is an erase rather than a program.
const L0_PECR_ERASE: u32 = 1 << 9;
const L0_SR_BSY: u32 = 1 << 0;
const L0_SR_EOP: u32 = 1 << 1;
const L0_SR_WRPERR: u32 = 1 << 8;
const L0_SR_PGAERR: u32 = 1 << 9;
const L0_SR_SIZERR: u32 = 1 << 10;
const L0_SR_OPTVERR: u32 = 1 << 11;
const L0_SR_RDERR: u32 = 1 << 13;
const L0_SR_NOTZEROERR: u32 = 1 << 16;
const L0_SR_FWWERR: u32 = 1 << 17;
const L0_SR_ERRORS: u32 = L0_SR_WRPERR
    | L0_SR_PGAERR
    | L0_SR_OPTVERR
    | L0_SR_RDERR
    | L0_SR_SIZERR
    | L0_SR_NOTZEROERR
    | L0_SR_FWWERR;

/// Where an STM32L0's program flash is mapped, and the address a programming write is aimed at.
pub const STM32L0_FLASH_BASE: u32 = 0x0800_0000;
/// The STM32L0 erase granularity: one page of 128 bytes, which RM0377 also calls 32 words.
///
/// **Checked on the dual-bank part rather than carried over to it.** The 128-byte page is stated
/// for the L0x1 in RM0377's glossary and 3.3.4, and a category 5 device is twice the size of
/// anything else in the family with a second bank besides -- both good reasons for a page to grow.
/// It does not: RM0367 3.3.1 says "a page is composed of 32 words (or 128 bytes)" for the whole
/// L0x3 line, and its Table 6 lays out the 192 KB category 5 part as pages 0 to 1535 of 128 bytes
/// each, which multiplies back to exactly 192 KB.
///
/// **And the two banks are contiguous, so nothing here has to know about them.** Table 6 puts
/// Bank 1 at `0x08000000` to `0x08017FFF` (pages 0 to 767, sectors 0 to 23) and Bank 2 immediately
/// after it at `0x08018000` to `0x0802FFFF` (pages 768 to 1535, sectors 24 to 47). A linear
/// erase-and-program from the flash base crosses that boundary without noticing it, which is why
/// [`Stm32L0Flash`] has no bank parameter. The banks are
/// addressable separately for three things this crate does not do: `PECR.PARALLELBANK`
/// programming, the `SYSCFG_CFGR1.UFB` swap that maps Bank 2 at the flash base, and the
/// `FLASH_OPTR.BFB2` boot mechanism.
pub const STM32L0_PAGE: u32 = 128;

/// **What an ERASED word reads as on this part, and it is not what the rest of this tree assumes.**
///
/// STM32 F0/F4/F7, the SAM D and E families, the nRF5x and the RP2350 all erase flash to all-ones,
/// so "is this erased?" is written as a comparison against `0xffffffff` throughout. **The STM32L0
/// erases to ZERO** (RM0377 3.3.4: a program raises `NOTZEROERR` when "the user tries to write a
/// value in a word which is not zero", and outside category 3 devices the write is then not
/// performed at all). A blank-check or a post-erase verify carried over from any other part reads
/// a correctly erased L0 as full, and a correctly erased L0 page looks like erased-and-then-zeroed
/// data to a tool that does not know the difference.
pub const STM32L0_ERASED_WORD: u32 = 0x0000_0000;

/// The half-page: 16 words, the largest unit this controller programs in one operation.
///
/// RM0377 3.3.4 gives it the SAME `Tprog` as a single word -- 3.2 ms for sixteen times the bytes,
/// which is the whole reason the loader below exists.
pub const STM32L0_HALF_PAGE: u32 = 64;

/// `PECR.FPRG`: half-page programming mode.
///
/// SET BY THE LOADER AND NOT BY THIS FILE, which is why nothing here reads it. It is declared all
/// the same, because the loader spells the same bit as an assembler immediate and a bit that exists
/// in only one of the two places cannot be cross-checked. A test asserts the two agree.
#[allow(dead_code)]
const L0_PECR_FPRG: u32 = 1 << 10;

/// The half-page programming loader, assembled from `l0-loader.s` in this directory and kept beside
/// it so the machine code is reproducible rather than hand-encoded.
///
/// It exists because RM0377 3.3.4 says a FETCH from NVM aborts a half-page operation with `FWWERR`
/// and leaves the memory unchanged -- so the sixteen stores must arrive with no instruction fetch
/// from flash between them. Code running from RAM gets that for free and a host issuing one store
/// per USB transaction cannot promise it at all.
const L0_LOADER: [u32; 19] = [
    0x00f62681, 0x4334685c, 0x2a00605c, 0x2410d013, 0x6805460f, 0x1d00603d, 0x1e641d3f,
    0x699dd1f9, 0x42252401, 0x4c08d1fb, 0xd1064225, 0x619c2402, 0x1e523140, 0x2000e7e9,
    0x4628e000, 0x00f62681, 0x43b4685c, 0x4770605c, 0x00032f00,
];

/// Where the loader, its trap, its stack and its buffer live in target RAM while programming.
///
/// WARNING: the whole window is CLOBBERED. The core must be halted before programming and is not
/// resumable afterwards without a reset.
///
/// THE BUDGET IS THE SMALLEST L0's RATHER THAN THE BOARD IN FRONT OF YOU. An STM32L011 has 2 KB of
/// SRAM, so everything here fits under `0x2000_0800`; an STM32L073 has ten times that and would
/// take a much larger buffer. The chunk bounds how much is programmed per call, so a part with more
/// RAM than the smallest one programs more slowly than it could.
const L0_TRAP: u32 = 0x2000_0000;
const L0_LOADER_ADDR: u32 = 0x2000_0010;
const L0_BUFFER: u32 = 0x2000_0080;
const L0_STACK_TOP: u32 = 0x2000_0800;
/// Bytes staged per loader invocation -- a whole number of half-pages, and inside an L011's SRAM.
const L0_CHUNK: usize = 1024;

/// Where an STM32 F0 or L0 keeps `DBGMCU_IDCODE`, the register that names the die.
///
/// **A debug-port IDCODE names the port's design and not the part behind it** -- every M0-class ST
/// part measured answers `0x0bc11477`, an L0 and a C0 and a SAM D11 alike -- so a tool that
/// asks the wire what it is reaching gets an answer about Arm rather than about ST. This register
/// is the one that answers about ST: `DEV_ID` in bits 11:0, `REV_ID` in bits 31:16, and bits 15:12
/// reading `0b0110` on the L0 (RM0367 33.4.1, RM0377 27.4.1).
///
/// It is at a peripheral address on the F0 and the L0 and at `0xE0042000` on an F4 or F7, which is
/// why this constant names the family it belongs to rather than pretending to be general.
///
/// Read over SWD with nothing enabled first, and with the core still running: RM0367 33.4.1 says
/// the code "is accessible by the software debug port (two pins) or by the user software", and a
/// NUCLEO-L073RZ answered `0x20006447` before anything halted it or enabled a clock.
///
/// **That distinction is worth stating, because `SYSCFG_CFGR1` on the same part reads `0x00000000`
/// when its clock is off** -- a reassuring value that means nothing -- and the two registers are
/// one paragraph apart in a reader's head.
pub const STM32L0_DBGMCU_IDCODE: u32 = 0x4001_5800;

/// The ST product CATEGORY an STM32L0 reports about itself, and it is a safety-relevant reading
/// rather than a label.
///
/// ST divides the L0 into product categories that share this crate's whole register model -- base,
/// offsets, keys, `PECR` bits, `SR` bits, the 128-byte page and the erased value -- and differ on
/// what the memory does when a program hits a word that is not zero. On a **category 3** part the
/// write is performed anyway, ORing old with new "both for data and ECC", and the cell can no
/// longer be read back correctly; on every other category it is discarded (RM0367 3.3.4). So the
/// same mistake is a diagnostic on one part and unrecoverable data loss on its sibling, and this
/// reading is the only thing that says which one is on the wire.
///
/// **`DEV_ID` names the CATEGORY, not the line.** `0x417` is category 3 whether the part is an
/// L051 (RM0377's L0x1) or an L053 (RM0367's L0x3), so this cannot tell those two apart and does
/// not claim to -- but the category is exactly the fact the paragraph above turns on. Values from
/// RM0377 27.4.1, which lists all four, cross-checked against RM0367 33.4.1, which lists the two
/// the L0x3 line has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stm32L0Category {
    /// `DEV_ID` 0x457. The only category with RM0377 2.4's empty check.
    One,
    /// `DEV_ID` 0x425.
    Two,
    /// `DEV_ID` 0x417. **The category where a program to an unerased word is PERFORMED** rather
    /// than discarded (RM0367 3.3.4).
    Three,
    /// `DEV_ID` 0x447. Dual bank, and the only category carrying `PECR.NZDISABLE` and
    /// `PECR.PARALLELBANK` (RM0367 3.7.2).
    Five,
}

impl Stm32L0Category {
    /// Decodes `DEV_ID` -- the low twelve bits of [`STM32L0_DBGMCU_IDCODE`].
    ///
    /// `None` is "this is not an id RM0377 or RM0367 lists", which on an `--part l0` run means the
    /// part in front of the tool is not an L0 at all. It is deliberately not "some other L0": ST
    /// numbers the categories 1, 2, 3 and 5, with no category 4, so an unlisted id is a different
    /// family rather than a gap in this list.
    pub fn from_dev_id(dev_id: u32) -> Option<Self> {
        match dev_id & 0xfff {
            0x457 => Some(Self::One),
            0x425 => Some(Self::Two),
            0x417 => Some(Self::Three),
            0x447 => Some(Self::Five),
            _ => None,
        }
    }

    /// Whether a program to a word that is not zero is CARRIED OUT on this category rather than
    /// discarded -- true for category 3 alone (RM0367 3.3.4).
    ///
    /// The true answer is the dangerous one: what lands is the OR of old and new including the ECC,
    /// and the manual says a read-back "might not return the old value, the new one or the ORed
    /// values". A retry cannot repair it, because the ECC is already wrong.
    pub fn program_to_unerased_word_is_performed(&self) -> bool {
        matches!(self, Self::Three)
    }

    /// The category's name as ST writes it, for a tool reporting what it read.
    pub fn name(&self) -> &'static str {
        match self {
            Self::One => "category 1",
            Self::Two => "category 2",
            Self::Three => "category 3",
            Self::Five => "category 5",
        }
    }
}

/// The `DEV_ID` values RM0377 27.4.1 lists, with what each names.
///
/// **THE SAME FOUR IDS [`Stm32L0Category::from_dev_id`] DECODES, IN THE SHAPE EVERY FAMILY USES**, so
/// a route can ask any family the same question. It is a second spelling of one fact rather than a
/// second fact, and `the_l0_part_table_and_the_category_decode_are_one_list` fails if they drift --
/// a comment claiming they agree could not.
///
/// Each string says the id names a CATEGORY and not a board, because every L073 and L083 on a bench
/// answers `0x447` and a caller must not read a category as an identity.
pub const STM32L0_PARTS: &[(u32, &str)] = &[
    (0x457, "an STM32L0 category 1 part -- the category, which every part in it answers, not this board"),
    (0x425, "an STM32L0 category 2 part -- the category, which every part in it answers, not this board"),
    (0x417, "an STM32L0 category 3 part -- the category, which every part in it answers, not this board"),
    (0x447, "an STM32L0 category 5 part -- the category, which every part in it answers, not this board"),
];

/// Reads a family's DBGMCU identity register and returns `(DEV_ID, REV_ID)`.
///
/// **THE LAYOUT IS THE SAME ON EVERY FAMILY HERE AND THE ADDRESS IS NOT**, which is why the address
/// is a parameter and the decode is not: `DEV_ID` in bits 11:0 and `REV_ID` in bits 31:16 is stated
/// identically by RM0377 27.4.1 and RM0367 33.4.1 (L0), RM0399 (H7, `DBGMCU_IDC`) and RM0456 75.12.4
/// (U5, `DBGMCU_IDCODE`). Each family names its own register constant.
///
/// Refuses an all-zero or all-ones reading. Those are what an unmapped read and an undriven bus
/// produce, and `0x000` would otherwise decode as "no part I recognize" -- a true statement
/// about a reading that never happened, which is the failure mode
/// [`stm32_flash_size_bytes`] refuses for the same reason.
pub fn stm32_dev_id<A: TargetAccess>(
    target: &mut A,
    register: u32,
) -> Result<(u32, u32), ProbeError> {
    let word = target.read_word(register)?;
    if word == 0 || word == 0xffff_ffff {
        return Err(ProbeError::Device(
            "DBGMCU_IDCODE reads blank -- the debug port answered but the part did not",
        ));
    }
    Ok((word & 0xfff, word >> 16))
}

/// Reads [`STM32L0_DBGMCU_IDCODE`] and returns `(DEV_ID, REV_ID)`.
///
/// The L0's spelling of [`stm32_dev_id`], kept so callers that know which family they hold do not
/// restate its register address.
pub fn stm32l0_dev_id<A: TargetAccess>(target: &mut A) -> Result<(u32, u32), ProbeError> {
    stm32_dev_id(target, STM32L0_DBGMCU_IDCODE)
}

/// STM32L0x1 and STM32L0x3 flash programming through the debug port.
///
/// Programming is word at a time straight over SWD, which costs one flash write (RM0377 and RM0367
/// agree on `Tprog`, 3.2 ms) plus a status poll per word. That is the whole cost model on a part of
/// this size and it needs no code running on the target; the half-page mode that would beat it
/// requires the programming loop to execute from RAM, which is the F0 path's RAM loader stub rather
/// than this.
///
/// # Which parts this has been run on
///
/// Driven on silicon against three parts from different lines and different product categories,
/// each doing erase, program, read-back verify, reset, and executing the image afterwards:
///
/// * **STM32L011** (`DEV_ID` 0x457, RM0377, category 1), 16 KB, on a NUCLEO-L011K4.
/// * **STM32L053** (`DEV_ID` 0x417, RM0367, category 3), 64 KB, on a NUCLEO-L053R8.
/// * **STM32L073** (`DEV_ID` 0x447, RM0367, category 5), 192 KB dual bank, on a NUCLEO-L073RZ.
///
/// **That is every category this driver claims, and category 5 needed no code.** The L073 took the
/// same sequence the L011 was written for: same base, same keys, same `PECR` bits, same 128-byte
/// page, same erased value. Its bank boundary was crossed by one `l0_program` call spanning
/// `0x08017FF8` to `0x08018008` -- two words in Bank 1 and two in Bank 2 -- which read back
/// unchanged, against a control doing the same thing across an ordinary page join mid-bank.
///
/// Category 2 (`DEV_ID` 0x425) is the one nobody has read. It is not claimed here.
///
/// # A program to an unerased word behaves differently by category
///
/// ST divides the L0 into product categories, and the two manuals cover an overlapping set: RM0377
/// documents the STM32L0x1 across categories 1, 2, 3 and 5, and RM0367 the STM32L0x3, whose
/// `STM32L053x` and `STM32L063x` are category 3 and whose `STM32L073x` and `STM32L083x` are
/// category 5 (RM0367 Table 1). Every register fact is common to all of them. This is not.
///
/// Writing a word whose current content is not zero raises `NOTZEROERR` everywhere, but what the
/// memory then does splits in two (RM0367 3.3.4, "Program a single word to Flash program memory"):
///
/// * **Category 3 -- the write is PERFORMED.** What lands is the bitwise OR of the old and the new
///   value, "both for data and ECC", and the manual warns that a read-back "might not return the old
///   value, the new one or the ORed values" because the ECC no longer matches the data. Nothing is
///   aborted and nothing is rolled back.
/// * **Every other category -- the write is DISCARDED.** The operation aborts and the cell keeps
///   what it held.
///
/// So the same mistake is a clean refusal on an L011 or an L073 and silent, unreadable corruption on
/// an L053 -- same code path, same status bit. That is why [`Stm32L0Flash::l0_program`] requires an
/// erase first and skips words that are already zero rather than treating either as an
/// optimization: on a category 3 part those checks are the only thing between an out-of-order write
/// and a word that can no longer be read back correctly at all.
///
/// Category 5 additionally carries a `PECR.NZDISABLE` bit that suppresses the check entirely and a
/// `PECR.PARALLELBANK` bit for its second bank. Neither exists on category 3, and this driver sets
/// neither.
///
/// # An erased category 1 part boots the bootloader, and programming it does not undo that
///
/// RM0377 2.4 carries a section headed "Empty check (category 1 devices only)": the part keeps an
/// internal flag that is **set when the word at `0x08000000` reads `0x00000000`**, and while it is
/// set the system memory is selected as the boot area instead of the flash. Because an erased cell
/// on this family reads zero, **every virgin or freshly erased category 1 L0 latches it.**
///
/// The flag is updated *only* when the option bytes are loaded, so programming the part does not
/// clear it: RM0377 is explicit that "only a power-on reset or setting `OBL_LAUNCH` bit in
/// `FLASH_CR` register can clear this flag after programming a virgin device". A system reset --
/// which is what a debug probe issues -- leaves it set.
///
/// **The part still runs the image**, and the same section says why: with the flag set the
/// bootloader is entered, and "the bootloader code switches the boot memory mapping to Flash
/// program memory and performs a jump to the user code it hosts". So the observable effect of a
/// deploy over SWD is a boot detour through system memory, not a part that fails to start -- which
/// matches an STM32L011 that executed its image after a probe-issued reset.
///
/// **The empty check itself is category 1 only.** RM0367 describes no such mechanism for the
/// STM32L0x3 -- the phrase does not occur in the manual -- so neither an L053 nor an L073 keeps
/// that flag.
///
/// # But a category 5 part has a bootloader detour of its own, on a different trigger
///
/// **Do not read the paragraph above as "an L073 always boots straight from flash".** RM0367 3.3.2
/// gives category 5 a dual-bank boot mechanism the other categories do not have, gated on
/// `FLASH_OPTR.BFB2` (bit 23). With `BFB2` set and `BOOT0` low the part maps system memory at zero
/// and runs the bootloader for roughly 440 us, which checks Bank 2 for valid code, then Bank 1,
/// and jumps to whichever it finds -- the same "runs anyway, by way of a detour" shape as the
/// category 1 empty check, reached through an option byte instead of a latched flag.
///
/// Two differences matter to a programmer:
///
/// * **`BFB2` is 0 in ST's production option-byte value** (RM0367 3.7.8 gives `FLASH_OPTR`
///   `0x807000AA`), so the mechanism is off unless somebody turned it on. It is a reading to take,
///   not a hazard to assume -- and nothing this crate does sets it.
/// * **"Valid" is defined differently.** The empty check asks whether `0x08000000` reads zero; the
///   dual-bank boot asks whether the word at the bank's start "points to a valid address (stack top
///   address)". A zero initial stack pointer fails both, which is one more reason the refusal in
///   `stlink-flash` is worth its line, but a NON-zero nonsense SP fails only the second.
///
/// **The case that does not recover is an image whose first word is zero.** The programmer skips
/// words that are already zero (see [`Stm32L0Flash::l0_program`]), so a zero initial stack pointer
/// leaves `0x08000000` reading as erased, the flag latches at every option-byte load, and no number
/// of reprogrammings changes it. A zero initial stack pointer is an invalid Cortex-M vector table
/// regardless; on a category 1 L0 it is also unbootable in a way that survives the fix.
pub trait Stm32L0Flash {
    /// Runs both unlock sequences: `PEKEYR` to clear `PECR.PELOCK`, then `PRGKEYR` to clear
    /// `PECR.PRGLOCK`. Each is confirmed by reading the bit back rather than assumed, because the
    /// failure mode is a register locked until the next reset.
    fn l0_unlock_flash(&mut self) -> Result<(), ProbeError>;
    /// Re-locks `PECR` by setting `PELOCK`, which locks `PRGLOCK` with it.
    fn l0_lock_flash(&mut self) -> Result<(), ProbeError>;
    /// Erases the 128-byte page containing `address`.
    fn l0_erase_page(&mut self, address: u32) -> Result<(), ProbeError>;
    /// Programs `data` to `address`; both must be word aligned, and the pages spanned must already
    /// be erased -- this part refuses a write to a word that is not zero.
    fn l0_program(&mut self, address: u32, data: &[u8]) -> Result<(), ProbeError>;
}

impl<A: TargetAccess> Stm32L0Flash for A {
    fn l0_unlock_flash(&mut self) -> Result<(), ProbeError> {
        if self.read_word(L0_PECR)? & L0_PECR_PELOCK != 0 {
            self.write_word(L0_PEKEYR, L0_PEKEY1)?;
            self.write_word(L0_PEKEYR, L0_PEKEY2)?;
            if self.read_word(L0_PECR)? & L0_PECR_PELOCK != 0 {
                return Err(ProbeError::Device("STM32L0 PECR stayed locked after the PEKEY sequence"));
            }
        }
        if self.read_word(L0_PECR)? & L0_PECR_PRGLOCK != 0 {
            self.write_word(L0_PRGKEYR, L0_PRGKEY1)?;
            self.write_word(L0_PRGKEYR, L0_PRGKEY2)?;
            if self.read_word(L0_PECR)? & L0_PECR_PRGLOCK != 0 {
                return Err(ProbeError::Device(
                    "STM32L0 program memory stayed locked after the PRGKEY sequence",
                ));
            }
        }
        Ok(())
    }

    fn l0_lock_flash(&mut self) -> Result<(), ProbeError> {
        let pecr = self.read_word(L0_PECR)?;
        self.write_word(L0_PECR, pecr | L0_PECR_PELOCK)
    }

    /// RM0377 3.3.4 "Erase a page in Flash program memory": with `ERASE` and `PROG` both set, a
    /// word write to any address in the page erases that page. The value written is ignored.
    fn l0_erase_page(&mut self, address: u32) -> Result<(), ProbeError> {
        l0_wait_idle(self, FlashWait::BeforeOperation)?;
        let pecr = self.read_word(L0_PECR)?;
        self.write_word(L0_PECR, pecr | L0_PECR_ERASE | L0_PECR_PROG)?;
        self.write_word(address & !(STM32L0_PAGE - 1), 0)?;
        let result = l0_wait_idle(self, FlashWait::AfterOperation);
        let pecr = self.read_word(L0_PECR)?;
        self.write_word(L0_PECR, pecr & !(L0_PECR_ERASE | L0_PECR_PROG))?;
        result
    }

    /// RM0377 3.3.4 "Write a word in the Flash program memory": with `PELOCK` and `PRGLOCK` clear
    /// and no other `PECR` bit set, the word is written to its address directly.
    fn l0_program(&mut self, address: u32, data: &[u8]) -> Result<(), ProbeError> {
        if address % 4 != 0 || data.len() % 4 != 0 {
            return Err(ProbeError::Device("STM32L0 programming is word granular"));
        }
        l0_wait_idle(self, FlashWait::BeforeOperation)?;

        let half_page = STM32L0_HALF_PAGE as usize;
        let head = (((half_page - (address as usize % half_page)) % half_page)).min(data.len());
        let middle = (data.len() - head) / half_page * half_page;

        l0_program_words(self, address, &data[..head])?;

        if middle != 0 {
            let at = address + head as u32;
            self.write_words(L0_LOADER_ADDR, &L0_LOADER)?;
            let frame = CallFrame::new(L0_STACK_TOP, L0_TRAP);
            for (index, chunk) in data[head..head + middle].chunks(L0_CHUNK).enumerate() {
                let words: Vec<u32> = chunk
                    .chunks(4)
                    .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                    .collect();
                self.write_words(L0_BUFFER, &words)?;
                let status = self.call_target(
                    L0_LOADER_ADDR | 1,
                    &[
                        L0_BUFFER,
                        at + (index * L0_CHUNK) as u32,
                        (chunk.len() / half_page) as u32,
                        L0_BASE,
                    ],
                    &frame,
                )?;
                if status != 0 {
                    return Err(ProbeError::Device(l0_error_text(status).unwrap_or(
                        "STM32L0 half-page programming failed with a FLASH_SR this driver does not name",
                    )));
                }
            }
        }

        l0_program_words(self, address + (head + middle) as u32, &data[head + middle..])
    }
}

/// Polls `FLASH_SR` until the controller is idle, then reports the first error it latched.
///
/// The error bits are write-1-to-clear and are cleared here before returning, so one failed page
/// does not report itself again on the next operation.
///
/// On [`FlashWait::BeforeOperation`] the latched flags are cleared and NOT reported -- see the
/// enum, which records the board this distinction was measured on.
fn l0_wait_idle<A: TargetAccess>(target: &mut A, phase: FlashWait) -> Result<(), ProbeError> {
    for _ in 0..100_000 {
        let sr = target.read_word(L0_SR)?;
        if sr & L0_SR_BSY != 0 {
            continue;
        }
        if sr & (L0_SR_ERRORS | L0_SR_EOP) != 0 {
            target.write_word(L0_SR, L0_SR_ERRORS | L0_SR_EOP)?;
        }
        if phase == FlashWait::BeforeOperation {
            return Ok(());
        }
        return match l0_error_text(sr) {
            Some(text) => Err(ProbeError::Device(text)),
            None => Ok(()),
        };
    }
    Err(ProbeError::Timeout("STM32L0 flash controller busy"))
}

/// Names the error a `FLASH_SR` value reports, so a failure says which rule was broken.
///
/// EXTRACTED RATHER THAN COPIED, and that is the point of it: the half-page loader runs on the
/// target and hands back the `FLASH_SR` it stopped on, so there are now TWO places a status word is
/// judged. A second spelling of these seven conditions is a second place for one of them to go
/// missing -- and the one that would go missing is whichever was added last, in whichever copy the
/// author was not looking at.
fn l0_error_text(sr: u32) -> Option<&'static str> {
    if sr & L0_SR_WRPERR != 0 {
        return Some("STM32L0 flash write protection error (WRPERR)");
    }
    if sr & L0_SR_NOTZEROERR != 0 {
        return Some("STM32L0 wrote a word that was not erased (NOTZEROERR) -- erase the page first");
    }
    if sr & L0_SR_PGAERR != 0 {
        return Some("STM32L0 flash alignment error (PGAERR)");
    }
    if sr & L0_SR_SIZERR != 0 {
        return Some("STM32L0 flash size error (SIZERR)");
    }
    if sr & L0_SR_FWWERR != 0 {
        return Some("STM32L0 write/erase was aborted to serve a fetch (FWWERR) -- retry it");
    }
    if sr & L0_SR_RDERR != 0 {
        return Some("STM32L0 read of a PcROP-protected sector (RDERR) -- the data read back is zeros");
    }
    if sr & L0_SR_OPTVERR != 0 {
        return Some("STM32L0 option bytes failed to load (OPTVERR) -- the part reset mid-operation");
    }
    None
}

/// The word-at-a-time path, kept for the unaligned head and tail a half-page run cannot cover.
///
/// A word of zero is what an erased cell already holds here, and writing one is refused as a
/// not-zero-check pass rather than performed -- so it is skipped. On a part that erases to ones
/// that would be an optimization; on this one it is the difference between a clean program and a
/// NOTZEROERR on every gap in the image.
fn l0_program_words<A: TargetAccess>(
    target: &mut A,
    address: u32,
    data: &[u8],
) -> Result<(), ProbeError> {
    for (index, group) in data.chunks(4).enumerate() {
        let word = u32::from_le_bytes([group[0], group[1], group[2], group[3]]);
        if word == STM32L0_ERASED_WORD {
            continue;
        }
        target.write_word(address + index as u32 * 4, word)?;
        l0_wait_idle(target, FlashWait::AfterOperation)?;
    }
    Ok(())
}

/// Names the error flag a failed F4 or F7 operation left in `FLASH_SR`.
///
/// Bit 7 has two names for one condition -- `PGSERR` in RM0090 and `ERSERR` in RM0385 and RM0410,
/// both defined as a write to flash while `FLASH_CR` was not set up for it -- so the sentence gives
/// both rather than guessing which family the caller holds.
fn f4_error_text(sr: u32) -> Option<&'static str> {
    if sr & (1 << 4) != 0 {
        return Some("STM32F4/F7 flash write protection error (WRPERR) -- the sector is write protected by its nWRP option bit");
    }
    if sr & (1 << 7) != 0 {
        return Some("STM32F4/F7 flash sequence error (ERSERR, called PGSERR on an F4) -- flash was written while FLASH_CR was not set up for it");
    }
    if sr & (1 << 5) != 0 {
        return Some("STM32F4/F7 flash programming alignment error (PGAERR) -- the data did not fit one flash memory row");
    }
    if sr & (1 << 6) != 0 {
        return Some("STM32F4/F7 flash programming parallelism error (PGPERR) -- an access was not the width PSIZE selects");
    }
    if sr & (1 << 1) != 0 {
        return Some("STM32F4/F7 flash operation error (OPERR)");
    }
    None
}

/// Waits for `FLASH_SR.BSY` to clear, then reports the flag an operation latched -- or, before an
/// operation, clears whatever an earlier session left latched.
///
/// See [`FlashWait`] for why the same flag means an error in one phase and not in the other. RM0385
/// and RM0410 mark every one of these flags write-one-to-clear.
pub(crate) fn f4_wait_idle<A: TargetAccess>(target: &mut A, phase: FlashWait) -> Result<(), ProbeError> {
    for _ in 0..100_000 {
        let sr = target.read_word(FLASH_SR)?;
        if sr & SR_BSY != 0 {
            continue;
        }
        if phase == FlashWait::BeforeOperation {
            if sr & (F4_SR_ERRORS | SR_EOP) != 0 {
                target.write_word(FLASH_SR, F4_SR_ERRORS | SR_EOP)?;
            }
            return Ok(());
        }
        if let Some(text) = f4_error_text(sr) {
            target.write_word(FLASH_SR, F4_SR_ERRORS | SR_EOP)?;
            return Err(ProbeError::Device(text));
        }
        if sr & SR_EOP != 0 {
            target.write_word(FLASH_SR, SR_EOP)?;
        }
        return Ok(());
    }
    Err(ProbeError::Timeout("STM32F4/F7 flash controller busy"))
}

#[cfg(test)]
mod geometry_tests {
    use super::*;

    /// THE LOADER IS MACHINE CODE IN A RUST ARRAY, so every fact it carries is a SECOND SPELLING of
    /// one the driver already holds -- in a language the compiler cannot cross-check. These tie the
    /// two together, because nothing else can: change `L0_SR_ERRORS` and the loader still watches
    /// the old set, silently returning 0 for a half-page that failed.
    #[test]
    fn the_loader_watches_exactly_the_errors_the_driver_names() {
        assert_eq!(*L0_LOADER.last().unwrap(), L0_SR_ERRORS);
        for bit in 0..32 {
            if L0_SR_ERRORS & (1 << bit) != 0 {
                assert!(l0_error_text(1 << bit).is_some(), "SR bit {bit} must be named");
            }
        }
        assert!(l0_error_text(0).is_none());
        assert!(l0_error_text(L0_SR_BSY | L0_SR_EOP).is_none());
    }

    #[test]
    fn the_loader_arms_exactly_prog_and_fprg() {
        assert_eq!(0x81u32 << 3, L0_PECR_PROG | L0_PECR_FPRG);
    }

    #[test]
    fn the_loader_window_fits_the_smallest_l0s_ram() {
        assert!(L0_LOADER_ADDR + L0_LOADER.len() as u32 * 4 <= L0_BUFFER, "the loader runs into its buffer");
        assert!(L0_BUFFER + L0_CHUNK as u32 <= L0_STACK_TOP, "the buffer runs into the stack");
        assert_eq!(L0_STACK_TOP, 0x2000_0000 + 2 * 1024, "an L011 has 2 KB and the stack tops it");
        assert!(L0_TRAP < L0_LOADER_ADDR, "the trap must not sit inside the loader");
        assert_eq!(L0_CHUNK as u32 % STM32L0_HALF_PAGE, 0);
    }

    #[test]
    fn a_half_page_is_sixteen_words_and_divides_the_page() {
        assert_eq!(STM32L0_HALF_PAGE, 64);
        assert_eq!(STM32L0_HALF_PAGE / 4, 16, "RM0377 3.3.4 programs 16 words per operation");
        assert_eq!(STM32L0_PAGE % STM32L0_HALF_PAGE, 0);
        assert_eq!(STM32L0_PAGE / STM32L0_HALF_PAGE, 2);
    }

    /// THE TWO FAMILIES DISAGREE FOR EVERY IMAGE SIZE THAT MATTERS, which is why the table is a
    /// parameter rather than a constant baked into a caller. A 200 KB serve image needs SIX sectors
    /// on an F4 and only FIVE on an F7 -- and the dangerous direction is using the F7's answer on an
    /// F4, which leaves the tail of the image in flash that was never erased.
    #[test]
    fn the_f4_and_f7_geometries_are_not_interchangeable() {
        let image = 200 * 1024;
        assert_eq!(sectors_covering(image, &STM32F4_SECTOR_SIZES), 6);
        assert_eq!(sectors_covering(image, &STM32F7_SECTOR_SIZES), 5);
        assert_ne!(
            sectors_covering(image, &STM32F4_SECTOR_SIZES),
            sectors_covering(image, &STM32F7_SECTOR_SIZES),
            "if these ever agree the test has stopped discriminating"
        );
    }

    #[test]
    fn a_sector_boundary_is_covered_by_that_sector_and_not_the_next() {
        assert_eq!(sectors_covering(32 * 1024, &STM32F7_SECTOR_SIZES), 1);
        assert_eq!(sectors_covering(32 * 1024 + 1, &STM32F7_SECTOR_SIZES), 2);
        assert_eq!(sectors_covering(16 * 1024, &STM32F4_SECTOR_SIZES), 1);
        assert_eq!(sectors_covering(16 * 1024 + 1, &STM32F4_SECTOR_SIZES), 2);
    }

    #[test]
    fn an_image_larger_than_the_table_saturates_rather_than_wrapping() {
        let huge = 4 * 1024 * 1024;
        assert_eq!(sectors_covering(huge, &STM32F7_SECTOR_SIZES), STM32F7_SECTOR_SIZES.len() as u32);
        assert_eq!(sectors_covering(huge, &STM32F4_SECTOR_SIZES), STM32F4_SECTOR_SIZES.len() as u32);
    }

    /// THIS TEST FOUND A REAL UNDER-ERASE THE MOMENT IT WAS WRITTEN, and the reason it could is
    /// that it checks each table against the PART rather than against the other table. Every other
    /// test here compares the two geometries to each other, and a matched pair of wrong tables
    /// would satisfy all of them perfectly.
    ///
    /// What it caught: the F4 table had EIGHT entries summing to 512 KB, so `sectors_covering`
    /// saturated there and an image over 512 KB would have had its tail programmed into flash that
    /// was never erased. It had never fired because no image flashed to an F4 had yet exceeded
    /// half a megabyte.
    #[test]
    fn the_tables_describe_the_flash_the_parts_actually_have() {
        assert_eq!(
            STM32F4_SECTOR_SIZES.iter().sum::<usize>(),
            1024 * 1024,
            "a 1 MB F4 is 4x16K + 64K + 7x128K = twelve sectors"
        );
        assert_eq!(
            STM32F7_SECTOR_SIZES.iter().sum::<usize>(),
            1024 * 1024,
            "a 1 MB F7 is 4x32K + 128K + 3x256K = eight sectors"
        );
        assert_eq!(
            STM32F76X_SECTOR_SIZES_SINGLE_BANK.iter().sum::<usize>(),
            2048 * 1024,
            "a 2 MB F76x in single-bank mode is 4x32K + 128K + 7x256K = twelve sectors"
        );
        assert_eq!(
            STM32F76X_SECTOR_SIZES_SINGLE_BANK.len(),
            STM32F7_SECTOR_SIZES.len() + 4,
            "the F76x has four more sectors than the F74x, not a different shape"
        );
        assert_eq!(STM32F7_OPTCR_NDBANK, 1 << 29);
    }

    /// THE MAP COMES FROM THE PART, AND ON AN F76x THE OPTION BIT IS WHAT CHOOSES IT.
    ///
    /// `0xFFFFAAFD` is the reset value RM0410 3.7.6 gives `FLASH_OPTCR`, with `nDBANK` set: the
    /// single-bank map. The same value with that one bit cleared is the dual-bank part, and it is
    /// refused rather than walked by the single-bank numbering.
    #[test]
    fn an_f7_sector_map_is_chosen_by_device_id_and_bank_mode() {
        let reset = 0xFFFF_AAFD;
        let dual = reset & !STM32F7_OPTCR_NDBANK;
        assert_eq!(stm32f7_sector_sizes(0x449, reset), Ok(&STM32F7_SECTOR_SIZES[..]));
        assert_eq!(
            stm32f7_sector_sizes(0x451, reset),
            Ok(&STM32F76X_SECTOR_SIZES_SINGLE_BANK[..])
        );
        assert!(stm32f7_sector_sizes(0x451, dual).is_err(), "a dual-bank F76x is refused");
        assert_eq!(stm32f7_sector_sizes(0x449, dual), Ok(&STM32F7_SECTOR_SIZES[..]));
        for foreign in [0x450, 0x452] {
            assert!(stm32f7_sector_sizes(foreign, reset).is_err(), "{foreign:#x} has no map");
        }
        for (id, _) in STM32F7_PARTS {
            assert!(stm32f7_sector_sizes(*id, reset).is_ok(), "{id:#x} is listed and has no map");
        }
    }

    /// **A SECTOR OF AN STM32F42x OR F43x IS COMMANDED BY THE `SNB` VALUE RM0090 GIVES IT, AND IN BANK
    /// 2 THAT IS NOT THE SECTOR's NUMBER.** RM0090 3.9.8 gives sector 12 the value `0b10000` and
    /// sector 23 `0b11011`, and it marks 12 to 15 "not allowed". Writing a bank-2 sector's own number
    /// into the field would command a value the manual forbids.
    #[test]
    fn an_f42x_sector_is_commanded_by_the_field_value_rm0090_gives_it() {
        for sector in 0..12 {
            assert_eq!(stm32f42x_sector_field(sector), Some(sector), "bank 1's sector {sector}");
        }
        assert_eq!(stm32f42x_sector_field(12), Some(0b1_0000), "bank 2's first sector");
        assert_eq!(stm32f42x_sector_field(23), Some(0b1_1011), "bank 2's last sector");
        assert_eq!(stm32f42x_sector_field(24), None, "a 2 MB part has no sector 24");
        for sector in 0..24 {
            let field = stm32f42x_sector_field(sector).expect("every sector of a 2 MB part has a value");
            assert!(!(12..=15).contains(&field), "sector {sector} would take {field}, which is not allowed");
            assert!(field <= SNB_MAX, "sector {sector} fits the five-bit field");
        }
    }

    /// **THE PART DECIDES THE MAP: ITS DEVICE ID, THE FLASH IT REPORTS, AND `DB1M`.** RM0090 3.4 gives
    /// a 2 MB STM32F42x or F43x two banks of 1 MB, each four sectors of 16 KB, one of 64 KB and seven
    /// of 128 KB, with bank 2 starting at sector 12 (Table 6). A 1 MB part is one bank of twelve
    /// sectors while `DB1M` is clear. With `DB1M` set it is two banks of 512 KB, whose sectors are
    /// numbered 0 to 7 and 12 to 19 (Table 7). That map is refused: an erase that commands its sector
    /// 12 as sector 8 erases nothing, and the RM0090 3.9.10 note says so.
    #[test]
    fn an_f42x_sector_map_is_chosen_by_the_flash_it_reports_and_db1m() {
        const MB: u32 = 1024 * 1024;
        let reset = 0x0FFF_AAED;
        let db1m = reset | STM32F4_OPTCR_DB1M;
        let two = stm32f4_sector_sizes(0x419, 2 * MB, reset).expect("a 2 MB F429");
        assert_eq!(two.len(), 24, "two banks of twelve sectors");
        assert_eq!(two.iter().sum::<usize>(), 2 * MB as usize);
        assert_eq!(&two[..12], &STM32F4_SECTOR_SIZES[..], "bank 1 is the one-bank map");
        assert_eq!(&two[12..], &STM32F4_SECTOR_SIZES[..], "and bank 2 is the same map again");
        assert_eq!(stm32f4_sector_sizes(0x419, 2 * MB, db1m), Ok(two));
        assert_eq!(stm32f4_sector_sizes(0x419, MB, reset), Ok(&STM32F4_SECTOR_SIZES[..]));
        assert!(
            stm32f4_sector_sizes(0x419, MB, db1m).is_err(),
            "a 1 MB part in two banks is refused rather than walked by the one-bank numbering"
        );
        assert_eq!(stm32f4_sector_sizes(0x419, MB / 2, db1m), Ok(&STM32F4_SECTOR_SIZES[..]));
        for foreign in [0x413, 0x451] {
            assert!(stm32f4_sector_sizes(foreign, 2 * MB, reset).is_err(), "{foreign:#x} has no map here");
        }
        for (id, _) in STM32F4_PARTS {
            assert!(stm32f4_sector_sizes(*id, 2 * MB, reset).is_ok(), "{id:#x} is listed and has no map");
        }
    }

    /// The F4's identity and option registers, pinned to RM0090 as literals.
    #[test]
    fn the_f4_registers_are_where_rm0090_puts_them() {
        assert_eq!(STM32F4_DBGMCU_IDCODE, 0xE004_2000, "RM0090 38.6.1");
        assert_eq!(STM32F4_FLASH_BASE, 0x0800_0000, "RM0090 Table 6, sector 0");
        assert_eq!(STM32F4_OPTCR, 0x4002_3C14, "the flash interface at 0x40023C00, FLASH_OPTCR at 0x14");
        assert_eq!(STM32F4_OPTCR_DB1M, 1 << 30, "RM0090 3.9.10, bit 30");
        let listed: Vec<u32> = STM32F4_PARTS.iter().map(|(id, _)| *id).collect();
        assert_eq!(listed, [0x419], "RM0090 38.6.1 gives the F42x and F43x 0x419");
    }

    /// The watchdog freeze register and its two bits, pinned to both manuals as literals.
    #[test]
    fn the_f7_watchdog_freeze_bits_are_where_both_manuals_put_them() {
        assert_eq!(STM32F7_DBGMCU_APB1_FZ, 0xE004_2008, "RM0385 40.16.5, RM0410 44.16.5");
        assert_eq!(STM32F7_DBG_IWDG_STOP, 0x1000, "bit 12");
        assert_eq!(STM32F7_DBG_WWDG_STOP, 0x0800, "bit 11");
        assert_eq!(STM32F7_DBGMCU_APB1_FZ - STM32F7_DBGMCU_IDCODE, 8);
    }

    /// AN OUT-OF-RANGE SECTOR INDEX MUST BE REFUSED, AND MASKING WOULD BE WORSE THAN NOTHING.
    /// `SNB` is five bits at most, so sector 32 masks to **0** -- erasing the vector table the part
    /// boots from, while every call reports success. This asserts the arithmetic that makes that
    /// outcome reachable, so nobody "simplifies" the refusal into a mask.
    #[test]
    fn a_sector_index_too_large_would_wrap_onto_sector_zero() {
        assert_eq!((32u32 << CR_SNB_SHIFT) >> CR_SNB_SHIFT & SNB_MAX, 0, "32 wraps to sector 0");
        assert_eq!((33u32 << CR_SNB_SHIFT) >> CR_SNB_SHIFT & SNB_MAX, 1);
        for sector in [0u32, 11, 23, SNB_MAX] {
            assert!(sector <= SNB_MAX);
            assert_eq!((sector << CR_SNB_SHIFT) >> CR_SNB_SHIFT, sector, "sector {sector} survives");
        }
        assert!(STM32F4_SECTOR_SIZES.len() as u32 - 1 <= SNB_MAX);
        assert!(STM32F76X_SECTOR_SIZES_SINGLE_BANK.len() as u32 * 2 - 1 <= SNB_MAX);
        assert_ne!(STM32F4_SECTOR_SIZES.len(), STM32F7_SECTOR_SIZES.len());
    }
}

#[cfg(test)]
mod l0_tests {
    use super::*;
    use lamella_cmsis_dap::testing::{Mock, echo};
    use lamella_cmsis_dap::{Dap, proto};
    use lamella_probe_core::ArmDap;

    fn ack() -> Vec<u8> {
        echo(proto::cmd::TRANSFER, &[0x01, 0x01])
    }

    /// A MEM-AP read reply carrying `value`.
    fn word(value: u32) -> Vec<u8> {
        let b = value.to_le_bytes();
        vec![proto::cmd::TRANSFER, 0x01, 0x01, b[0], b[1], b[2], b[3]]
    }

    /// `FLASH_SR` with nothing busy and nothing latched.
    fn idle() -> Vec<u8> {
        word(0)
    }

    /// The address a `TAR` write named, taken from the packet the mock recorded.
    fn tar(sent: &[Vec<u8>], index: usize) -> u32 {
        u32::from_le_bytes(sent[index][4..8].try_into().unwrap())
    }

    /// The value a `DRW` write carried.
    fn drw(sent: &[Vec<u8>], index: usize) -> u32 {
        u32::from_le_bytes(sent[index][4..8].try_into().unwrap())
    }

    #[test]
    fn unlock_writes_both_key_pairs_to_their_own_registers() {
        let replies = vec![
            ack(), word(L0_PECR_PELOCK | L0_PECR_PRGLOCK),
            ack(), ack(),
            ack(), ack(),
            ack(), word(L0_PECR_PRGLOCK),
            ack(), word(L0_PECR_PRGLOCK),
            ack(), ack(),
            ack(), ack(),
            ack(), word(0),
        ];
        let mut target = ArmDap::new(Dap::new(Mock::new(replies)));
        target.l0_unlock_flash().unwrap();
        let sent = &target.inner().transport().sent;
        assert_eq!(tar(sent, 2), 0x4002_200c, "FLASH_PEKEYR is base + 0x0c");
        assert_eq!(drw(sent, 3), 0x89ab_cdef, "PEKEY1");
        assert_eq!(drw(sent, 5), 0x0203_0405, "PEKEY2");
        assert_eq!(tar(sent, 10), 0x4002_2010, "FLASH_PRGKEYR is base + 0x10");
        assert_eq!(drw(sent, 11), 0x8c9d_aebf, "PRGKEY1");
        assert_eq!(drw(sent, 13), 0x1314_1516, "PRGKEY2");
    }

    #[test]
    fn a_lock_that_survives_its_key_sequence_is_reported_not_ignored() {
        let replies = vec![
            ack(), word(L0_PECR_PELOCK),
            ack(), ack(),
            ack(), ack(),
            ack(), word(L0_PECR_PELOCK),
        ];
        let mut target = ArmDap::new(Dap::new(Mock::new(replies)));
        assert!(target.l0_unlock_flash().is_err());
    }

    #[test]
    fn erase_sets_erase_and_prog_writes_the_page_then_clears_pecr() {
        let replies = vec![
            ack(), idle(),
            ack(), word(0),
            ack(), ack(),
            ack(), ack(),
            ack(), idle(),
            ack(), word(L0_PECR_ERASE | L0_PECR_PROG),
            ack(), ack(),
        ];
        let mut target = ArmDap::new(Dap::new(Mock::new(replies)));
        target.l0_erase_page(0x0800_1084).unwrap();
        let sent = &target.inner().transport().sent;
        assert_eq!(tar(sent, 4), 0x4002_2004, "FLASH_PECR is base + 0x04");
        assert_eq!(drw(sent, 5), 0x0000_0208, "PECR.ERASE (bit 9) | PECR.PROG (bit 3)");
        assert_eq!(tar(sent, 6), 0x0800_1080, "the write is aimed at the page base");
        assert_eq!(drw(sent, 13), 0, "ERASE and PROG are cleared afterwards");
    }

    #[test]
    fn an_erase_that_errors_still_leaves_pecr_neutral() {
        let replies = vec![
            ack(), idle(),
            ack(), word(0),
            ack(), ack(),
            ack(), ack(),
            ack(), word(L0_SR_WRPERR),
            ack(), ack(),
            ack(), word(L0_PECR_ERASE | L0_PECR_PROG),
            ack(), ack(),
        ];
        let mut target = ArmDap::new(Dap::new(Mock::new(replies)));
        assert!(target.l0_erase_page(0x0800_0000).is_err());
        let sent = &target.inner().transport().sent;
        assert_eq!(drw(sent, 15), 0, "ERASE and PROG cleared despite the error");
    }

    #[test]
    fn program_writes_each_word_to_its_own_address() {
        let replies = vec![
            ack(), idle(),
            ack(), ack(), ack(), idle(),
            ack(), ack(), ack(), idle(),
        ];
        let mut target = ArmDap::new(Dap::new(Mock::new(replies)));
        target.l0_program(0x0800_0200, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]).unwrap();
        let sent = &target.inner().transport().sent;
        assert_eq!(tar(sent, 2), 0x0800_0200);
        assert_eq!(drw(sent, 3), 0x4433_2211);
        assert_eq!(tar(sent, 6), 0x0800_0204);
        assert_eq!(drw(sent, 7), 0x8877_6655);
    }

    #[test]
    fn a_zero_word_is_skipped_because_an_erased_cell_already_holds_it() {
        let replies = vec![
            ack(), idle(),
            ack(), ack(), ack(), idle(),
        ];
        let mut target = ArmDap::new(Dap::new(Mock::new(replies)));
        target.l0_program(0x0800_0000, &[0, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd]).unwrap();
        let sent = &target.inner().transport().sent;
        assert_eq!(tar(sent, 2), 0x0800_0004, "the zero word at +0 was skipped");
        assert_eq!(drw(sent, 3), 0xddcc_bbaa);
    }

    #[test]
    fn programming_is_refused_unless_address_and_length_are_word_aligned() {
        let mut target = ArmDap::new(Dap::new(Mock::new(vec![])));
        assert!(target.l0_program(0x0800_0002, &[0; 4]).is_err());
        assert!(target.l0_program(0x0800_0000, &[0; 3]).is_err());
    }

    /// Every error flag the manual names, not every error flag this crate happened to decode.
    ///
    /// RM0377 3.5 and RM0367 3.5 both list seven in one sentence -- "RDERR, WRPERR, PGAERR,
    /// OPTVERR, SIZERR, FWWERR, NOTZEROERR" -- and this loop is the place that has to grow when a
    /// reading turns up a flag nothing reports. A flag left out is not a silent pass: it is a
    /// failed operation that returns `Ok`.
    #[test]
    fn each_status_error_bit_is_reported_as_itself() {
        let mut covered = 0u32;
        for (bit, needle) in [
            (L0_SR_WRPERR, "WRPERR"),
            (L0_SR_NOTZEROERR, "NOTZEROERR"),
            (L0_SR_PGAERR, "PGAERR"),
            (L0_SR_SIZERR, "SIZERR"),
            (L0_SR_FWWERR, "FWWERR"),
            (L0_SR_RDERR, "RDERR"),
            (L0_SR_OPTVERR, "OPTVERR"),
        ] {
            let replies = vec![ack(), word(bit), ack(), ack()];
            let mut target = ArmDap::new(Dap::new(Mock::new(replies)));
            let error = l0_wait_idle(&mut target, FlashWait::AfterOperation)
                .expect_err("an error bit must not read as idle");
            assert!(
                format!("{error}").contains(needle),
                "SR bit {bit:#x} reported as {error}, which does not name {needle}"
            );
            covered |= bit;
        }
        assert_eq!(
            covered, L0_SR_ERRORS,
            "the reported bits and the cleared bits have drifted apart: {:#x} vs {L0_SR_ERRORS:#x}",
            covered
        );
    }

    #[test]
    fn the_erased_word_is_zero_on_this_part_alone() {
        assert_eq!(STM32L0_ERASED_WORD, 0);
        assert_ne!(STM32L0_ERASED_WORD, 0xffff_ffff);
        assert_eq!(STM32L0_PAGE, 32 * 4);
        assert_eq!((L0_PECR, L0_PEKEYR, L0_PRGKEYR, L0_SR), (0x4002_2004, 0x4002_200c, 0x4002_2010, 0x4002_2018));
        assert_eq!(L0_SR_ERRORS, (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 13) | (1 << 16) | (1 << 17));
        assert_eq!(L0_SR_ERRORS.count_ones(), 7, "RM0377 3.5 and RM0367 3.5 both name seven");
        assert_eq!(L0_SR_ERRORS & (L0_SR_BSY | L0_SR_EOP), 0);
        assert_eq!((L0_PECR_PELOCK, L0_PECR_PRGLOCK, L0_PECR_PROG, L0_PECR_ERASE), (1, 2, 8, 0x200));
        assert_eq!((L0_SR_BSY, L0_SR_EOP, L0_SR_WRPERR), (1, 2, 0x100));
        assert_eq!((L0_SR_PGAERR, L0_SR_SIZERR, L0_SR_NOTZEROERR, L0_SR_FWWERR), (0x200, 0x400, 0x1_0000, 0x2_0000));
        assert_eq!(STM32L0_FLASH_BASE, 0x0800_0000);
    }

    /// THE SECOND MANUAL, PINNED SEPARATELY FROM THE FIRST.
    ///
    /// This driver claims two reference manuals, so each states its own literals here rather than
    /// one asserting that the other agrees. If the books ever disagree, these two rows disagree
    /// first.
    ///
    /// Sourced to RM0367 section by section -- 3.7.2 for `FLASH_PECR` and its bits, 3.7.4 and 3.7.5
    /// for the key registers, 3.7.7 for `FLASH_SR`, 3.3.4 for the page and the erased value, and
    /// the memory map for the base. Every value below was read off those pages, not off the
    /// constants it is checking.
    #[test]
    fn rm0367_states_the_same_register_block_as_rm0377() {
        assert_eq!(L0_BASE, 0x4002_2000);
        assert_eq!(L0_PECR, 0x4002_2000 + 0x04);
        assert_eq!(L0_PEKEYR, 0x4002_2000 + 0x0c);
        assert_eq!(L0_PRGKEYR, 0x4002_2000 + 0x10);
        assert_eq!(L0_SR, 0x4002_2000 + 0x18);
        assert_eq!((L0_PEKEY1, L0_PEKEY2), (0x89AB_CDEF, 0x0203_0405));
        assert_eq!((L0_PRGKEY1, L0_PRGKEY2), (0x8C9D_AEBF, 0x1314_1516));
        assert_eq!(L0_PECR_PELOCK, 1 << 0);
        assert_eq!(L0_PECR_PRGLOCK, 1 << 1);
        assert_eq!(L0_PECR_PROG, 1 << 3);
        assert_eq!(L0_PECR_ERASE, 1 << 9);
        assert_eq!(L0_SR_BSY, 1 << 0);
        assert_eq!(L0_SR_EOP, 1 << 1);
        assert_eq!(L0_SR_WRPERR, 1 << 8);
        assert_eq!(L0_SR_PGAERR, 1 << 9);
        assert_eq!(L0_SR_SIZERR, 1 << 10);
        assert_eq!(L0_SR_NOTZEROERR, 1 << 16);
        assert_eq!(L0_SR_FWWERR, 1 << 17);
        assert_eq!(STM32L0_PAGE, 32 * 4);
        assert_eq!(STM32L0_ERASED_WORD, 0);
    }

    /// The reset values RM0367 states for the two registers this driver reads first, checked
    /// against what a NUCLEO-L053R8 actually answered before anything was written to it.
    ///
    /// This is the row that would catch a base address off by a peripheral: a wrong base still reads
    /// SOMETHING, and two registers matching their documented reset values at the documented offsets
    /// is what makes "the block is where the manual says" a measurement rather than an assumption.
    #[test]
    fn the_l053_answered_the_documented_reset_values() {
        let measured_pecr = 0x0000_0007;
        assert_eq!(measured_pecr & L0_PECR_PELOCK, L0_PECR_PELOCK, "a reset part is locked");
        assert_eq!(measured_pecr & L0_PECR_PRGLOCK, L0_PECR_PRGLOCK, "and program memory with it");
        let measured_sr = 0x0000_000c;
        assert_eq!(measured_sr & L0_SR_BSY, 0, "a reset controller is not busy");
        assert_eq!(measured_sr & L0_SR_EOP, 0, "and has completed nothing");
        assert_eq!(measured_sr & L0_SR_ERRORS, 0, "and has latched no error");
    }
}

/// **THE ONE RULE, ASSERTED AT EVERY ONE OF ITS FIVE IMPLEMENTATIONS.**
///
/// A status-register poll answers two different questions ([`FlashWait`]) and this crate answered
/// both with the second one's rule in all five families at once -- the shape where a rule with
/// several implementations gains a new case in none of them. So the discrimination is tested per
/// family and per error bit, not once at whichever site the defect happened to be found on.
///
/// It is a BEHAVIOURAL test rather than a comparison of constants with themselves: each family's
/// poll is driven over a mock probe whose status register reports one latched error, and the two
/// phases are required to disagree about it. Flip either arm of any `phase ==` check and a row here
/// goes red.
#[cfg(test)]
mod flash_wait_phase_tests {
    use super::*;
    use lamella_cmsis_dap::testing::{Mock, echo};
    use lamella_cmsis_dap::{Dap, proto};
    use lamella_probe_core::ArmDap;

    fn ack() -> Vec<u8> {
        echo(proto::cmd::TRANSFER, &[0x01, 0x01])
    }

    fn word(value: u32) -> Vec<u8> {
        let b = value.to_le_bytes();
        vec![proto::cmd::TRANSFER, 0x01, 0x01, b[0], b[1], b[2], b[3]]
    }

    /// One status read reporting `latched`, then the write that clears it.
    fn probe_reporting(latched: u32) -> ArmDap<Dap<Mock>> {
        ArmDap::new(Dap::new(Mock::new(vec![ack(), word(latched), ack(), ack()])))
    }

    /// Every individual error bit a family's status register can latch.
    fn bits_of(mask: u32) -> Vec<u32> {
        (0..32).map(|shift| 1u32 << shift).filter(|bit| mask & bit != 0).collect()
    }

    #[test]
    fn a_stale_error_blocks_no_operation_but_a_fresh_one_fails_its_own() {
        type Poll = fn(&mut ArmDap<Dap<Mock>>, FlashWait) -> Result<(), ProbeError>;
        let families: [(&str, u32, Poll); 6] = [
            ("F0", F0_SR_PGERR | F0_SR_WRPRTERR, f0_wait_idle),
            ("F4/F7", F4_SR_ERRORS, f4_wait_idle),
            ("L0", L0_SR_ERRORS, l0_wait_idle),
            ("C0", c0::C0_SR_ERRORS, c0::c0_wait_idle),
            ("U5", u5::U5_SR_ERRORS, u5::u5_wait_idle),
            ("H7", h7::H7_SR_ERRORS, |target, phase| {
                h7::h7_wait_idle(target, STM32H7_FLASH_BASE, phase)
            }),
        ];

        for (family, mask, poll) in families {
            assert_ne!(mask, 0, "{family} decodes no error bits, so this row proves nothing");
            for bit in bits_of(mask) {
                let mut target = probe_reporting(bit);
                assert!(
                    poll(&mut target, FlashWait::AfterOperation).is_err(),
                    "{family} status bit {bit:#x} must fail the operation that latched it",
                );

                let mut target = probe_reporting(bit);
                assert!(
                    poll(&mut target, FlashWait::BeforeOperation).is_ok(),
                    "{family} status bit {bit:#x} is stale before an operation and must not fail it",
                );
            }
        }
    }

    /// Every flag the F4/F7 poll treats as an error has a sentence, at the position the manuals give
    /// it, and a status of only `BSY` or `EOP` has none.
    #[test]
    fn every_f4_and_f7_error_flag_is_named_where_the_manuals_put_it() {
        assert_eq!(F4_SR_ERRORS, 0b1111_0010);
        for bit in bits_of(F4_SR_ERRORS) {
            assert!(f4_error_text(bit).is_some(), "FLASH_SR bit {bit:#x} must be named");
        }
        assert!(f4_error_text(0).is_none());
        assert!(f4_error_text(SR_BSY | SR_EOP).is_none(), "busy and done are not errors");
        assert!(f4_error_text(1 << 8).is_none());
    }

    /// The measured case, kept as its own row because it is the one that actually happened.
    ///
    /// A NUCLEO-U5A5ZJ-Q read `FLASH_NSSR = 0x00000080` on three consecutive reads before anything
    /// had written to it, and `stlink-flash --part u5` failed its first page erase. The literal is
    /// the value off that board, not a reference to the constant it is testing.
    #[test]
    fn the_u5a5_arrived_holding_pgserr_and_that_must_not_fail_the_next_erase() {
        let measured_nssr = 0x0000_0080;
        let mut target = probe_reporting(measured_nssr);
        assert!(
            u5::u5_wait_idle(&mut target, FlashWait::BeforeOperation).is_ok(),
            "the board this was measured on could not be programmed on a first run",
        );
        let mut target = probe_reporting(measured_nssr);
        assert!(
            u5::u5_wait_idle(&mut target, FlashWait::AfterOperation).is_err(),
            "PGSERR raised BY an operation is still that operation's failure",
        );
    }
}

/// THE FLASH-SIZE REGISTERS, PINNED TO THEIR MANUALS, AND THE ALIGNMENT THAT MAKES THEM AWKWARD.
///
/// Six families, six unrelated addresses, and no pattern to derive one from another -- so each is
/// written out here as a literal against the manual it came from. Three of them are HALFWORD
/// aligned, which is the part a reader is most likely to get wrong twice: once by reading a 32-bit
/// word at an odd-halfword address, and once by taking the wrong half of the aligned word.
#[cfg(test)]
mod flash_size_register_tests {
    use super::*;
    use lamella_cmsis_dap::testing::{Mock, echo};
    use lamella_cmsis_dap::{Dap, proto};
    use lamella_probe_core::ArmDap;

    fn probe_returning(value: u32) -> ArmDap<Dap<Mock>> {
        let b = value.to_le_bytes();
        ArmDap::new(Dap::new(Mock::new(vec![
            echo(proto::cmd::TRANSFER, &[0x01, 0x01]),
            vec![proto::cmd::TRANSFER, 0x01, 0x01, b[0], b[1], b[2], b[3]],
        ])))
    }

    #[test]
    fn each_family_register_is_the_address_its_manual_prints() {
        assert_eq!(STM32F0_FLASH_SIZE_REG, 0x1FFF_F7CC, "RM0091 33.2");
        assert_eq!(STM32F4_FLASH_SIZE_REG, 0x1FFF_7A22, "RM0090 39.2");
        assert_eq!(STM32F7_FLASH_SIZE_REG, 0x1FF0_F442, "RM0385 41.2");
        assert_eq!(STM32H7_FLASH_SIZE_REG, 0x1FF1_E880, "RM0399 64.2");
        assert_eq!(STM32L0_FLASH_SIZE_REG, 0x1FF8_007C, "RM0377 / RM0367 34.1.1");
        assert_eq!(STM32U5_FLASH_SIZE_REG, 0x0BFA_07A0, "RM0456 76.2");

        let all = [
            STM32F0_FLASH_SIZE_REG, STM32F4_FLASH_SIZE_REG, STM32F7_FLASH_SIZE_REG,
            STM32H7_FLASH_SIZE_REG, STM32L0_FLASH_SIZE_REG, STM32U5_FLASH_SIZE_REG,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b, "two families share a flash-size register address");
            }
        }
    }

    /// THE HALVES, AND THEY ARE THE WHOLE REASON THIS IS A FUNCTION.
    ///
    /// The F4 and F7 registers sit at `...22` and `...42`: bit 1 set, so the halfword lives in the
    /// UPPER half of the aligned word below. Reading the lower half there returns whatever precedes
    /// the register -- a plausible number, in kilobytes, about a part that does not exist.
    #[test]
    fn the_upper_and_lower_halfword_cases_do_not_agree() {
        let word = 0x0800_0040;
        let mut lower = probe_returning(word);
        assert_eq!(stm32_flash_size_bytes(&mut lower, STM32L0_FLASH_SIZE_REG).unwrap(), 64 * 1024);
        let mut upper = probe_returning(word);
        assert_eq!(stm32_flash_size_bytes(&mut upper, STM32F4_FLASH_SIZE_REG).unwrap(), 2048 * 1024);

        for register in [STM32F4_FLASH_SIZE_REG, STM32F7_FLASH_SIZE_REG] {
            assert_ne!(register & 2, 0, "{register:#x} is an UPPER-halfword register");
        }
        for register in [STM32F0_FLASH_SIZE_REG, STM32H7_FLASH_SIZE_REG, STM32L0_FLASH_SIZE_REG, STM32U5_FLASH_SIZE_REG] {
            assert_eq!(register & 2, 0, "{register:#x} is a LOWER-halfword register");
        }
        for register in [STM32F4_FLASH_SIZE_REG, STM32F7_FLASH_SIZE_REG] {
            assert_eq!((register & !3) % 4, 0);
        }
    }

    /// The measured parts, so the decode is anchored to silicon and not only to arithmetic.
    #[test]
    fn each_board_decodes_to_what_it_is() {
        let mut l053 = probe_returning(0x038f_0040);
        assert_eq!(stm32_flash_size_bytes(&mut l053, STM32L0_FLASH_SIZE_REG).unwrap(), 64 * 1024);
        let mut u5a5 = probe_returning(0xffff_1000);
        assert_eq!(stm32_flash_size_bytes(&mut u5a5, STM32U5_FLASH_SIZE_REG).unwrap(), 4096 * 1024);
        let mut l011 = probe_returning(0x038f_0010);
        assert_eq!(stm32_flash_size_bytes(&mut l011, STM32L0_FLASH_SIZE_REG).unwrap(), 16 * 1024);
    }

    /// A blank read is refused, because both spellings of it decode as a believable part.
    #[test]
    fn a_blank_register_is_refused_rather_than_believed() {
        let mut zero = probe_returning(0);
        assert!(stm32_flash_size_bytes(&mut zero, STM32L0_FLASH_SIZE_REG).is_err());
        let mut ones = probe_returning(0xffff_ffff);
        assert!(stm32_flash_size_bytes(&mut ones, STM32L0_FLASH_SIZE_REG).is_err(), "0xffff KB is 64 MB");
    }
}

/// The DBGMCU identity decode, pinned to the two manuals rather than to this crate's own constants.
///
/// Every value below is typed out of RM0377 27.4.1 and RM0367 33.4.1 by hand: a test that compares
/// the crate's constants with themselves passes with the `ERASE` bit moved from 9 to 8.
#[cfg(test)]
mod l0_identity_tests {
    use super::*;
    use lamella_cmsis_dap::testing::{Mock, echo};
    use lamella_cmsis_dap::{Dap, proto};
    use lamella_probe_core::ArmDap;

    fn probe_returning(value: u32) -> ArmDap<Dap<Mock>> {
        let b = value.to_le_bytes();
        ArmDap::new(Dap::new(Mock::new(vec![
            echo(proto::cmd::TRANSFER, &[0x01, 0x01]),
            vec![proto::cmd::TRANSFER, 0x01, 0x01, b[0], b[1], b[2], b[3]],
        ])))
    }

    #[test]
    fn the_register_is_the_address_both_manuals_print() {
        assert_eq!(STM32L0_DBGMCU_IDCODE, 0x4001_5800, "RM0377 27.4.1 and RM0367 33.4.1");
        assert_ne!(STM32L0_DBGMCU_IDCODE, 0xE004_2000);
    }

    /// The two spellings of the L0's device ids are one list, checked BOTH WAYS.
    ///
    /// `STM32L0_PARTS` exists so a route can ask every family the same question, and
    /// [`Stm32L0Category::from_dev_id`] exists because the category decides what a program to an
    /// unerased word does. One of them gaining an id without the other is a silent divergence: the
    /// table's direction would route a part the category decode refuses, and the decode's direction
    /// would leave a part the route cannot name.
    #[test]
    fn the_l0_part_table_and_the_category_decode_are_one_list() {
        for (dev_id, what) in STM32L0_PARTS {
            let category = Stm32L0Category::from_dev_id(*dev_id)
                .unwrap_or_else(|| panic!("{dev_id:#05x} is in the part table and not a category"));
            assert!(
                what.contains(category.name()),
                "{dev_id:#05x} decodes to {} and its sentence says {what:?}",
                category.name()
            );
            assert!(what.contains("not this board"), "{what:?} must not read as an identity");
        }
        for dev_id in [0x457u32, 0x425, 0x417, 0x447] {
            assert!(
                STM32L0_PARTS.iter().any(|(id, _)| *id == dev_id),
                "{dev_id:#05x} decodes to a category and has no part-table row"
            );
        }
        assert_eq!(STM32L0_PARTS.len(), 4, "ST numbers four categories: 1, 2, 3 and 5");
    }

    /// The C0's two spellings of its device ids are one list, checked both ways.
    ///
    /// Same reason as the L0's: `STM32C0_PARTS` exists so a route can ask every family the same
    /// question, `Stm32C0Device` exists because the sub-family decides the boundary map, and one
    /// gaining an id without the other is a divergence nothing else would report.
    #[test]
    fn the_c0_part_table_and_the_device_decode_are_one_list() {
        for (dev_id, what) in STM32C0_PARTS {
            assert!(
                Stm32C0Device::from_dev_id(*dev_id).is_some(),
                "{dev_id:#05x} is in the part table and decodes to no sub-family"
            );
            assert!(what.contains("not this board"), "{what:?} must not read as an identity");
        }
        for dev_id in [0x443u32, 0x453, 0x44C, 0x493, 0x44D] {
            assert!(
                Stm32C0Device::from_dev_id(dev_id).is_some(),
                "{dev_id:#05x} is one of the manual's ids and the decode refuses it"
            );
            assert!(
                STM32C0_PARTS.iter().any(|(id, _)| *id == dev_id),
                "{dev_id:#05x} decodes to a sub-family and has no part-table row"
            );
        }
        assert_eq!(STM32C0_PARTS.len(), 5, "RM0490 Table 178 lists five");
    }

    /// Both per-family readers go through [`stm32_dev_id`], so the blank-reading refusal has one
    /// implementation rather than one per family.
    ///
    /// **A SECOND COPY OF THAT REFUSAL IS THE FAILURE THIS PREVENTS**: an all-zero reading decodes
    /// as "no part I recognize", a true statement about a read that never happened, and a family
    /// whose copy of the guard was omitted reports the wrong one of the two.
    #[test]
    fn every_family_reads_its_identity_through_one_decode() {
        let mut blank = probe_returning(0);
        assert!(stm32l0_dev_id(&mut blank).is_err(), "the L0 must refuse a blank reading");
        let mut blank = probe_returning(0);
        assert!(stm32c0_dev_id(&mut blank).is_err(), "the C0 must refuse a blank reading");
        let mut ones = probe_returning(0xffff_ffff);
        assert!(stm32_dev_id(&mut ones, STM32L0_DBGMCU_IDCODE).is_err(), "and an undriven bus");
        let mut c071 = probe_returning(0x1001_6493);
        assert_eq!(stm32c0_dev_id(&mut c071).unwrap().0, 0x493);
    }

    #[test]
    fn each_category_is_the_dev_id_its_manual_lists() {
        assert_eq!(Stm32L0Category::from_dev_id(0x457), Some(Stm32L0Category::One));
        assert_eq!(Stm32L0Category::from_dev_id(0x425), Some(Stm32L0Category::Two));
        assert_eq!(Stm32L0Category::from_dev_id(0x417), Some(Stm32L0Category::Three));
        assert_eq!(Stm32L0Category::from_dev_id(0x447), Some(Stm32L0Category::Five));
        assert_eq!(Stm32L0Category::from_dev_id(0x000), None);
        assert_eq!(Stm32L0Category::from_dev_id(0xfff), None);
        assert_eq!(Stm32L0Category::from_dev_id(0x440), None);
    }

    /// **The consequence of a mistake, not the label**, and it is true of exactly one category.
    #[test]
    fn only_category_three_carries_out_a_program_to_an_unerased_word() {
        assert!(Stm32L0Category::Three.program_to_unerased_word_is_performed(), "RM0367 3.3.4");
        for category in [Stm32L0Category::One, Stm32L0Category::Two, Stm32L0Category::Five] {
            assert!(
                !category.program_to_unerased_word_is_performed(),
                "{} discards the write; only category 3 performs it",
                category.name()
            );
        }
    }

    /// The parts read so far, decoded from the WHOLE word a probe returns rather than from
    /// a device id somebody has already extracted.
    #[test]
    fn each_board_decodes_to_its_category() {
        let mut l073 = probe_returning(0x2008_6447);
        let (dev_id, rev_id) = stm32l0_dev_id(&mut l073).unwrap();
        assert_eq!(dev_id, 0x447);
        assert_eq!(rev_id, 0x2008);
        assert_eq!(Stm32L0Category::from_dev_id(dev_id), Some(Stm32L0Category::Five));

        let mut l053 = probe_returning(0x1038_6417);
        let (dev_id, rev_id) = stm32l0_dev_id(&mut l053).unwrap();
        assert_eq!(dev_id, 0x417);
        assert_eq!(rev_id, 0x1038);
        assert_eq!(Stm32L0Category::from_dev_id(dev_id), Some(Stm32L0Category::Three));
    }

    /// **RM0367's Table 173 does not let a REV_ID stand in for a category**, so nothing here reads
    /// one as though it could. `0x1000` is Rev A in BOTH columns; `0x1008`, `0x1018` and `0x1038`
    /// are category 3 only; `0x2000` and `0x2008` are category 5 only.
    #[test]
    fn the_reserved_nibble_is_not_part_of_the_device_id() {
        let mut probe = probe_returning(0x2008_6447);
        let (dev_id, _) = stm32l0_dev_id(&mut probe).unwrap();
        assert_eq!(dev_id & 0xf000, 0, "DEV_ID is twelve bits, not sixteen");
        assert_eq!(0x2008_6447u32 >> 12 & 0xf, 0b0110, "RM0367 33.4.1: reserved, read 0b0110");
    }

    #[test]
    fn a_blank_reading_is_refused_rather_than_decoded_as_no_category() {
        let mut zero = probe_returning(0);
        assert!(stm32l0_dev_id(&mut zero).is_err(), "0x000 is not a category, it is a failed read");
        let mut ones = probe_returning(0xffff_ffff);
        assert!(stm32l0_dev_id(&mut ones).is_err());
    }
}
