//! The routines the ESP32-C6 firmware runs from its RAM to write its own flash: the flash route's own
//! transfer routine and page program routine, taken word for word from their generators, then the
//! store's entry, which calls them.
//!
//! The firmware runs in place from the flash, through the cache. While the flash pins are switched to
//! GPIO, or while the flash is busy with an erase or a program, a fetch or a load from the flash would
//! read garbage. So the entry does a whole erase or program from RAM and calls nothing outside the
//! block:
//! 1. it saves the flash pins' IO MUX, output selection, output and output enable registers;
//! 2. it switches the pins to GPIO, in the order the flash route's session does, and checks that each
//!    took it;
//! 3. it erases whole sectors, each after Write Enable and a status read that shows the latch set,
//!    and reads the status until BUSY and the latch are both clear; or it runs a run of page programs
//!    through the page program routine;
//! 4. it puts the pins back as it found them, in the order the session's finish does;
//! 5. it invalidates the cache over the whole flash window, so that the firmware reads the new bytes
//!    through the cache at once and no line that the cache filled from the flash while the pins were
//!    switched survives, and waits for the cache controller to finish each invalidate. An invalidate
//!    of an address range drops only the lines that are not locked (the ESP32-C6 manual's 5.3.3.3),
//!    so this holds while no line of the window is locked.
//!
//! Its caller turns interrupts off around the call, places the block and every buffer it names in RAM,
//! and stages a program's page records while the pins still belong to the flash controller.
//!
//! The block uses the RV32I base set alone, as the flash route's routines do.

use lamella_asm_riscv32::{BranchCond, Encoder, Reg};
use lamella_esp_chip::{CacheInvalidate, FlashPins, PinBit};
use lamella_esp_usb_jtag::flash::{
    PAGE_PROGRAM, PAGE_SIZE, READ_STATUS_1, SECTOR_ERASE, SECTOR_SIZE, STATUS_BUSY, STATUS_WEL, WRITE_ENABLE,
    page_program_routine, transfer_routine,
};

/// The ESP32-C6's cache invalidate: the cache controller's sync registers, of which the ESP32-C6
/// manual describes the operation (5.3.3.3) but not the registers. Bit 0 of the control register
/// starts an invalidate and reads 1 until it ends, bit 4 reads 1 once it is done, and the caches
/// register's bit 4 names the L1 cache, the one cache that holds the flash's bytes.
pub const ESP32_C6_INVALIDATE: CacheInvalidate = CacheInvalidate {
    control: 0x600C_8098,
    map: 0x600C_809C,
    address: 0x600C_80A0,
    size: 0x600C_80A4,
    every_cache: 0x10,
    start: 1,
    done: 1 << 4,
};

/// Where the ESP32-C6's ROM maps the flash for a firmware it boots directly: flash offset `k` at
/// `0x4200_0000 + k`.
pub const ESP32_C6_WINDOW: u32 = 0x4200_0000;

/// How many bytes the ESP32-C6's cache window for the flash spans: 16 MiB, from `0x4200_0000` to
/// `0x42FF_FFFF` (the ESP32-C6 manual's 5.3.3.1).
pub const ESP32_C6_WINDOW_LEN: u32 = 0x100_0000;

/// The entry's operations, in `a0`: erase whole sectors, or run staged page programs.
pub const ERASE: u32 = 0;
pub const PROGRAM: u32 = 1;

/// Why the entry stopped, in bits 7:0 of what it returns. Bits 15:8 hold Status Register-1 as it last
/// read it, and bits 31:16 how many sectors or pages the flash carried out.
pub const DONE: u32 = 0;
/// A flash pin did not take the GPIO function: nothing was sent to the flash.
pub const PINS_REFUSED: u32 = 1;
/// Write Enable was not taken before a command.
pub const NOT_ENABLED: u32 = 2;
/// The flash still showed BUSY or the latch after the status reads a command may take.
pub const UNFINISHED: u32 = 3;
/// The cache controller did not finish the invalidate.
pub const INVALIDATE_UNFINISHED: u32 = 4;
/// The operation in `a0` is neither [`ERASE`] nor [`PROGRAM`]: nothing was touched.
pub const UNKNOWN_OPERATION: u32 = 5;

