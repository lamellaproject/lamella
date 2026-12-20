//! The first stage: the instructions of a small image that the ROM loads into RAM on a chip whose
//! ROM has no direct boot, and that starts a program in place from the flash, as a direct boot does.
//!
//! The first stage turns interrupts off, and goes on only if the MMU's pages are the size its map is
//! written for. It writes every entry of the MMU: each page of the board's flash maps at the window's
//! base plus the page's flash offset, and every entry past the flash is marked not valid. It then
//! invalidates every cache over the mapped window, and waits until the cache controller says that is
//! done. Last, it checks that the program's first two words both hold the direct-boot word, and
//! jumps to the instruction after them. If a check fails, it stops in a loop. After a power-on boot,
//! the watchdogs that the ROM armed then reset the chip.
//!
//! Every address and value comes from the chip's row ([`FirstStage`]) and from the size of the
//! board's flash. None is a constant of this code.

use alloc::vec::Vec;

use lamella_asm_riscv32::{csr, BranchCond, Encoder, Reg};
use lamella_esp_chip::{Boot, FirstStage};

/// The `mstatus` bit MIE (bit 3): machine-mode interrupts are taken while it is set (the RISC-V
/// privileged architecture, the machine status register).
const MSTATUS_MIE: i32 = 1 << 3;

/// The first stage's instructions for `flash_bytes` of flash, from the facts of `stage` and of the
/// window in `boot`.
pub(crate) fn code(boot: &Boot, stage: &FirstStage, flash_bytes: u32) -> Vec<u8> {
    let mmu = stage.mmu;
    let invalidate = stage.invalidate;
    let pages = flash_bytes / mmu.page_size;
    let (shift, width) = mmu.page_size_field;
    let program = boot.flash_window.base + stage.program_offset;
    let mut e = Encoder::new();
    let stop = e.new_label();

    // Interrupts off, so that no interrupt reaches the ROM's trap vector while the map changes.
    e.li(Reg::T0, MSTATUS_MIE);
    e.csrc(csr::MSTATUS, Reg::T0);

    // Go on only if the MMU's pages are the size the map is written for.
    e.li(Reg::T0, mmu.page_size_register as i32);
    e.lw(Reg::T1, Reg::T0, 0);
    e.srli(Reg::T1, Reg::T1, u32::from(shift));
    e.andi(Reg::T1, Reg::T1, (1 << width) - 1);
    e.li(Reg::T2, mmu.page_size_code as i32);
    e.branch(BranchCond::Ne, Reg::T1, Reg::T2, stop);

    // Every entry: while the entry's number is a page of the flash, the entry maps that flash page,
    // and every later entry is marked not valid. Here t2 counts the entries.
    e.li(Reg::T0, mmu.index as i32);
    e.li(Reg::T1, mmu.content as i32);
    e.li(Reg::T2, 0);
    e.li(Reg::T3, pages as i32);
    e.li(Reg::T4, mmu.entries as i32);
    e.li(Reg::T5, mmu.valid as i32);
    let map = e.new_label();
    let write = e.new_label();
    e.bind_label(map);
    e.sw(Reg::T2, Reg::T0, 0);
    e.li(Reg::T6, 0);
    e.branch(BranchCond::GeU, Reg::T2, Reg::T3, write);
    e.or(Reg::T6, Reg::T5, Reg::T2);
    e.bind_label(write);
    e.sw(Reg::T6, Reg::T1, 0);
    e.addi(Reg::T2, Reg::T2, 1);
    e.branch(BranchCond::LtU, Reg::T2, Reg::T4, map);
    e.fence();

    // Invalidate every cache over the mapped window, then wait until the controller has cleared the
    // start bit and set the done bit.
    store(&mut e, invalidate.map, invalidate.every_cache);
    store(&mut e, invalidate.address, boot.flash_window.base);
    store(&mut e, invalidate.size, pages * mmu.page_size);
    store(&mut e, invalidate.control, invalidate.start);
    let wait = e.new_label();
    e.bind_label(wait);
    e.lw(Reg::T1, Reg::T0, 0);
    e.andi(Reg::T1, Reg::T1, (invalidate.start | invalidate.done) as i32);
    e.li(Reg::T2, invalidate.done as i32);
    e.branch(BranchCond::Ne, Reg::T1, Reg::T2, wait);
    e.fence();

    // The program's two words, read through the map, and then a jump to its first instruction.
    e.li(Reg::T0, program as i32);
    e.lw(Reg::T1, Reg::T0, 0);
    e.lw(Reg::T2, Reg::T0, 4);
    e.li(Reg::T3, stage.magic as i32);
    e.branch(BranchCond::Ne, Reg::T1, Reg::T3, stop);
    e.branch(BranchCond::Ne, Reg::T2, Reg::T3, stop);
    e.jalr(Reg::ZERO, Reg::T0, 8);

    e.bind_label(stop);
    e.j(stop);
    e.finish().expect("a first stage from a row of the chip table assembles").bytes
}

/// Writes `value` to the register at `register`, leaving `t0` holding the register's address.
fn store(e: &mut Encoder, register: u32, value: u32) {
    e.li(Reg::T0, register as i32);
    e.li(Reg::T1, value as i32);
    e.sw(Reg::T1, Reg::T0, 0);
}
