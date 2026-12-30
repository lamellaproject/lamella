use alloc::vec::Vec;

use lamella_esp_chip::{EspChip, ESP32_C6, ESP32_P4, ESP32_S31};

use crate::session::Dialect;
use crate::{deflate, frame, md5_hex, unescape, Action, Command, Connector, FlashParams, Session, Step};

/// The key that unlocks the registers of either watchdog.
const KEY: u32 = 0x50D8_3AA1;
/// The RTC watchdog's own enable.
const RUNS: u32 = 1 << 31;
/// Its other one: flash boot protection.
const BOOT_PROTECTION: u32 = 1 << 12;
/// The super watchdog's controller feeds it.
const FEEDS_ITSELF: u32 = 1 << 18;
/// The two bits that each do something when they are written: one feeds the super watchdog, one clears its reset flag.
const TRIGGERS: u32 = 1 << 31 | 1 << 19;
/// How many requests a chip takes before a watchdog that counts resets it.
const PATIENCE: usize = 5;

/// A chip in its ROM's loader, whose watchdogs are as the program before the reset left them.
struct Loader {
    /// Where the RTC watchdog's registers begin.
    base: u32,
    config: u32,
    protection: u32,
    super_config: u32,
    super_protection: u32,
    requests: Vec<u8>,
    digest: Vec<u8>,
    /// Out of the loader: a watchdog reset the chip, or its ROM was asked for an address where the chip has nothing.
    gone: bool,
}

impl Loader {
    fn left(chip: &EspChip, config: u32, super_config: u32) -> Loader {
        let base = chip.watchdogs.rtc;
        Loader { base, config, protection: 0, super_config, super_protection: 0, requests: Vec::new(), digest: Vec::new(), gone: false }
    }

    /// The answer to `command`, or `None` from a chip that is out of its loader.
    fn answer(&mut self, command: u8, data: &[u8]) -> Option<Vec<u8>> {
        self.requests.push(command);
        if command == Command::WriteReg as u8 {
            data.chunks_exact(16).for_each(|entry| self.write(entry));
        }
        let counts = self.config & (RUNS | BOOT_PROTECTION) != 0 || self.super_config & FEEDS_ITSELF == 0;
        self.gone |= counts && self.requests.len() >= PATIENCE;
        if self.gone {
            return None;
        }
        let digest: &[u8] = if command == Command::SpiFlashMd5 as u8 { &self.digest } else { &[] };
        let mut packet = alloc::vec![1, command, digest.len() as u8 + 4, 0, 0, 0, 0, 0];
        packet.extend_from_slice(digest);
        packet.extend_from_slice(&[0; 4]);
        Some(frame(&packet))
    }

    /// Changes a register as the ROM does for one entry of the request. A watchdog's registers take nothing unless its
    /// write protection holds the key.
    fn write(&mut self, entry: &[u8]) {
        let word = |n: usize| u32::from_le_bytes([entry[4 * n], entry[4 * n + 1], entry[4 * n + 2], entry[4 * n + 3]]);
        let (register, open) = match word(0).wrapping_sub(self.base) {
            0x00 => (&mut self.config, self.protection == KEY),
            0x18 => (&mut self.protection, true),
            0x1C => (&mut self.super_config, self.super_protection == KEY),
            0x20 => (&mut self.super_protection, true),
            _ => {
                self.gone = true;
                return;
            }
        };
        if open {
            *register = *register & !word(2) | word(1) & word(2);
        }
    }
}

/// Writes an image to the chip in `loader`, as a host does that speaks `dialect` over `connector`.
fn written(dialect: Dialect, connector: Connector, loader: &mut Loader) -> Step {
    let image = alloc::vec![0x5A; 6000];
    loader.digest = md5_hex(&image);
    let params = FlashParams::serial_nor(1 << 20);
    let mut session = Session::write_flash_compressed(connector, dialect, params, 0x2000, image, deflate::Method::Fixed);
    loop {
        match session.poll() {
            Step::Do(Action::Write(bytes)) => {
                let body = unescape(&bytes[1..bytes.len() - 1]);
                match loader.answer(body[1], &body[8..]) {
                    Some(answer) => session.feed(&answer),
                    None => session.timeout(),
                }
            }
            Step::Do(_) | Step::Await { .. } => {}
            done => return done,
        }
    }
}

/// **A WATCHDOG THAT A PROGRAM LEFT RUNNING DOES NOT RESET THE CHIP WHILE ITS FLASH IS WRITTEN**, on each chip: the RTC
/// watchdog, by its own enable or by flash boot protection, and a super watchdog that the program fed by itself. Both are
/// stopped before the flash is used and locked again, and the other bits of their registers stay as they were.
#[test]
fn a_watchdog_that_a_program_left_running_does_not_reset_the_chip_while_it_is_written() {
    let (others, super_others) = (0x4001_E204, 0x12C0_0001);
    for chip in [&ESP32_C6, &ESP32_S31, &ESP32_P4] {
        for (config, super_config) in [
            (others | RUNS, super_others | FEEDS_ITSELF),
            (others | BOOT_PROTECTION, super_others | FEEDS_ITSELF),
            (others, super_others | TRIGGERS),
        ] {
            let mut loader = Loader::left(chip, config, super_config);
            let done = written(Dialect::of(chip).unwrap(), Connector::ChipUsbSerial, &mut loader);
            assert!(matches!(done, Step::Done { .. }), "{}, {config:#x}, {super_config:#x}: {done:?}", chip.name);
            assert_eq!((loader.config, loader.protection), (others, 0), "{}", chip.name);
            assert_eq!((loader.super_config, loader.super_protection), (super_others | FEEDS_ITSELF, 0), "{}", chip.name);
            assert_eq!(loader.requests[..2], [Command::Sync as u8, Command::WriteReg as u8], "{}: before all else", chip.name);
        }
    }
}

/// **NO REGISTER IS WRITTEN WHERE THE RESET REACHES THE WATCHDOGS, NOR ON A CHIP THAT THE CALLER DOES NOT NAME**: a board's
/// USB-to-UART bridge drives the chip's reset pin, which starts all of the chip anew, and where another chip keeps its
/// watchdogs, a chip has something else or nothing.
#[test]
fn no_register_is_written_where_the_reset_reaches_the_watchdogs_or_on_a_chip_that_is_not_named() {
    let named = Dialect::of(&ESP32_C6).unwrap();
    for (dialect, connector) in [
        (named, Connector::UartBridge),
        (Dialect { rtc_watchdog: None, ..named }, Connector::ChipUsbSerial),
    ] {
        let mut loader = Loader::left(&ESP32_C6, 0, FEEDS_ITSELF);
        assert!(matches!(written(dialect, connector, &mut loader), Step::Done { .. }));
        assert_eq!(loader.requests[..2], [Command::Sync as u8, Command::SpiAttach as u8]);
        assert!(!loader.requests.contains(&(Command::WriteReg as u8)), "{:x?}", loader.requests);
    }
}