/// The bytes of a staged page program: the Page Program opcode, three address bytes, most significant
/// first, then a whole page, padded with FFh, which leaves the erased bits as they are. It is the
/// record the page program routine takes.
pub const PAGE_RECORD: usize = 4 + PAGE_SIZE as usize;

/// The bytes of the scratch area the entry's caller gives it, word-aligned, in RAM.
pub const SCRATCH_LEN: u32 = 0x68;

/// Where the entry keeps, in its scratch area, each flash pin's IO MUX and output selection
/// registers, in [`FlashPins::all`]'s order; then each group's output and output enable registers;
/// then the run scratch the page program routine takes (Write Enable's and Read Status Register-1's
/// command bytes, and at [`RUN_STATUS`] the status byte a read receives); then a staged Sector Erase;
/// then how many status reads the command in progress has left; then, at [`INVALIDATE_READS`], its
/// two counts of control reads.
const SAVED_IO_MUX: i32 = 0x00;
const SAVED_OUT_SEL: i32 = 0x18;
const SAVED_GROUPS: i32 = 0x30;
const RUN: i32 = 0x50;
const RUN_STATUS: i32 = RUN + 4;
const ERASE_COMMAND: i32 = 0x58;
const POLLS_LEFT: i32 = 0x5C;
/// The most groups of the GPIO matrix's registers the flash pins may lie in.
const MAX_GROUPS: usize = 4;
/// The entry's 64-byte frame: the return address at 0, the twelve saved registers from 4, and in its
/// last two words the scratch area's address and the span's end while the page program routine runs.
const FRAME_SCRATCH: i32 = 56;
const FRAME_END: i32 = 60;

/// How many times the entry reads the cache controller's control register before it gives up on
/// an invalidate.
pub const INVALIDATE_POLLS: u32 = 0x1_0000;

/// Where the entry leaves, in its scratch area, two words: how many reads of the cache controller's
/// control register each of the window's two invalidates took. A word holds 1 when its invalidate
/// had ended at the first read, `INVALIDATE_POLLS + 1` when none of its reads showed it ended, and 0
/// when it did not start. A call that returns [`UNKNOWN_OPERATION`] reaches no invalidate and leaves
/// both words as they were.
pub const INVALIDATE_READS: u32 = 0x60;

/// The most bytes one invalidate covers: the size register's field holds 24 bits.
const INVALIDATE_SIZE_MAX: u32 = 0xFF_FFFF;

/// `IO_MUX_GPIOn_MCU_SEL`, a pin's function, in bits 14:12, where function 1 is the GPIO, and
/// `IO_MUX_GPIOn_FUN_IE`, its input enabled, in bit 9 (the ESP32-C6 manual's Register 7.20).
const MCU_SEL_SHIFT: u32 = 12;
const MCU_SEL_MASK: u32 = 0x7 << MCU_SEL_SHIFT;
const FUNCTION_GPIO: u32 = 1;
const FUN_IE: u32 = 1 << 9;

/// The store's routines as one block of words for RAM: the flash route's transfer routine from the
/// block's start, its page program routine at [`StoreRoutines::page_program`], and the store's entry at
/// [`StoreRoutines::entry`], each in bytes from the block's start.
pub struct StoreRoutines {
    /// The block.
    pub words: Vec<u32>,
    /// Where the page program routine starts.
    pub page_program: u32,
    /// Where the entry starts. Its caller calls it as
    /// `fn(operation, offset, len, data, scratch, polls) -> u32`:
    /// - [`ERASE`]: erases the `len` bytes of whole sectors from flash offset `offset`; `data` is unused;
    /// - [`PROGRAM`]: runs the `len / 256` page records ([`PAGE_RECORD`]) staged from `data`, for the
    ///   pages from `offset`;
    /// - [`SCRATCH_LEN`] bytes of RAM at `scratch`;
    /// - at most `polls` status reads after each erase or page program, at least one.
    ///
    /// It then invalidates the cache over the whole window, in one or two invalidates, and leaves at
    /// [`INVALIDATE_READS`] in the scratch area how many reads of the control register each took. It
    /// uses 64 bytes of its caller's stack, keeps every saved register as it found it, and returns as
    /// [`DONE`] and the codes after it say.
    pub entry: u32,
}

