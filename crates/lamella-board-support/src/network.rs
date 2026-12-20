//! The Wi-Fi of a compiled program, on a board whose radio is wired as it is on the Raspberry Pi Pico
//! 2 W: the board as the radio's crate asks for it (`lamella_wifi_rp2350::Board`).
//!
//! The image of a program that uses the network calls [`start`] before the program and [`end`] after
//! it. Neither waits for the radio or for a network: the program starts at once, and the radio comes
//! up beside it.
//!
//! The network is the one that the board stores, which `lamella wifi set` writes. Nothing here writes
//! it, changes it or tells its name.

extern crate alloc;

use alloc::boxed::Box;

use lamella_wifi_rp2350::record::{PAGE, RecordStore};
use lamella_wifi_rp2350::{Board, NetBackend};

#[cfg(feature = "board-pimoroni-pico-lipo-2-xl-w")]
use crate::boards::pimoroni_pico_lipo_2_xl_w::{BOARD, STORED_SETTINGS};
#[cfg(feature = "board-pimoroni-pico-plus-2-w")]
use crate::boards::pimoroni_pico_plus_2_w::{BOARD, STORED_SETTINGS};
#[cfg(feature = "board-raspberrypi-pico-2-w")]
use crate::boards::raspberrypi_pico_2_w::{BOARD, STORED_SETTINGS};
use crate::registers::{Mmio, Registers};
use crate::rp2350::{self, StoredSettings};

#[cfg(not(any(
    feature = "board-pimoroni-pico-lipo-2-xl-w",
    feature = "board-pimoroni-pico-plus-2-w",
    feature = "board-raspberrypi-pico-2-w",
)))]
compile_error!("`wifi` needs a board with a radio: the Pico 2 W, the Pico Plus 2 W or the Pico LiPo 2 XL W");

#[allow(dead_code)]
#[path = "../../../csp/rp2350/rust/rp2350_instances.rs"]
mod instances;
#[allow(dead_code)]
#[path = "../../lamella-serve-core/src/rp2350_trng.rs"]
mod trng;

/// Starts the radio for a program and answers the program's network, or `None` if the board has none
/// to give.
///
/// The radio is off until then, because the board's startup takes its power away
/// ([`rp2350::power_radio_off`]). What the stored network says about a program's start is applied here:
/// the board joins it by itself, or the radio stays off.
///
/// The bus to the radio runs on clk_sys, so a board whose clk_sys is not on its PLL has no network
/// ([`rp2350::clk_sys_hz`]).
///
/// Call it once, before the program's first instruction, with the allocator ready.
#[allow(unsafe_code)]
#[must_use]
pub fn start() -> Option<Box<dyn NetBackend>> {
    let clk_sys_hz = rp2350::clk_sys_hz(&BOARD, &mut registers())?;
    let board = Board { clk_sys_hz, now_us, now_ms, fill_random: random, records: Box::new(Stored) };
    // SAFETY: the startup calls this before any thread of the program runs, and no interrupt uses the
    // radio's crate. No network of an earlier program is alive, because an image runs one program.
    unsafe {
        lamella_wifi_rp2350::program_start(board);
        lamella_wifi_rp2350::program_network(0)
    }
}

/// Leaves the network and turns the radio off, once the program has ended and its network is dropped.
/// It takes a quarter of a second at most.
#[allow(unsafe_code)]
pub fn end() {
    // SAFETY: as in `start`: the program's threads have ended, and its network is dropped.
    unsafe { lamella_wifi_rp2350::program_end(&mut || {}) };
}

/// The board's clock in milliseconds, which the program's `Thread.Sleep` reads too.
#[must_use]
pub fn now_ms() -> u64 {
    crate::seams::lamella_board_now_ms()
}

fn now_us() -> u64 {
    rp2350::now_us(&mut registers())
}

/// The part's own registers.
fn registers() -> Mmio {
    #[allow(unsafe_code)]
    unsafe {
        Mmio::new()
    }
}

/// Fills `buffer` from the chip's random number generator, and answers whether it did. The radio, the network's stack and a TLS
/// engine take their random numbers here.
#[must_use]
pub fn random(buffer: &mut [u8]) -> bool {
    let generator = instances::TRNG_BASE as usize;
    let mut registers = registers();
    trng::start(
        &mut registers,
        instances::RESETS_BASE as usize,
        instances::RESETS_CLR_BASE as usize,
        instances::TRNG_RESET_MASK,
        generator,
    ) && trng::fill(&mut registers, generator, buffer, &mut now_ms)
}

impl trng::Registers for Mmio {
    fn read(&mut self, address: usize) -> u32 {
        Registers::read(self, address as u32)
    }

    fn write(&mut self, address: usize, value: u32) {
        Registers::write(self, address as u32, value);
    }
}

/// The board's stored network, as its flash holds it. It is read and never written: a program that
/// stores a network of its own gets the answer that the board did not take it.
struct Stored;

impl RecordStore for Stored {
    #[allow(unsafe_code)]
    fn read(&self, slot: usize) -> &[u8] {
        let address = STORED_SETTINGS.address(slot as u32) as usize;
        // SAFETY: each slot is a whole sector of the board's flash, which the part maps for reading at
        // this address, and nothing in the image writes it.
        unsafe { core::slice::from_raw_parts(address as *const u8, StoredSettings::SLOT_BYTES as usize) }
    }

    fn erase(&mut self, _slot: usize) -> bool {
        false
    }

    fn program(&mut self, _slot: usize, _offset: usize, _page: &[u8; PAGE]) -> bool {
        false
    }
}
