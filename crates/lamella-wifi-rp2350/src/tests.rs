//! What a program's start does to the radio, and where the numbers and the bytes go, on a computer. No
//! test here runs the radio's driver, because its registers exist only on the board.
#![allow(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};
use std::boxed::Box;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::vec;
use std::vec::Vec;

use lamella_net_core::wifi::{BootConnection, Reconnection, security};
use lamella_wifi_cyw4343x_smoltcp::controller::RadioState;

use super::record::{PAGE, Record, RecordStore};
use super::*;

/// The crate serves one board, so its statics are one for the whole process. The tests take turns, and
/// each begins with a board that was just reset.
static TURN: Mutex<()> = Mutex::new(());

/// How many bytes each request for random numbers asked for, in order.
static ASKED_FOR: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn after_a_reset() -> MutexGuard<'static, ()> {
    let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    unsafe {
        ASKED = false;
        RADIO = None;
        FILL_RANDOM = None;
    }
    ASKED_FOR.lock().unwrap_or_else(PoisonError::into_inner).clear();
    turn
}

/// A clock that moves by a microsecond each time somebody reads it.
fn running() -> u64 {
    static TIME: AtomicU64 = AtomicU64::new(1);
    TIME.fetch_add(1, Ordering::Relaxed)
}

fn stopped() -> u64 {
    7
}

/// A generator that gives 1, 2, 3 and so on, and keeps a list of what it was asked for.
fn counting(buffer: &mut [u8]) -> bool {
    ASKED_FOR.lock().unwrap_or_else(PoisonError::into_inner).push(buffer.len());
    for (byte, value) in buffer.iter_mut().zip(1u8..) {
        *byte = value;
    }
    true
}

/// A generator that leaves something in the buffer and then says that it failed.
fn failing(buffer: &mut [u8]) -> bool {
    buffer.fill(0xA5);
    false
}

fn zeros(buffer: &mut [u8]) -> bool {
    buffer.fill(0);
    true
}

/// A board's settings: two erase units of its flash, in memory.
struct Settings([[u8; 4096]; 2]);

impl Settings {
    fn erased() -> Self {
        Settings([[0xFF; 4096]; 2])
    }

    /// The settings of a board that stores a network, with what it does at a program's start.
    fn with_network(boot: BootConnection) -> Self {
        let mut settings = Self::erased();
        let network = Record::new(b"a network", b"its password", security::WPA2, Reconnection::Automatic, boot);
        record::store(&mut settings, &network.expect("the network's values are within their bounds"));
        assert!(record::peek(&settings).is_some(), "the settings hold the network");
        settings
    }
}

impl RecordStore for Settings {
    fn read(&self, slot: usize) -> &[u8] {
        &self.0[slot]
    }

    fn erase(&mut self, slot: usize) -> bool {
        self.0[slot].fill(0xFF);
        true
    }

    fn program(&mut self, slot: usize, offset: usize, page: &[u8; PAGE]) -> bool {
        self.0[slot][offset..offset + PAGE].copy_from_slice(page);
        true
    }
}

fn board(now_us: fn() -> u64, settings: Settings) -> Board {
    Board { clk_sys_hz: 150_000_000, now_us, now_ms: running, fill_random: counting, records: Box::new(settings) }
}

/// What the radio is doing, or `None` without one.
fn radio_state() -> Option<RadioState> {
    unsafe { (*addr_of!(RADIO)).as_ref() }.map(|radio| radio.controller.radio_state())
}