/// The block for the flash `pins` name, the cache `invalidate` names, and the cache window of
/// `window_len` bytes from `window` that the flash is mapped at.
///
/// # Errors
/// When a flash pin lies past the layout's groups, the pins lie in more than four groups, the window
/// does not split into one or two invalidates of one size, or a generator or the encoder refuses a
/// routine.
pub fn store_routines(
    pins: &FlashPins,
    invalidate: &CacheInvalidate,
    window: u32,
    window_len: u32,
) -> Result<StoreRoutines, String> {
    let all = pins.all();
    let groups = by_group(pins, &all)?;
    if groups.len() > MAX_GROUPS {
        return Err(String::from("the flash pins lie in more groups than the store's entry saves"));
    }
    let parts = invalidate_parts(window, window_len)?;
    let transfer_words = transfer_routine(pins).map_err(|e| format!("the transfer routine: {e}"))?;
    let program_words = page_program_routine().map_err(|e| format!("the page program routine: {e}"))?;
    let (operation, at, end, data, scratch, polls) = (x(8), x(9), x(18), x(19), x(20), x(21));
    let (transfer, program, carried, status, code, offset) = (x(22), x(23), x(24), x(25), x(26), x(27));
    let (t0, t1, t2, t3) = (Reg::T0, Reg::T1, Reg::T2, x(28));

    let mut e = Encoder::new();
    let transfer_at = e.new_label();
    let program_at = e.new_label();
    e.bind_label(transfer_at);
    for word in &transfer_words {
        e.emit_word(*word);
    }
    e.bind_label(program_at);
    for word in &program_words {
        e.emit_word(*word);
    }
    let entry = 4 * (transfer_words.len() + program_words.len()) as u32;
    let next_sector = e.new_label();
    let poll = e.new_label();
    let sector_done = e.new_label();
    let programmed = e.new_label();
    let restore = e.new_label();
    let invalidated = e.new_label();
    let known = e.new_label();
    let finish = e.new_label();

    // Save the return address and every saved register: the page program routine keeps its state in
    // saved registers and puts none back.
    e.addi(Reg::SP, Reg::SP, -64);
    e.sw(Reg::RA, Reg::SP, 0);
    for (slot, register) in (1i32..).zip(saved_registers()) {
        e.sw(x(register), Reg::SP, 4 * slot);
    }
    for (register, argument) in [operation, offset, end, data, scratch, polls].into_iter().zip(10u8..) {
        e.mv(register, x(argument));
    }
    e.add(end, offset, end);
    e.li(carried, 0);
    e.li(status, 0);
    e.li(code, UNKNOWN_OPERATION as i32);
    e.li(t0, ERASE as i32);
    e.branch(BranchCond::Eq, operation, t0, known);
    e.li(t0, PROGRAM as i32);
    e.branch(BranchCond::Ne, operation, t0, finish);
    e.bind_label(known);
    e.la(transfer, transfer_at);
    e.la(program, program_at);
    e.li(t0, i32::from(WRITE_ENABLE) | (i32::from(READ_STATUS_1) << 8));
    e.sw(t0, scratch, RUN);

    // Save the pins' registers.
    for (index, pin) in (0i32..).zip(all) {
        e.li(t0, pins.io_mux_register(pin) as i32);
        e.lw(t1, t0, 0);
        e.sw(t1, scratch, SAVED_IO_MUX + 4 * index);
        e.li(t0, pins.out_sel_register(pin) as i32);
        e.lw(t1, t0, 0);
        e.sw(t1, scratch, SAVED_OUT_SEL + 4 * index);
    }
    for (index, (group, _)) in (0i32..).zip(&groups) {
        e.li(t0, group.out as i32);
        e.lw(t1, t0, 0);
        e.sw(t1, scratch, SAVED_GROUPS + 8 * index);
        e.li(t0, group.enable as i32);
        e.lw(t1, t0, 0);
        e.sw(t1, scratch, SAVED_GROUPS + 8 * index + 4);
    }

    // Switch them to GPIO, in the order a session does: the flash deselected before the IO MUX hands
    // the pins to the GPIO matrix.
    let layout = pins.layout;
    let write = |e: &mut Encoder, register: u32, value: u32| {
        e.li(t0, register as i32);
        e.li(t1, value as i32);
        e.sw(t1, t0, 0);
    };
    for (group, bits) in by_group(pins, &[pins.cs, pins.wp, pins.hd])? {
        write(&mut e, group.out_set(), bits);
    }
    for (group, bits) in by_group(pins, &[pins.clk, pins.d])? {
        write(&mut e, group.out_clear(), bits);
    }
    for pin in pins.outputs() {
        write(&mut e, pins.out_sel_register(pin), layout.simple_output | layout.enable_select);
    }
    write(&mut e, pins.out_sel_register(pins.q), layout.simple_output);
    for (group, bits) in by_group(pins, &[pins.q])? {
        write(&mut e, group.enable_clear(), bits);
    }
    for (group, bits) in by_group(pins, &pins.outputs())? {
        write(&mut e, group.enable_set(), bits);
    }
    for (index, pin) in (0i32..).zip(all) {
        let input = if pin == pins.q { FUN_IE } else { 0 };
        e.lw(t1, scratch, SAVED_IO_MUX + 4 * index);
        e.li(t2, !MCU_SEL_MASK as i32);
        e.and(t1, t1, t2);
        e.li(t2, ((FUNCTION_GPIO << MCU_SEL_SHIFT) | input) as i32);
        e.or(t1, t1, t2);
        e.li(t0, pins.io_mux_register(pin) as i32);
        e.sw(t1, t0, 0);
    }
    e.li(code, PINS_REFUSED as i32);
    for pin in all {
        e.li(t0, pins.io_mux_register(pin) as i32);
        e.lw(t1, t0, 0);
        e.srli(t1, t1, MCU_SEL_SHIFT);
        e.andi(t1, t1, 0x7);
        e.li(t2, FUNCTION_GPIO as i32);
        e.branch(BranchCond::Ne, t1, t2, restore);
    }
    e.li(code, DONE as i32);
    e.mv(at, offset);
    e.li(t0, PROGRAM as i32);
    e.branch(BranchCond::Eq, operation, t0, programmed);

    // Each sector: Write Enable, a status read showing the latch set and the flash ready, the Sector
    // Erase, then status reads until BUSY and the latch are both clear.
    let call = |e: &mut Encoder, tx: i32, tx_len: i32, rx_len: i32| {
        e.addi(Reg::A0, scratch, tx);
        e.li(Reg::A1, tx_len);
        e.addi(x(12), scratch, RUN_STATUS);
        e.li(x(13), rx_len);
        e.jalr(Reg::RA, transfer, 0);
    };
    e.bind_label(next_sector);
    e.branch(BranchCond::GeU, at, end, restore);
    e.li(t0, i32::from(SECTOR_ERASE));
    e.sb(t0, scratch, ERASE_COMMAND);
    e.srli(t0, at, 16);
    e.sb(t0, scratch, ERASE_COMMAND + 1);
    e.srli(t0, at, 8);
    e.sb(t0, scratch, ERASE_COMMAND + 2);
    e.sb(at, scratch, ERASE_COMMAND + 3);
    call(&mut e, RUN, 1, 0);
    call(&mut e, RUN + 1, 1, 1);
    e.lbu(status, scratch, RUN_STATUS);
    e.andi(t0, status, i32::from(STATUS_WEL | STATUS_BUSY));
    e.li(t1, i32::from(STATUS_WEL));
    e.li(code, NOT_ENABLED as i32);
    e.branch(BranchCond::Ne, t0, t1, restore);
    call(&mut e, ERASE_COMMAND, 4, 0);
    e.sw(polls, scratch, POLLS_LEFT);
    e.bind_label(poll);
    call(&mut e, RUN + 1, 1, 1);
    e.lbu(status, scratch, RUN_STATUS);
    e.andi(t0, status, i32::from(STATUS_BUSY | STATUS_WEL));
    e.branch(BranchCond::Eq, t0, Reg::ZERO, sector_done);
    e.lw(t0, scratch, POLLS_LEFT);
    e.addi(t0, t0, -1);
    e.sw(t0, scratch, POLLS_LEFT);
    e.li(code, UNFINISHED as i32);
    e.branch(BranchCond::Eq, t0, Reg::ZERO, restore);
    e.j(poll);
    e.bind_label(sector_done);
    e.li(code, DONE as i32);
    e.addi(carried, carried, 1);
    e.li(t0, SECTOR_SIZE as i32);
    e.add(at, at, t0);
    e.j(next_sector);

    // A run of page programs: the page program routine takes the records, their count, the run's
    // scratch, the status reads a page may take and the transfer routine, and returns the pages
    // carried out in bits 15:0, Status Register-1 in bits 23:16 and why it stopped in bits 31:24:
    // every page done, Write Enable not taken, or a page still busy.
    // The routine keeps its state in s0, s1 and s2 to s9 and puts none back, so the scratch area's
    // address and the span's end wait in the frame's last two words; s10 and s11 keep the code and the
    // offset.
    e.bind_label(programmed);
    e.sw(scratch, Reg::SP, FRAME_SCRATCH);
    e.sw(end, Reg::SP, FRAME_END);
    e.mv(Reg::A0, data);
    e.sub(Reg::A1, end, offset);
    e.srli(Reg::A1, Reg::A1, PAGE_SIZE.trailing_zeros());
    e.addi(x(12), scratch, RUN);
    e.mv(x(13), polls);
    e.mv(x(14), transfer);
    e.jalr(Reg::RA, program, 0);
    e.lw(scratch, Reg::SP, FRAME_SCRATCH);
    e.lw(end, Reg::SP, FRAME_END);
    e.li(t0, 0xFFFF);
    e.and(carried, Reg::A0, t0);
    e.srli(status, Reg::A0, 16);
    e.andi(status, status, 0xFF);
    e.srli(t1, Reg::A0, 24);
    e.li(code, DONE as i32);
    e.branch(BranchCond::Eq, t1, Reg::ZERO, restore);
    e.addi(code, t1, 1);

    // Put the pins back as they were, in the order a session's finish does.
    e.bind_label(restore);
    for (index, pin) in (0i32..).zip(all) {
        e.lw(t1, scratch, SAVED_IO_MUX + 4 * index);
        e.li(t0, pins.io_mux_register(pin) as i32);
        e.sw(t1, t0, 0);
    }
    for (index, pin) in (0i32..).zip(all) {
        e.lw(t1, scratch, SAVED_OUT_SEL + 4 * index);
        e.li(t0, pins.out_sel_register(pin) as i32);
        e.sw(t1, t0, 0);
    }
    for (offset_in_group, set_clear) in [(4, true), (0, false)] {
        for (index, (group, ours)) in (0i32..).zip(&groups) {
            let (set, clear) = if set_clear { (group.enable_set(), group.enable_clear()) } else { (group.out_set(), group.out_clear()) };
            e.lw(t1, scratch, SAVED_GROUPS + 8 * index + offset_in_group);
            e.li(t2, *ours as i32);
            e.and(t3, t1, t2);
            e.li(t0, set as i32);
            e.sw(t3, t0, 0);
            e.xori(t1, t1, -1);
            e.and(t3, t1, t2);
            e.li(t0, clear as i32);
            e.sw(t3, t0, 0);
        }
    }

    // Invalidate the whole window, part by part, so that no line the cache filled from the flash while
    // the pins were switched survives, whatever began the fill: a fetch the hart started before the
    // call into RAM, or the cache's own preload. Only a line that is not locked is dropped (the
    // ESP32-C6 manual's 5.3.3.3). Each part waits until the controller has cleared the start bit and
    // set done, and leaves its count of control reads in the scratch area. A part that does not end
    // stops the parts after it, because a new invalidate must not start while one runs.
    e.sw(Reg::ZERO, scratch, INVALIDATE_READS as i32);
    e.sw(Reg::ZERO, scratch, INVALIDATE_READS as i32 + 4);
    for (index, (address, size)) in (0i32..).zip(parts) {
        let wait = e.new_label();
        let again = e.new_label();
        let counted = e.new_label();
        let ended = e.new_label();
        e.li(t0, invalidate.map as i32);
        e.li(t1, invalidate.every_cache as i32);
        e.sw(t1, t0, 0);
        e.li(t0, invalidate.address as i32);
        e.li(t1, address as i32);
        e.sw(t1, t0, 0);
        e.li(t0, invalidate.size as i32);
        e.li(t1, size as i32);
        e.sw(t1, t0, 0);
        e.li(t0, invalidate.control as i32);
        e.li(t1, invalidate.start as i32);
        e.sw(t1, t0, 0);
        e.li(t2, INVALIDATE_POLLS as i32);
        e.bind_label(wait);
        e.lw(t1, t0, 0);
        e.li(t3, invalidate.start as i32);
        e.and(t3, t1, t3);
        e.branch(BranchCond::Ne, t3, Reg::ZERO, again);
        e.li(t3, invalidate.done as i32);
        e.and(t3, t1, t3);
        e.branch(BranchCond::Ne, t3, Reg::ZERO, counted);
        e.bind_label(again);
        e.addi(t2, t2, -1);
        e.branch(BranchCond::Ne, t2, Reg::ZERO, wait);
        // The reads it took are the reads allowed, less those left, plus one. When none of them showed
        // the invalidate ended, none are left, and the count is one more than the reads allowed.
        e.bind_label(counted);
        e.li(t3, INVALIDATE_POLLS as i32 + 1);
        e.sub(t3, t3, t2);
        e.sw(t3, scratch, INVALIDATE_READS as i32 + 4 * index);
        e.branch(BranchCond::Ne, t2, Reg::ZERO, ended);
        e.branch(BranchCond::Ne, code, Reg::ZERO, invalidated);
        e.li(code, INVALIDATE_UNFINISHED as i32);
        e.j(invalidated);
        e.bind_label(ended);
    }
    e.bind_label(invalidated);

    // The result, then the saved registers back.
    e.bind_label(finish);
    e.andi(t0, status, 0xFF);
    e.slli(t0, t0, 8);
    e.or(Reg::A0, code, t0);
    e.slli(t0, carried, 16);
    e.or(Reg::A0, Reg::A0, t0);
    e.lw(Reg::RA, Reg::SP, 0);
    for (slot, register) in (1i32..).zip(saved_registers()) {
        e.lw(x(register), Reg::SP, 4 * slot);
    }
    e.addi(Reg::SP, Reg::SP, 64);
    e.ret();

    let image = e.finish().map_err(|error| format!("encoding the store's entry: {error:?}"))?;
    let words = image.bytes.chunks_exact(4).map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]])).collect();
    Ok(StoreRoutines { words, page_program: 4 * transfer_words.len() as u32, entry })
}