fn asked_for() -> Vec<usize> {
    ASKED_FOR.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// A board that stores no network starts a program with its radio off, and the program has its network
/// stack all the same: it can join a network by name later.
#[test]
fn a_board_that_stores_no_network_starts_a_program_with_the_radio_off() {
    let _turn = after_a_reset();
    unsafe { program_start(board(running, Settings::erased())) };
    assert_eq!(radio_state(), Some(RadioState::Off));
    assert_eq!(asked_for(), vec![], "a radio that is off needs no random number");
    assert!(unsafe { program_network(0) }.is_some());
    assert_eq!(asked_for(), vec![8], "the stack's seed");
    unsafe { program_end(&mut || {}) };
    assert_eq!(radio_state(), Some(RadioState::Off));
}

/// A board that joins its stored network by itself starts its radio with the program.
#[test]
fn a_stored_network_that_the_board_joins_by_itself_starts_the_radio() {
    let _turn = after_a_reset();
    unsafe { program_start(board(running, Settings::with_network(BootConnection::Background))) };
    assert_eq!(radio_state(), Some(RadioState::Starting));
    assert_eq!(asked_for(), vec![4], "the radio's driver gets one word from the chip's generator");
}

/// A stored network that waits for the program to join it leaves the radio off.
#[test]
fn a_stored_network_that_the_program_joins_leaves_the_radio_off() {
    let _turn = after_a_reset();
    unsafe { program_start(board(running, Settings::with_network(BootConnection::OnConnect))) };
    assert_eq!(radio_state(), Some(RadioState::Off));
    assert_eq!(asked_for(), vec![]);
}

/// A radio whose driver gets no seed starts all the same: its attempts after a refused password are
/// then not spread.
#[test]
fn a_generator_that_fails_does_not_stop_the_radio() {
    let _turn = after_a_reset();
    let board = Board { fill_random: failing, ..board(running, Settings::with_network(BootConnection::Background)) };
    unsafe { program_start(board) };
    assert_eq!(radio_state(), Some(RadioState::Starting));
}

/// The clock ends every wait of the radio's driver. With a stopped clock a wait would last for ever, so
/// there is no radio then, and the call comes back.
#[test]
fn a_stopped_clock_gives_a_program_no_network() {
    let _turn = after_a_reset();
    unsafe { program_start(board(stopped, Settings::with_network(BootConnection::Background))) };
    assert_eq!(radio_state(), None);
    assert!(unsafe { program_network(0) }.is_none());
    unsafe { program_end(&mut || {}) };
}

#[test]
fn before_the_first_start_there_is_no_network() {
    let _turn = after_a_reset();
    assert!(unsafe { program_network(0) }.is_none());
    unsafe { program_end(&mut || {}) };
}

/// The first start's board is the board: a firmware describes it again for every program, and the radio
/// that the first program used stays.
#[test]
fn a_later_start_keeps_the_radio_and_the_settings_of_the_first() {
    let _turn = after_a_reset();
    unsafe { program_start(board(running, Settings::erased())) };
    unsafe { program_start(board(running, Settings::with_network(BootConnection::Background))) };
    assert_eq!(radio_state(), Some(RadioState::Off), "the first board stores no network");
}

/// The slot holds the name and the secret of the network in use, nothing of the one before, and after
/// the wipe nothing at all.
#[test]
fn the_slot_holds_the_newest_name_and_secret_alone() {
    let mut slot = Slot::new();
    let buffer = slot.0;
    let held = || unsafe { *buffer.as_ptr() };
    let _ = slot.park(b"a long network name", b"a long secret of the network before");
    let (ssid, secret) = slot.park(b"short", b"new secret");
    assert_eq!((ssid, secret), (&b"short"[..], &b"new secret"[..]));
    let mut expected = [0; SLOT_SSID + SLOT_SECRET];
    expected[..5].copy_from_slice(b"short");
    expected[SLOT_SSID..SLOT_SSID + 10].copy_from_slice(b"new secret");
    assert_eq!(held(), expected);
    slot.wipe();
    assert_eq!(held(), [0; SLOT_SSID + SLOT_SECRET]);
}

/// The slot never writes past its two parts.
#[test]
fn a_name_and_a_secret_that_are_too_long_are_cut_to_the_slot() {
    let (ssid, secret) = Slot::new().park(&[b'n'; SLOT_SSID + 1], &[b's'; SLOT_SECRET + 1]);
    assert_eq!((ssid, secret), (&[b'n'; SLOT_SSID][..], &[b's'; SLOT_SECRET][..]));
}

/// Four bytes of the generator are the driver's seed, zero included, and a generator that fails gives
/// no seed instead of what it left in the buffer.
#[test]
fn the_drivers_seed_is_the_generators_word_or_none() {
    let _turn = after_a_reset();
    assert_eq!(hardware_seed(), None, "no board, no generator");
    unsafe { FILL_RANDOM = Some(counting) };
    assert_eq!(hardware_seed(), Some(0x0403_0201));
    unsafe { FILL_RANDOM = Some(zeros) };
    assert_eq!(hardware_seed(), Some(0));
    unsafe { FILL_RANDOM = Some(failing) };
    assert_eq!(hardware_seed(), None);
}

/// The stack's seed is the generator's. Without it, two boards have different seeds, and so do two
/// starts of one board at different times.
#[test]
fn the_stacks_seed_is_the_generators_or_the_address_with_the_time() {
    let _turn = after_a_reset();
    unsafe { FILL_RANDOM = Some(counting) };
    assert_eq!(stack_seed(Some([2, 0, 1, 2, 3, 4]), 50), 0x0807_0605_0403_0201);
    unsafe { FILL_RANDOM = Some(failing) };
    let seed = stack_seed(Some([2, 0, 1, 2, 3, 4]), 50);
    assert_ne!(seed, stack_seed(Some([2, 0, 1, 2, 3, 5]), 50), "another board");
    assert_ne!(seed, stack_seed(Some([2, 0, 1, 2, 3, 4]), 51), "another time");
    assert_eq!(stack_seed(None, 50), 50, "a radio that has not told its address leaves the time");
}

/// At the board's start the power line is low at the SIO, and enabled, before the pin is handed to the
/// SIO, and the pad's isolation goes last, so the line only ever falls. The addresses are the RP2350
/// datasheet's: GPIO_OUT_CLR and GPIO_OE_SET (3.1.11), GPIO23_CTRL (9.11.1) and the pad of GPIO23
/// (9.11.3), where bit 8 would keep the pad isolated.
#[test]
fn the_power_line_is_low_before_its_pad_is_let_go() {
    assert_eq!(
        POWER_OFF,
        [(0xD000_0020, 1 << 23), (0xD000_0038, 1 << 23), (0x4002_80BC, 5), (0x4003_8060, 0x52)]
    );
}