/// The page records for `data`, programmed from flash offset `offset`, one for each page `data`
/// touches, each padded with FFh outside the bytes it carries.
pub fn page_records(offset: u32, data: &[u8]) -> Vec<[u8; PAGE_RECORD]> {
    let page = PAGE_SIZE as usize;
    let first = offset as usize / page * page;
    let end = offset as usize + data.len();
    (first..end)
        .step_by(page)
        .map(|start| {
            let mut record = [0xFF; PAGE_RECORD];
            record[0] = PAGE_PROGRAM;
            record[1..4].copy_from_slice(&[(start >> 16) as u8, (start >> 8) as u8, start as u8]);
            for (index, slot) in record[4..].iter_mut().enumerate() {
                let at = start + index;
                if at >= offset as usize && at < end {
                    *slot = data[at - offset as usize];
                }
            }
            record
        })
        .collect()
}

/// The window as the parts the entry invalidates one after another, each as (address, size): as few
/// as the size register allows, all of one size, from the window's base. The scratch area has room to
/// count the reads of two.
fn invalidate_parts(window: u32, window_len: u32) -> Result<Vec<(u32, u32)>, String> {
    let count = window_len.div_ceil(INVALIDATE_SIZE_MAX);
    if count == 0 || count > 2 || !window_len.is_multiple_of(count) {
        return Err(format!("a window of {window_len:#x} bytes does not split into one or two invalidates of one size"));
    }
    let size = window_len / count;
    Ok((0..count).map(|part| (window + part * size, size)).collect())
}

/// The saved registers the entry saves and puts back: `s0` and `s1`, then `s2` to `s11`.
fn saved_registers() -> impl Iterator<Item = u8> {
    (8u8..=9).chain(18u8..=27)
}

/// A register by its number.
fn x(number: u8) -> Reg {
    Reg::new(number).expect("a register number below 32")
}

/// The pins of `of`, by the group of the GPIO matrix's registers each lies in, with the bits of its
/// pins: a set or clear write of a group's bits changes only those pins.
fn by_group(pins: &FlashPins, of: &[u8]) -> Result<Vec<(PinBit, u32)>, String> {
    let mut groups: Vec<(PinBit, u32)> = Vec::new();
    for &pin in of {
        let bit = pins.bit(pin).ok_or_else(|| format!("flash pin {pin} lies past the layout's groups"))?;
        match groups.iter_mut().find(|(group, _)| group.out == bit.out) {
            Some((_, bits)) => *bits |= bit.mask(),
            None => groups.push((bit, bit.mask())),
        }
    }
    Ok(groups)
}
