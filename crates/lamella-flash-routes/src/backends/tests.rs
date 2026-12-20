//! The backend driven against a fake target, so the sequence is checked without a board.

use super::*;
use crate::placement::{BootloaderChoice, Placement, ShippedBootloader};
use lamella_flash_backend::{Allow, Verification, VerifyPolicy, flash};
use lamella_probe_core::ProbeError;

/// The Debug Halting Control and Status Register, which a write's hand-back reads and writes.
const DHCSR: u32 = 0xe000_edf0;

/// Halting debug as a fake part's DHCSR reports it: whether halting debug is on, and whether the
/// core is halted. Every fake carries one, because a write ends by handing the part back through
/// `lamella_probe_core::hand_back`, which reads the halt state and writes DHCSR.
#[derive(Default)]
struct Dhcsr {
    /// `C_DEBUGEN`: halting debug is on.
    debugen: bool,
    /// `S_HALT`: the core is halted.
    halted: bool,
}

impl Dhcsr {
    /// A write to DHCSR. One without the key in its top half is ignored, as the architecture
    /// ignores it; with halting debug on, `C_HALT` halts the core and its absence lets it run.
    fn write(&mut self, value: u32) {
        if value >> 16 != 0xa05f {
            return;
        }
        self.debugen = value & 1 != 0;
        if self.debugen {
            self.halted = value & 2 != 0;
        }
    }

    /// `TargetAccess::halt`: halting debug on, the core halted.
    fn halt(&mut self) {
        self.debugen = true;
        self.halted = true;
    }

    /// `TargetAccess::reset_and_run`: a system reset, then a resume that leaves halting debug on.
    fn reset_and_run(&mut self) {
        self.debugen = true;
        self.halted = false;
    }

    /// Whether the part was left as a part nobody is debugging: running, with halting debug off.
    fn handed_back(&self) -> bool {
        !self.debugen && !self.halted
    }
}

/// A target with a byte-addressable flash array and a log of what was asked of it.
struct FakeTarget {
    log: Vec<&'static str>,
    idcode: u32,
    flash: Vec<u8>,
    /// Set to corrupt the read-back, so a verify failure can be exercised without a broken board.
    corrupt_at: Option<usize>,
    dhcsr: Dhcsr,
}

impl FakeTarget {
    fn new(idcode: u32) -> Self {
        FakeTarget {
            log: Vec::new(),
            idcode,
            flash: vec![0xFF; 256],
            corrupt_at: None,
            dhcsr: Dhcsr::default(),
        }
    }
}

impl TargetAccess for FakeTarget {
    fn connect(&mut self) -> Result<(), ProbeError> {
        self.log.push("connect");
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        self.log.push("read_idcode");
        Ok(self.idcode)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        self.log.push("init_mem");
        Ok(())
    }
    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        if address >= NVMC_BASE {
            return Ok(1);
        }
        let at = address as usize;
        let mut word = [0u8; 4];
        word.copy_from_slice(
            self.flash
                .get(at..at + 4)
                .ok_or(ProbeError::Device("oob"))?,
        );
        Ok(u32::from_le_bytes(word))
    }
    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off");
            }
            return Ok(());
        }
        if address == NVMC_ERASEALL && value == 1 {
            self.log.push("erase_all");
            self.flash.iter_mut().for_each(|byte| *byte = 0xFF);
            return Ok(());
        }
        if address >= NVMC_BASE {
            return Ok(());
        }
        let at = address as usize;
        self.flash
            .get_mut(at..at + 4)
            .ok_or(ProbeError::Device("write past the modelled flash"))?
            .copy_from_slice(&value.to_le_bytes());
        Ok(())
    }
    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        self.log.push("read_words_into");
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + (index * 4) as u32)?;
        }
        if let Some(at) = self.corrupt_at {
            if let Some(slot) = out.get_mut(at) {
                *slot ^= 0x0000_FF00;
            }
        }
        Ok(())
    }
    fn halt(&mut self) -> Result<(), ProbeError> {
        self.log.push("halt");
        self.dhcsr.halt();
        Ok(())
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.log.push("reset_and_run");
        self.dhcsr.reset_and_run();
        Ok(())
    }
    /// The hand-back that ends a write reads the halt state, so the fake reports it.
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }

    /// **PROGRAMMING AN nRF *IS* A RAW MEMORY WRITE**, with the controller left in write-enable
    /// mode: the NVMC gates the writes rather than receiving the data, so this seam is part of the
    /// flashing path and the ones below it are not.
    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        self.log.push("write_words");
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + (index * 4) as u32, *word)?;
        }
        Ok(())
    }
    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        unreachable!("a flashing backend leaves the part through reset_and_run, not resume")
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        unreachable!("a flashing backend does not drive the reset line directly")
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        self.log.push("clear_breakpoints".into());
        Ok(())
    }
    fn call_target(
        &mut self,
        _address: u32,
        _args: &[u32],
        _frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        unreachable!("a flashing backend does not run code on the target")
    }
}

/// The nRF Non-Volatile Memory Controller's register block. Everything at or above it is the
/// CONTROLLER; everything below is the flash array.
const NVMC_BASE: u32 = 0x4001_e400;
/// Writing 1 here erases the whole main flash block.
const NVMC_ERASEALL: u32 = 0x4001_e50c;

const NRF51: u32 = 0x0bb1_1477;
const NRF52: u32 = 0x2ba0_1477;
const PROGRAM: [u8; 6] = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06];

fn image() -> Image<'static> {
    Image {
        bytes: &PROGRAM,
        base: 0,
    }
}

/// **THE VALIDATION THE CONTRACT WAS BUILT FOR: A REAL PART'S STEPS COMPOSE INTO THE ORDER.** A
/// contract proved only against a mock backend is a contract proved against itself.
#[test]
fn a_real_parts_primitives_compose_into_the_contracts_order() {
    let mut backend = MicrobitDaplink::new(FakeTarget::new(NRF51), NRF51, "the part family");
    let report =
        flash(&mut backend, &image(), VerifyPolicy::ReadBack, &Allow::Any).expect("a clean write");
    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(report.bytes, 6);
    assert_eq!(
        backend.target.log,
        [
            "connect",
            "read_idcode",
            "init_mem",
            "halt",
            "erase_all",
            "write_words",
            "read_words_into",
            "clear_breakpoints",
            "reset_and_run",
            "clear_breakpoints",
            "halting_debug_off",
        ],
        "identify reads before init_mem/halt, the read-back precedes the reset, and the part is \
         handed back after it"
    );
}

/// **THE ONE THAT MATTERS ON REAL HARDWARE.** Pointing a v2 image at a v1 board must stop at a
/// message, and the assertion is on the LOG: `halt` and the erase must never have run.
#[test]
fn a_v2_image_aimed_at_a_v1_board_erases_nothing() {
    let mut backend = MicrobitDaplink::new(FakeTarget::new(NRF51), NRF52, "the part family");
    let error =
        flash(&mut backend, &image(), VerifyPolicy::ReadBack, &Allow::Any).expect_err("wrong part");
    assert!(
        matches!(error, FlashError::WrongPart { .. }),
        "got {error:?}"
    );
    assert_eq!(backend.target.log, ["connect", "read_idcode"]);
    assert!(
        !backend.target.log.contains(&"halt"),
        "the core was halted before the refusal"
    );
    assert!(
        backend.target.flash.iter().all(|byte| *byte == 0xFF),
        "THE FLASH WAS TOUCHED DESPITE THE REFUSAL"
    );
}

/// A write that does not stick is caught by the read-back and named by address.
#[test]
fn a_byte_that_does_not_stick_is_caught_and_located() {
    let mut target = FakeTarget::new(NRF51);
    target.corrupt_at = Some(1);
    let mut backend = MicrobitDaplink::new(target, NRF51, "the part family");
    let error =
        flash(&mut backend, &image(), VerifyPolicy::ReadBack, &Allow::Any).expect_err("a bad byte");
    match error {
        FlashError::Verify { address, .. } => {
            assert_eq!(
                address, 5,
                "the corrupted bit is in the second word's high byte"
            );
        }
        other => panic!("wanted a verify failure, got {other:?}"),
    }
}

/// **A SIX-BYTE IMAGE IS NOT A SIX-BYTE READ UNLESS SOMETHING TRIMS IT.** The memory interface
/// deals in words, so a span that is not a multiple of four reads back long -- and the contract
/// refuses a length mismatch, correctly, as an uncomparable result. The trim is what makes an
/// odd-length program flashable at all.
#[test]
fn an_image_whose_length_is_not_a_multiple_of_four_still_verifies() {
    for length in 1..=8usize {
        let bytes: Vec<u8> = (0..length).map(|n| n as u8 + 1).collect();
        let mut backend = MicrobitDaplink::new(FakeTarget::new(NRF51), NRF51, "the part family");
        let image = Image {
            bytes: &bytes,
            base: 0,
        };
        let report = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
            .unwrap_or_else(|why| panic!("{length} bytes did not verify: {why}"));
        assert_eq!(report.bytes, length);
        assert_eq!(report.verification, Verification::ReadBack);
    }
}

/// The padding a partial trailing word gets must match what is written, or the last word of every
/// odd-length image would fail its own verify.
#[test]
fn a_partial_trailing_word_is_zero_padded_the_way_the_part_crate_pads_it() {
    assert_eq!(to_words(&[0x01]), vec![0x0000_0001]);
    assert_eq!(
        to_words(&[0x01, 0x02, 0x03, 0x04, 0x05]),
        vec![0x0403_0201, 0x0000_0005]
    );
}


/// The L0 flash controller's register block (RM0377 and RM0367, base `0x40022000`).
const L0_BASE: u32 = 0x4002_2000;
const L0_PECR: u32 = L0_BASE + 0x04;
const L0_PEKEYR: u32 = L0_BASE + 0x0c;
const L0_PRGKEYR: u32 = L0_BASE + 0x10;
const L0_SR: u32 = L0_BASE + 0x18;
const L0_DBGMCU: u32 = 0x4001_5800;
const L0_FSIZE: u32 = 0x1FF8_007C;
const L0_FLASH: u32 = 0x0800_0000;

/// `DEV_ID` 0x447: the category 5 parts, the L073 and L083.
const L0_CAT5: u32 = 0x447;
/// An STM32F0's `DEV_ID`, which answers at the SAME address and is not an L0 at all.
const F0_DEV_ID: u32 = 0x440;

/// An STM32L0 modelled as its CONTROLLER and its ARRAY, because the two together are what the
/// backend actually drives.
///
/// **THE ARRAY STARTS AT ZERO, NOT 0xFF.** That is what erased means on this family, and a fake
/// initialised the other way would make the erase look like it did nothing and the not-zero rule
/// fire on every word.
struct FakeL0 {
    log: Vec<&'static str>,
    dev_id: u32,
    flash_kb: u32,
    flash: Vec<u8>,
    pelock: bool,
    prglock: bool,
    pecr: u32,
    sr: u32,
    keys: Vec<u32>,
    corrupt_at: Option<usize>,
    dhcsr: Dhcsr,
}

impl FakeL0 {
    fn new() -> Self {
        FakeL0 {
            dhcsr: Dhcsr::default(),
            log: Vec::new(),
            dev_id: L0_CAT5,
            flash_kb: 192,
            flash: vec![0x00; 1024],
            pelock: true,
            prglock: true,
            pecr: 0x0000_0007,
            sr: 0x0000_000C,
            keys: Vec::new(),
            corrupt_at: None,
        }
    }

    /// Whether any byte of the modelled array has been written or erased away from its initial
    /// state -- the check that a refusal really happened BEFORE anything was destroyed.
    fn array_untouched(&self, original: &[u8]) -> bool {
        self.flash == original
    }
}

impl TargetAccess for FakeL0 {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x0bc1_1477)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }

    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        match address {
            L0_DBGMCU => Ok((0x2000 << 16) | 0x6000 | self.dev_id),
            L0_FSIZE => Ok(self.flash_kb),
            L0_PECR => {
                let mut pecr = self.pecr & !0b11;
                if self.pelock {
                    pecr |= 1;
                }
                if self.prglock {
                    pecr |= 2;
                }
                Ok(pecr)
            }
            L0_SR => Ok(self.sr),
            _ if address >= L0_FLASH => {
                let at = (address - L0_FLASH) as usize;
                let mut word = [0u8; 4];
                word.copy_from_slice(
                    self.flash
                        .get(at..at + 4)
                        .ok_or(ProbeError::Device("read past the array"))?,
                );
                Ok(u32::from_le_bytes(word))
            }
            _ => Err(ProbeError::Device(
                "read of an address this fake does not model",
            )),
        }
    }

    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off".into());
            }
            return Ok(());
        }
        match address {
            L0_PEKEYR | L0_PRGKEYR => {
                self.keys.push(value);
                if self.keys.len() == 2 {
                    let pair = (self.keys[0], self.keys[1]);
                    if address == L0_PEKEYR && pair == (0x89ab_cdef, 0x0203_0405) {
                        self.pelock = false;
                        self.log.push("unlock_pecr");
                    }
                    if address == L0_PRGKEYR && pair == (0x8c9d_aebf, 0x1314_1516) {
                        self.prglock = false;
                        self.log.push("unlock_program");
                    }
                    self.keys.clear();
                }
                Ok(())
            }
            L0_PECR => {
                self.pecr = value;
                if value & 1 != 0 {
                    self.pelock = true;
                    self.prglock = true;
                    self.log.push("lock");
                }
                Ok(())
            }
            L0_SR => {
                self.sr &= !value;
                Ok(())
            }
            _ if address >= L0_FLASH => {
                if self.pelock || self.prglock {
                    return Err(ProbeError::Device("a write to a locked controller"));
                }
                let at = (address - L0_FLASH) as usize;
                if self.pecr & (1 << 9) != 0 && self.pecr & (1 << 3) != 0 {
                    let page = at & !(128 - 1);
                    let end = (page + 128).min(self.flash.len());
                    self.flash
                        .get_mut(page..end)
                        .ok_or(ProbeError::Device("erase past the array"))?
                        .iter_mut()
                        .for_each(|byte| *byte = 0x00);
                    self.log.push("erase_page");
                    return Ok(());
                }
                let mut current = [0u8; 4];
                current.copy_from_slice(
                    self.flash
                        .get(at..at + 4)
                        .ok_or(ProbeError::Device("write past the array"))?,
                );
                if u32::from_le_bytes(current) != 0 {
                    self.sr |= 1 << 16;
                    self.log.push("notzeroerr");
                    return Ok(());
                }
                self.flash[at..at + 4].copy_from_slice(&value.to_le_bytes());
                self.log.push("program_word");
                Ok(())
            }
            _ => Err(ProbeError::Device(
                "write to an address this fake does not model",
            )),
        }
    }

    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + (index * 4) as u32)?;
        }
        if let Some(at) = self.corrupt_at {
            if let Some(slot) = out.get_mut(at) {
                *slot ^= 0x0000_FF00;
            }
        }
        Ok(())
    }

    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + (index * 4) as u32, *word)?;
        }
        Ok(())
    }

    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halt();
        self.log.push("halt");
        Ok(())
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.reset_and_run();
        self.log.push("reset_and_run");
        Ok(())
    }

    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        unreachable!("a flashing backend leaves the part through reset_and_run, not resume")
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    /// The hand-back that ends a write reads the halt state, so the fake reports it.
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        unreachable!("a flashing backend does not drive the reset line directly")
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        self.log.push("clear_breakpoints".into());
        Ok(())
    }
    fn call_target(
        &mut self,
        _address: u32,
        _args: &[u32],
        _frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        unreachable!("a flashing backend does not run code on the target")
    }
}

/// Six bytes that are all non-zero, so nothing in them can be mistaken for a skipped word.
const L0_PROGRAM: [u8; 6] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];

fn l0_image() -> Image<'static> {
    Image {
        bytes: &L0_PROGRAM,
        base: L0_FLASH,
    }
}

/// The same validation the nRF backend gets: a REAL part's primitives, composed by the contract.
#[test]
fn the_l0_primitives_compose_into_the_contracts_order() {
    let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    let report = flash(
        &mut backend,
        &l0_image(),
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the L0 sequence");

    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(report.base, L0_FLASH);
    assert_eq!(report.bytes, L0_PROGRAM.len());

    let log = &backend.target.log;
    let halt = log
        .iter()
        .position(|step| *step == "halt")
        .expect("the core is halted");
    let erase = log
        .iter()
        .position(|step| *step == "erase_page")
        .expect("a page is erased");
    let program = log
        .iter()
        .position(|step| *step == "program_word")
        .expect("a word is written");
    let run = log
        .iter()
        .position(|step| *step == "reset_and_run")
        .expect("the part is released");
    assert!(
        halt < erase,
        "the erase must not run on a core that is still fetching: {log:?}"
    );
    assert!(
        erase < program,
        "a program before its erase is the defect this part punishes"
    );
    assert!(
        program < run,
        "the part is released only after it has been written"
    );
    assert_eq!(
        &log[run - 1..],
        [
            "clear_breakpoints",
            "reset_and_run",
            "clear_breakpoints",
            "halting_debug_off"
        ],
        "no breakpoint a debug session left armed outlives the reset that starts the image, and \
         halting debug is off after it"
    );
    assert!(
        !log.contains(&"notzeroerr"),
        "no word was written over unerased flash: {log:?}"
    );
}

/// **THE FAMILY'S WHOLE CHARACTER, ASSERTED RATHER THAN ASSUMED.** An erase here leaves ZERO. A
/// backend carrying a ones-erasing assumption over from any other part in this module would leave
/// the tail of the page holding `0xFF`, and this is the test that would notice.
#[test]
fn an_erase_on_this_family_leaves_zero_and_the_untouched_tail_stays_erased() {
    let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    backend
        .target
        .flash
        .iter_mut()
        .for_each(|byte| *byte = 0x5a);
    flash(
        &mut backend,
        &l0_image(),
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the L0 sequence");

    let page = &backend.target.flash[..128];
    assert_eq!(&page[..L0_PROGRAM.len()], &L0_PROGRAM, "the image landed");
    assert!(
        page[L0_PROGRAM.len()..].iter().all(|byte| *byte == 0x00),
        "the rest of the erased page must read ZERO on this family, not 0xff: {:02x?}",
        &page[L0_PROGRAM.len()..16]
    );
}

/// A short tail is padded with zero, and zero is what an erased cell already holds -- so the
/// padding is never programmed. On a ones-erasing part the same line would write filler.
#[test]
fn a_short_tail_is_left_erased_rather_than_programmed_with_padding() {
    for length in 1..=8usize {
        let bytes: Vec<u8> = (0..length).map(|n| n as u8 + 1).collect();
        let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
        let image = Image {
            bytes: &bytes,
            base: L0_FLASH,
        };
        let report = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
            .unwrap_or_else(|why| panic!("{length} bytes did not verify: {why}"));
        assert_eq!(report.bytes, length);
        assert_eq!(report.verification, Verification::ReadBack);
        assert_eq!(&backend.target.flash[..length], bytes.as_slice());
    }
}

/// **AN STM32F0 THE F0 PLAN DOES NOT TAKE IS REFUSED IN WORDS THAT ARE TRUE OF IT.** An F05x answers
/// `DEV_ID` 0x440, which RM0091 32.4.1 gives it, so it IS an STM32F0: the refusal names the group the
/// plan takes, the F07x and F09x, and the ids it lists, and erases nothing.
#[test]
fn an_f0_the_plan_does_not_take_is_refused_naming_the_group_it_takes() {
    let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::F0.plan());
    backend.target.dev_id = 0x440;
    let original = backend.target.flash.clone();
    let error = flash(&mut backend, &l0_image(), VerifyPolicy::ReadBack, &Allow::Any)
        .expect_err("an F05x is not a part this plan's 2 KB stride erases");
    let text = format!("{error}");
    assert!(
        text.contains("0x440") && text.contains("no STM32F07x/F09x device id"),
        "the refusal names the part's id and the group the plan takes: {text}"
    );
    assert!(text.contains("0x448") && text.contains("0x442"), "and the ids it lists: {text}");
    assert!(backend.target.array_untouched(&original), "nothing was erased: {text}");
}

/// **THE REFUSAL HAS TO LAND BEFORE THE ERASE, AND THE ARRAY IS THE WITNESS.** A guard that fires
/// after the erase has already destroyed what it was protecting, so this checks the flash rather
/// than the error.
#[test]
fn a_foreign_dev_id_is_refused_before_anything_is_erased() {
    let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    backend.target.dev_id = F0_DEV_ID;
    let original = backend.target.flash.clone();

    let error = flash(
        &mut backend,
        &l0_image(),
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("an F0 is not an L0");
    assert!(
        format!("{error}").contains("0x440"),
        "the error names what it read: {error}"
    );
    assert!(
        backend.target.array_untouched(&original),
        "the array was touched before the refusal"
    );
    assert!(
        !backend.target.log.contains(&"erase_page"),
        "{:?}",
        backend.target.log
    );
}

/// Likewise for an image the part has no room for: the part is asked how big it is, and the
/// refusal precedes the first page erase rather than arriving partway through the array.
#[test]
fn an_image_larger_than_the_fitted_flash_is_refused_before_anything_is_erased() {
    let big = vec![0x11u8; 4096];
    let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    backend.target.flash_kb = 2;
    let original = backend.target.flash.clone();

    let error = flash(
        &mut backend,
        &Image {
            bytes: &big,
            base: L0_FLASH,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("4096 bytes do not fit in 2 KB");
    assert!(
        format!("{error}").contains("2 KB"),
        "the error names the part's own answer: {error}"
    );
    assert!(backend.target.array_untouched(&original));
    assert!(
        !backend.target.log.contains(&"erase_page"),
        "{:?}",
        backend.target.log
    );
}

/// And an image whose LENGTH fits while its PAGES do not: the bound is on where the walk reaches,
/// not on how many bytes the image holds, so a based image that would erase past the end of the
/// array is refused before the halt.
///
#[test]
fn an_image_whose_pages_leave_the_array_is_refused_even_though_its_length_fits() {
    let exactly_the_array = vec![0x22u8; 2048];
    let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    backend.target.flash_kb = 2;
    let original = backend.target.flash.clone();

    let error = backend
        .erase(&Image {
            bytes: &exactly_the_array,
            base: L0_FLASH + STM32L0_PAGE,
        })
        .expect_err("the walk runs one page past the end of a 2 KB array");
    let text = format!("{error}");
    assert!(
        text.contains("2 KB"),
        "the error names the part's own answer: {text}"
    );
    assert!(
        text.contains("0x08000800"),
        "the error names where the array ends: {text}"
    );
    assert!(backend.target.array_untouched(&original));
    assert!(
        !backend.target.log.contains(&"halt"),
        "halted before the refusal: {:?}",
        backend.target.log
    );
    assert!(
        !backend.target.log.contains(&"erase_page"),
        "{:?}",
        backend.target.log
    );
}

/// The identity names a CATEGORY and says so, which is the contract's sixth prohibition met by
/// disclosure rather than by pretending to more.
#[test]
fn the_identity_names_a_category_and_says_it_is_not_a_board() {
    let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    let identity = backend.identify().expect("the part answers");
    assert_eq!(identity.value, u64::from(L0_CAT5));
    assert!(identity.what.contains("category 5"), "{}", identity.what);
    assert!(
        identity.what.contains("not this board"),
        "{}",
        identity.what
    );
    assert_ne!(identity.value, 0x0bc1_1477);
}

/// `Allow` can pin the category, and a part outside it is refused between identify and erase.
#[test]
fn a_permission_naming_another_category_refuses_before_the_erase() {
    let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    let original = backend.target.flash.clone();
    let only_category_one = Allow::Identities(vec![0x457]);

    flash(
        &mut backend,
        &l0_image(),
        VerifyPolicy::ReadBack,
        &only_category_one,
    )
    .expect_err("a category 5 part is not permitted here");
    assert!(backend.target.array_untouched(&original));
    assert!(
        !backend.target.log.contains(&"erase_page"),
        "{:?}",
        backend.target.log
    );
}

/// The read-back is real: corrupt what comes off the wire and the contract reports a verify
/// failure rather than success.
#[test]
fn the_read_back_is_used_and_a_bad_one_fails_the_flash() {
    let mut backend = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    backend.target.corrupt_at = Some(0);
    let error = flash(
        &mut backend,
        &l0_image(),
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("a corrupted read-back must not report success");
    assert!(
        matches!(error, FlashError::Verify { address, .. } if address == L0_FLASH + 1),
        "a corrupted word must be reported as a verify failure at its own address: {error}"
    );
}


use lamella_cmsis_dap_stm32::{
    STM32F4_DBGMCU_IDCODE, STM32F4_FLASH_BASE, STM32F4_FLASH_SIZE_REG, STM32F4_PARTS,
    STM32F7_DBG_IWDG_STOP, STM32F7_DBG_WWDG_STOP, STM32F7_DBGMCU_APB1_FZ, STM32F7_DBGMCU_CR,
    STM32F7_DBGMCU_CR_LOW_POWER_DEBUG, STM32F7_DBGMCU_IDCODE, STM32F7_FLASH_BASE,
    STM32F7_FLASH_SIZE_REG, STM32F7_OPTCR_NDBANK, STM32F7_PARTS, STM32H7_BANK2_BASE,
    STM32H7_DBGMCU_IDC, STM32H7_FLASH_BASE, STM32H7_FLASH_SIZE_REG, STM32H7_FLASH_WORD,
    STM32H7_SECTOR, STM32L0_DBGMCU_IDCODE, STM32L0_ERASED_WORD, STM32L0_FLASH_BASE,
    STM32L0_FLASH_SIZE_REG, STM32L0_PAGE, STM32U5_DBGMCU_IDCODE, STM32U5_FLASH_BASE,
    STM32U5_FLASH_SIZE_REG, STM32U5_PAGE, STM32U5_QUAD_WORD,
};

/// Every number in every plan is the part crate's, checked field by field.
///
/// **THE POINT IS THE DIRECTION OF THE CHECK.** A plan is the one place in this crate where a pile
/// of register addresses sits next to each other, which is exactly where a value gets typed in
/// rather than referenced -- and a hard-coded address that happens to be right today is a second
/// source for a fact the chip crate owns, diverging the first time that crate corrects one.
#[test]
fn every_plan_takes_its_numbers_from_the_part_crate() {
    let l0 = crate::StFamily::L0.plan();
    assert_eq!(l0.flash_base, STM32L0_FLASH_BASE);
    assert_eq!(l0.size_register, STM32L0_FLASH_SIZE_REG);
    assert_eq!(l0.id_register, STM32L0_DBGMCU_IDCODE);
    assert_eq!(l0.erase, EraseMap::Stride(STM32L0_PAGE));
    assert_eq!(l0.erased_word, STM32L0_ERASED_WORD);

    let h7 = crate::StFamily::H7.plan();
    assert_eq!(h7.flash_base, STM32H7_FLASH_BASE);
    assert_eq!(h7.size_register, STM32H7_FLASH_SIZE_REG);
    assert_eq!(h7.id_register, STM32H7_DBGMCU_IDC);
    assert_eq!(h7.erase, EraseMap::Stride(STM32H7_SECTOR));
    assert_eq!(h7.program_align, STM32H7_FLASH_WORD as u32);
    assert_eq!(h7.banks, &[STM32H7_FLASH_BASE, STM32H7_BANK2_BASE]);

    let u5 = crate::StFamily::U5.plan();
    assert_eq!(u5.flash_base, STM32U5_FLASH_BASE);
    assert_eq!(u5.size_register, STM32U5_FLASH_SIZE_REG);
    assert_eq!(u5.id_register, STM32U5_DBGMCU_IDCODE);
    assert_eq!(u5.erase, EraseMap::Stride(STM32U5_PAGE));
    assert_eq!(u5.program_align, STM32U5_QUAD_WORD as u32);

    let f7 = crate::StFamily::F7.plan();
    assert_eq!(f7.flash_base, STM32F7_FLASH_BASE);
    assert_eq!(f7.size_register, STM32F7_FLASH_SIZE_REG);
    assert_eq!(f7.id_register, STM32F7_DBGMCU_IDCODE);
    assert_eq!(f7.parts, STM32F7_PARTS);
    assert_eq!(f7.erase, EraseMap::PartSectors);
    assert_eq!(f7.banks, &[STM32F7_FLASH_BASE]);
    assert_eq!(
        f7.watchdog_freeze,
        Some(WatchdogFreeze {
            register: STM32F7_DBGMCU_APB1_FZ,
            bits: STM32F7_DBG_IWDG_STOP | STM32F7_DBG_WWDG_STOP,
        })
    );
    assert_eq!(
        f7.low_power_debug,
        Some(lamella_stlink::LowPowerDebug {
            register: STM32F7_DBGMCU_CR,
            bits: STM32F7_DBGMCU_CR_LOW_POWER_DEBUG,
        })
    );

    let f4 = crate::StFamily::F4.plan();
    assert_eq!(f4.flash_base, STM32F4_FLASH_BASE);
    assert_eq!(f4.size_register, STM32F4_FLASH_SIZE_REG);
    assert_eq!(f4.id_register, STM32F4_DBGMCU_IDCODE);
    assert_eq!(f4.parts, STM32F4_PARTS);
    assert_eq!(f4.erase, EraseMap::PartSectors, "sectors of 16, 64 and 128 KB, read from the part");
    assert_eq!(f4.banks, &[STM32F4_FLASH_BASE]);
    assert_eq!(f4.program_align, 4, "a 32-bit word, as the F4 primitives program");
    assert_eq!(f4.watchdog_freeze, None);
    assert_eq!(f4.low_power_debug, None);

    for family in [
        crate::StFamily::L0,
        crate::StFamily::C0,
        crate::StFamily::L4,
        crate::StFamily::H7,
        crate::StFamily::U5,
        crate::StFamily::F7,
        crate::StFamily::F0,
        crate::StFamily::F4,
    ] {
        let plan = family.plan();
        assert!(
            !plan.parts.is_empty(),
            "{} lists no device id",
            family.name()
        );
        assert!(!plan.manual.is_empty(), "{} names no manual", family.name());
        assert!(
            plan.program_align > 0,
            "{} would divide by zero",
            family.name()
        );
        assert!(
            plan.erase != EraseMap::Stride(0),
            "{} would erase forever",
            family.name()
        );
        assert!(
            !plan.banks.is_empty(),
            "{} would unlock nothing",
            family.name()
        );
    }

    assert!(
        crate::StFamily::H7.plan().attach_under_reset,
        "a running H755 refuses memory access"
    );
    assert!(
        crate::StFamily::F7.plan().attach_under_reset,
        "a sleeping F7 answers every plain read with one word"
    );
    for family in [
        crate::StFamily::L0,
        crate::StFamily::C0,
        crate::StFamily::U5,
        crate::StFamily::F0,
        crate::StFamily::F4,
    ] {
        assert!(
            !family.plan().attach_under_reset,
            "{} was driven through the plain attach and must keep it",
            family.name()
        );
    }
    for family in [
        crate::StFamily::L0,
        crate::StFamily::C0,
        crate::StFamily::L4,
        crate::StFamily::H7,
        crate::StFamily::U5,
        crate::StFamily::F7,
        crate::StFamily::F0,
        crate::StFamily::F4,
    ] {
        let plan = family.plan();
        assert!(
            plan.low_power_debug.is_none() || plan.attach_under_reset,
            "{} names low-power debug bits but attaches plainly",
            family.name()
        );
    }
}

/// The identity registers are DIFFERENT addresses wherever the manuals put them apart, and that is
/// the whole reason [`lamella_cmsis_dap_stm32::stm32_dev_id`] takes one rather than knowing one.
///
/// A plan that inherited a sibling's `id_register` would read a peripheral that is something else
/// on this part, decode whatever it found as a `DEV_ID`, and refuse a perfectly good board -- or,
/// worse, match one. This is the cheapest possible guard against the copy that produces that.
///
/// **THE L4 AND THE F7 BOTH ANSWER AT `0xE0042000`, AND THAT IS THEIR MANUALS RATHER THAN A COPY.**
/// What keeps a route from mistaking one for the other there is the `DEV_ID` list, so for that pair
/// the check is that the two lists name no id in common. The F4 answers there too (RM0090 38.6.1),
/// and the L0, the C0 and the F0 share `0x40015800`, so the same check runs over every two families
/// that read one register.
#[test]
fn an_identity_register_is_shared_only_where_the_device_ids_are_disjoint() {
    let registers = [
        crate::StFamily::L0.plan().id_register,
        crate::StFamily::H7.plan().id_register,
        crate::StFamily::U5.plan().id_register,
    ];
    for (index, one) in registers.iter().enumerate() {
        for other in &registers[index + 1..] {
            assert_ne!(one, other, "two families read the same DBGMCU address");
        }
    }
    assert!(!registers.contains(&0xE004_2000));

    let l4 = crate::StFamily::L4.plan();
    let f7 = crate::StFamily::F7.plan();
    assert_eq!(l4.id_register, 0xE004_2000, "RM0351");
    assert_eq!(f7.id_register, 0xE004_2000, "RM0385 and RM0410");
    for (id, _) in l4.parts {
        assert!(
            !f7.parts.iter().any(|(other, _)| other == id),
            "{id:#x} names a part in both families that share this register"
        );
    }
    assert_eq!(crate::StFamily::F4.plan().id_register, 0xE004_2000, "RM0090 38.6.1");

    let families = [
        crate::StFamily::L0,
        crate::StFamily::C0,
        crate::StFamily::L4,
        crate::StFamily::H7,
        crate::StFamily::U5,
        crate::StFamily::F7,
        crate::StFamily::F0,
        crate::StFamily::F4,
    ];
    for (index, one) in families.iter().enumerate() {
        for other in &families[index + 1..] {
            let (a, b) = (one.plan(), other.plan());
            if a.id_register != b.id_register {
                continue;
            }
            for (id, _) in a.parts {
                assert!(
                    !b.parts.iter().any(|(listed, _)| listed == id),
                    "{id:#x} names a part of both {} and {}, which read one register",
                    one.name(),
                    other.name()
                );
            }
        }
    }
}

/// A single-bank family answers its one lock for ANY address, including one outside its own map.
///
/// **THIS IS THE CASE A RANGE TEST WOULD GET WRONG.** The L0's and the U5's unlock primitives ignore
/// the address entirely, so the entry exists to hang one lock on rather than to be matched against.
/// Were this filtered by range, an image based anywhere unexpected would come back with NO banks,
/// nothing would be unlocked, and the failure would arrive after the erase rather than before it.
#[test]
fn a_single_bank_family_answers_its_one_lock_whatever_the_address() {
    let l0 = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    assert_eq!(l0.banks_covering(L0_FLASH, 64), vec![STM32L0_FLASH_BASE]);
    assert_eq!(l0.banks_covering(0x2000_0000, 4), vec![STM32L0_FLASH_BASE]);
    assert_eq!(l0.banks_covering(L0_FLASH, 0), vec![STM32L0_FLASH_BASE]);

    let u5 = StProbe::new(FakeL0::new(), crate::StFamily::U5.plan());
    assert_eq!(
        u5.banks_covering(STM32U5_FLASH_BASE, 4 * 1024 * 1024),
        vec![STM32U5_FLASH_BASE]
    );
}

/// The H7 has two locks and an image takes exactly the ones it reaches.
///
/// **UNLOCKING BANK 1 LEAVES BANK 2 LOCKED**, and a write to a locked bank does nothing while
/// reporting success -- so both an image that wrongly takes two locks and one that wrongly takes
/// one are defects, and only the second has a symptom. The three cases are entirely below the join,
/// spanning it, and entirely above it, plus the boundary itself in both directions.
#[test]
fn an_h7_image_takes_exactly_the_banks_it_reaches() {
    let h7 = StProbe::new(FakeL0::new(), crate::StFamily::H7.plan());
    let one_bank = STM32H7_BANK2_BASE - STM32H7_FLASH_BASE;

    assert_eq!(
        h7.banks_covering(STM32H7_FLASH_BASE, 64 * 1024),
        vec![STM32H7_FLASH_BASE],
        "an image inside bank 1 must not unlock bank 2"
    );
    assert_eq!(
        h7.banks_covering(STM32H7_BANK2_BASE, 64 * 1024),
        vec![STM32H7_BANK2_BASE],
        "an image inside bank 2 must not unlock bank 1"
    );
    assert_eq!(
        h7.banks_covering(STM32H7_FLASH_BASE, one_bank + 16),
        vec![STM32H7_FLASH_BASE, STM32H7_BANK2_BASE],
        "an image spanning the join must unlock BOTH"
    );
    assert_eq!(
        h7.banks_covering(STM32H7_FLASH_BASE, one_bank),
        vec![STM32H7_FLASH_BASE],
        "ending exactly at the join is bank 1 alone"
    );
    assert_eq!(
        h7.banks_covering(STM32H7_FLASH_BASE, one_bank + 1),
        vec![STM32H7_FLASH_BASE, STM32H7_BANK2_BASE],
        "one byte past the join reaches bank 2"
    );
}

/// Rounding cannot reach a bank the lock walk did not take, in either direction.
///
/// **BOTH WALKS ROUND UP AND THE LOCK WALK DOES NOT**, which is the shape that would leave a write
/// landing in a locked bank -- silently, because a write to a locked H7 bank does nothing and
/// reports success. Two roundings have to be shown safe:
///
/// - the ERASE covers `ceil(len / granule)` granules, so its last address is
///   `base + (granules - 1) * granule`, which is strictly below `base + len` and therefore inside a
///   bank `banks_covering` already took;
/// - the PROGRAM pads up to `program_align`, and the bank span is a whole multiple of that
///   alignment, so the padded end cannot pass a boundary the unpadded length had not reached.
///
/// The second holds only while the alignment divides the bank span, so that is what is asserted --
/// a future part with a bank size that is not a multiple of its write granule breaks it here rather
/// than on a board.
#[test]
fn neither_rounding_can_reach_a_bank_the_lock_walk_did_not_take() {
    let mut h7 = StProbe::new(FakeL0::new(), crate::StFamily::H7.plan());
    let plan = crate::StFamily::H7.plan();
    let one_bank = STM32H7_BANK2_BASE - STM32H7_FLASH_BASE;

    assert_eq!(
        one_bank % plan.program_align,
        0,
        "padding could cross a bank boundary"
    );
    let EraseMap::Stride(granule) = plan.erase else {
        panic!("the H7 erases by a stride")
    };
    assert_eq!(
        one_bank % granule,
        0,
        "a granule could straddle a bank boundary"
    );

    let over = one_bank + 1;
    let last_erase = h7
        .granules_covering(STM32H7_FLASH_BASE, over)
        .expect("a stride walk reads nothing from the part")
        .last()
        .expect("a non-empty image reaches a granule")
        .start;
    assert!(
        last_erase >= STM32H7_BANK2_BASE,
        "this case is meant to reach bank 2"
    );
    assert!(
        h7.banks_covering(STM32H7_FLASH_BASE, over)
            .contains(&STM32H7_BANK2_BASE),
        "the erase reaches bank 2 and the lock walk did not take it"
    );

    let last_erase = h7
        .granules_covering(STM32H7_FLASH_BASE, one_bank)
        .expect("a stride walk reads nothing from the part")
        .last()
        .expect("a non-empty image reaches a granule")
        .start;
    assert!(last_erase < STM32H7_BANK2_BASE);
    assert_eq!(
        h7.banks_covering(STM32H7_FLASH_BASE, one_bank),
        vec![STM32H7_FLASH_BASE]
    );
}

/// The padding byte is the family's own erased value, and the L0 is the one that differs.
///
/// The L0 pads with zero so its programmer SKIPS the padding and leaves those cells erased; a
/// ones-erasing part pads with `0xFF` and writes the granule once. Either constant written in
/// directly would be a defect on the other family, so this asserts that they really do differ --
/// a test that only checked each value against itself would pass with one hard-coded byte.
#[test]
fn the_padding_byte_is_the_erased_one_and_the_l0_is_the_odd_family() {
    let tail = |family: crate::StFamily| {
        let plan = family.plan();
        let padded = padded_to_program_granule(&[0xA5], plan);
        assert_eq!(padded[0], 0xA5, "{}: the image's own byte is kept", family.name());
        assert_eq!(padded.len(), plan.program_align as usize, "{}: one whole granule", family.name());
        *padded.last().expect("padded")
    };

    assert_eq!(
        tail(crate::StFamily::L0),
        0x00,
        "the L0 erases to zero -- RM0377 3.3.4"
    );
    assert_eq!(tail(crate::StFamily::H7), 0xff);
    assert_eq!(tail(crate::StFamily::U5), 0xff);
    assert_ne!(
        tail(crate::StFamily::L0),
        tail(crate::StFamily::H7),
        "the difference between the families is the whole reason the field exists"
    );
}

/// An EDBG route resolves within the EDBG's vendor and the KIT's product id, never by vendor alone.
///
/// **THE FILTER IS WHAT MAKES THE SERIAL LADDER MEAN ANYTHING HERE.** Every Xplained board on a
/// bench is `03eb:something`, and three kits share `0x2111`, so a route that narrowed only to the
/// vendor would treat every attached Microchip kit as one candidate pool. The pair narrows to a kit
/// family and the serial settles the board -- which is the micro:bit DAPLink's rule and the
/// ST-LINK's, not the Pico's.
#[test]
fn an_edbg_route_narrows_to_the_kit_and_not_to_the_vendor() {
    use crate::{Programmer, SamFamily};
    let d21 = Programmer::EdbgOnboard {
        family: SamFamily::Samd21,
        probe_id: 0x2169,
    };
    let xpro = Programmer::EdbgOnboard {
        family: SamFamily::Samd21,
        probe_id: 0x2111,
    };
    assert_eq!(d21.usb_identity(), Some((lamella_cmsis_dap_sam::EDBG_VENDOR_ID, 0x2169)));
    assert_eq!(xpro.usb_identity(), Some((lamella_cmsis_dap_sam::EDBG_VENDOR_ID, 0x2111)));
    assert_ne!(d21.usb_identity(), xpro.usb_identity());
    assert!(d21.usb_identity().is_some(), "an on-board debugger has an identity to filter on");
}

/// Every routed Microchip board names a kit product id that its own board file states.
///
/// **THE ROW AND THE BOARD FILE ARE TWO SPELLINGS OF ONE FACT** -- `usb_pid` in
/// `bsp/boards/<board>/board.toml` is where board truth lives, and the row is what the router
/// reads. A row carrying an id the board file does not state would open a debugger that is not on
/// that board.
#[test]
fn the_routed_microchip_kits_carry_their_own_product_ids() {
    use crate::{PROGRAMMING, Programmer};
    let expected = [
        ("microchip-sam-d21-xplained-pro", 0x2169u16),
        ("microchip-sam-d11-xplained-pro", 0x2111),
        ("microchip-sam-d10-xplained-mini", 0x2145),
        ("microchip-sam-w25-xplained-pro", 0x2111),
        ("microchip-sam-e51-curiosity-nano", 0x2175),
        ("microchip-sam-e54-xplained-pro", 0x2111),
        ("microchip-sam4e-xplained-pro", 0x2111),
        ("microchip-sam4n-xplained-pro", 0x2111),
        ("microchip-sam4l8-xplained-pro", 0x2111),
        ("microchip-sam4s-xplained-pro", 0x2111),
        ("arduino-zero", 0x2157),
        ("microchip-sam-d21-curiosity-nano", 0x2175),
        ("microchip-sam-r21-xplained-pro", 0x2111),
    ];
    for (board, id) in expected {
        let row = PROGRAMMING
            .iter()
            .find(|row| row.board == board)
            .unwrap_or_else(|| panic!("{board} has no routing row"));
        match row.programmer {
            Programmer::EdbgOnboard { probe_id, .. } => {
                assert_eq!(probe_id, id, "{board} names the wrong kit product id")
            }
            other => panic!("{board} is routed by {other:?}, not an EDBG"),
        }
    }
    let edbg = PROGRAMMING
        .iter()
        .filter(|row| matches!(row.programmer, Programmer::EdbgOnboard { .. }))
        .count();
    assert_eq!(edbg, expected.len(), "an EDBG row was added without a line in this test");
}

/// The EEFC family is single-plane BY NAME, and every routed board carrying it is single-plane.
///
/// **THE VARIANT'S WHOLE CLAIM IS THAT AN ADDRESS SETTLES WHICH CONTROLLER TO DRIVE**, which is only
/// true of a part with one plane behind one EEFC. On a dual-plane part -- an ATSAM4SD32C, say --
/// which controller fronts which window is decided by a `GPNVM` swap bit that no address reveals,
/// and filling one plane's write latch while commanding the other reports success.
///
/// So `microchip-sam4s-xplained-pro` must NOT carry this family: it is the dual-plane part, and it is routed on
/// [`crate::SamFamily::Sam4sDual`] instead. The erase arm refuses at run time on the descriptor's
/// own plane count, and this refuses at the table.
#[test]
fn the_eefc_family_routes_no_dual_plane_board() {
    use crate::{PROGRAMMING, Programmer, SamFamily};
    let eefc: Vec<&str> = PROGRAMMING
        .iter()
        .filter(|row| {
            matches!(
                row.programmer,
                Programmer::EdbgOnboard { family: SamFamily::Sam4Eefc, .. }
            )
        })
        .map(|row| row.board)
        .collect();

    assert!(!eefc.is_empty(), "no board carries this family, so the check proves nothing");
    assert!(
        !eefc.contains(&"microchip-sam4s-xplained-pro"),
        "the SAM4S Xplained Pro carries an ATSAM4SD32C -- two planes, two controllers, chosen by a \
         GPNVM bit rather than by the address: {eefc:?}"
    );
    assert!(eefc.contains(&"microchip-sam4e-xplained-pro") && eefc.contains(&"microchip-sam4n-xplained-pro"), "{eefc:?}");

    let dual: Vec<&str> = PROGRAMMING
        .iter()
        .filter(|row| {
            matches!(
                row.programmer,
                Programmer::EdbgOnboard { family: SamFamily::Sam4sDual, .. }
            )
        })
        .map(|row| row.board)
        .collect();
    assert_eq!(dual, vec!["microchip-sam4s-xplained-pro"], "{dual:?}");
}

/// A route's declared units count the family's own granule, so the same image does not read as
/// eight times longer on one part than another.
#[test]
fn each_family_counts_the_granule_it_actually_programs() {
    use crate::{Programmer, StFamily};
    let probe_id = lamella_stlink::product_id::V2_1;
    let units = |family| Programmer::StlinkOnboard { family, probe_id }.units(1024);

    assert_eq!(units(StFamily::L0), "256 words");
    assert_eq!(units(StFamily::U5), "64 quad-words");
    assert_eq!(units(StFamily::H7), "32 flash words");
}


const C0_FLASH: u32 = 0x0800_0000;
const C0_DBGMCU: u32 = 0x4001_5800;
const C0_FSIZE: u32 = 0x1FFF_75A0;
const C0_REGS: u32 = 0x4002_2000;
/// `DEV_ID` 0x493: the STM32C071, which is the part this row was measured against.
const C0_C071: u32 = 0x493;

/// An STM32C0 modelled as its CONTROLLER and its ARRAY.
///
/// **THE ARRAY STARTS AT 0xFF**, which is what erased means here -- the opposite of the FakeL0
/// above, and the reason these two fakes cannot share an initialiser.
///
/// **AND IT ENFORCES THE WRITE-ONCE RULE, because the real controller does.** RM0490 raises PROGERR
/// when a double word to be programmed does not currently read all ones. A fake that silently
/// accepted a second write would let a backend that programs without erasing pass here and fail on
/// silicon, which is the shape of hole a fake is supposed to close rather than open.
struct FakeC0 {
    log: Vec<&'static str>,
    dev_id: u32,
    /// The value FSIZER's LOW halfword reports, in Kbytes.
    flash_kb: u32,
    flash: Vec<u8>,
    locked: bool,
    cr: u32,
    sr: u32,
    dhcsr: Dhcsr,
}

impl FakeC0 {
    fn new() -> Self {
        FakeC0 {
            dhcsr: Dhcsr::default(),
            log: Vec::new(),
            dev_id: C0_C071,
            flash_kb: 128,
            flash: vec![0xff; 128 * 1024],
            locked: true,
            cr: 1 << 31,
            sr: 0,
        }
    }

    fn array_untouched(&self, original: &[u8]) -> bool {
        self.flash == original
    }

    fn offset(&self, address: u32) -> Option<usize> {
        let end = C0_FLASH + self.flash.len() as u32;
        (C0_FLASH..end)
            .contains(&address)
            .then(|| (address - C0_FLASH) as usize)
    }
}

impl TargetAccess for FakeC0 {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }

    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x0bc1_1477)
    }

    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        match address {
            C0_DBGMCU => Ok((0x1001 << 16) | 0x6000 | self.dev_id),
            C0_FSIZE => Ok(0xffff_0000 | self.flash_kb),
            a if a == C0_REGS + 0x10 => Ok(self.sr),
            a if a == C0_REGS + 0x14 => Ok(self.cr),
            a => match self.offset(a) {
                Some(at) => Ok(u32::from_le_bytes([
                    self.flash[at],
                    self.flash[at + 1],
                    self.flash[at + 2],
                    self.flash[at + 3],
                ])),
                None => Err(ProbeError::Device("FakeC0: read outside the model")),
            },
        }
    }

    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off".into());
            }
            return Ok(());
        }
        match address {
            a if a == C0_REGS + 0x008 => {
                if value == 0xCDEF_89AB {
                    self.locked = false;
                    self.cr &= !(1 << 31);
                }
                Ok(())
            }
            a if a == C0_REGS + 0x010 => {
                self.sr &= !value;
                Ok(())
            }
            a if a == C0_REGS + 0x014 => {
                self.cr = value;
                if value & (1 << 31) != 0 {
                    self.locked = true;
                }
                if value & (1 << 1) != 0 && value & (1 << 16) != 0 {
                    if self.locked {
                        self.sr |= 1 << 4;
                        return Ok(());
                    }
                    let page = (value >> 3) & 0x7f;
                    let at = (page * 2048) as usize;
                    if at + 2048 <= self.flash.len() {
                        self.flash[at..at + 2048].fill(0xff);
                        self.log.push("erase_page");
                        self.sr |= 1;
                    } else {
                        self.sr |= 1 << 4;
                    }
                }
                Ok(())
            }
            a => {
                let Some(at) = self.offset(a) else {
                    return Err(ProbeError::Device("FakeC0: write outside the model"));
                };
                if self.cr & 1 == 0 {
                    self.sr |= 1 << 7;
                    return Ok(());
                }
                if self.locked {
                    self.sr |= 1 << 4;
                    return Ok(());
                }
                let current = u32::from_le_bytes([
                    self.flash[at],
                    self.flash[at + 1],
                    self.flash[at + 2],
                    self.flash[at + 3],
                ]);
                if current != 0xffff_ffff && value != 0 {
                    self.sr |= 1 << 3;
                    return Ok(());
                }
                self.flash[at..at + 4].copy_from_slice(&value.to_le_bytes());
                self.log.push("program_word");
                self.sr |= 1;
                Ok(())
            }
        }
    }

    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + (i as u32) * 4)?;
        }
        Ok(())
    }

    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halt();
        self.log.push("halt");
        Ok(())
    }

    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.reset_and_run();
        self.log.push("reset_and_run");
        Ok(())
    }

    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + (index * 4) as u32, *word)?;
        }
        Ok(())
    }
    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        unreachable!("byte access is not part of the C0 flashing path")
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        unreachable!("byte access is not part of the C0 flashing path")
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        unreachable!("halfword access is not part of the C0 flashing path")
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        unreachable!("a C0 programs a DOUBLE WORD; a halfword write would be SIZERR on the part")
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        unreachable!("a flashing backend leaves the part through reset_and_run, not resume")
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    /// The hand-back that ends a write reads the halt state, so the fake reports it.
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        unreachable!("a flashing backend does not drive the reset line directly")
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        self.log.push("clear_breakpoints".into());
        Ok(())
    }
    fn call_target(
        &mut self,
        _address: u32,
        _args: &[u32],
        _frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        unreachable!("a C0 is programmed straight over SWD; no loader runs on the target")
    }
}

/// The whole contract, end to end, against a part that enforces its own write-once rule.
#[test]
fn a_c0_image_is_identified_erased_programmed_and_read_back() {
    let image: Vec<u8> = (0..20u8).map(|i| i.wrapping_mul(7)).collect();
    let mut backend = StProbe::new(FakeC0::new(), crate::StFamily::C0.plan());

    let report = flash(
        &mut backend,
        &Image {
            bytes: &image,
            base: C0_FLASH,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the sequence completes");

    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(report.identity.value, u64::from(C0_C071));
    assert!(
        report.identity.what.contains("not this board"),
        "{}",
        report.identity.what
    );
    assert_eq!(&backend.target.flash[..20], &image[..]);
    assert_eq!(&backend.target.flash[20..24], &[0xff; 4]);
}

/// Identify precedes the erase, and a part that is not a C0 never reaches it.
#[test]
fn a_foreign_dev_id_is_refused_before_a_c0_is_erased() {
    let mut backend = StProbe::new(FakeC0::new(), crate::StFamily::C0.plan());
    backend.target.dev_id = 0x447;
    let original = backend.target.flash.clone();

    let error = flash(
        &mut backend,
        &Image {
            bytes: &[1, 2, 3, 4],
            base: C0_FLASH,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("an L0's DEV_ID is not a C0's");
    assert!(format!("{error}").contains("0x447"), "{error}");
    assert!(backend.target.array_untouched(&original));
    assert!(
        !backend.target.log.contains(&"halt"),
        "halted before the refusal"
    );
    assert!(
        !backend.target.log.contains(&"erase_page"),
        "{:?}",
        backend.target.log
    );
}

/// The reserved nibble is modelled, so a backend masking sixteen bits fails HERE.
///
#[test]
fn the_identity_reads_twelve_bits_and_not_sixteen() {
    let mut backend = StProbe::new(FakeC0::new(), crate::StFamily::C0.plan());
    let raw = backend
        .target
        .read_word(C0_DBGMCU)
        .expect("the part answers");
    assert_eq!(raw, 0x1001_6493, "the word a NUCLEO-C071RB returns");
    assert_ne!(
        raw & 0xffff,
        C0_C071,
        "sixteen bits is the wrong width on this family"
    );

    let identity = backend.identify().expect("twelve bits decode");
    assert_eq!(identity.value, u64::from(C0_C071));
}

/// The bound is on where the page walk REACHES, not on how many bytes the image holds.
///
#[test]
fn a_c0_image_whose_pages_leave_the_array_is_refused_even_though_its_length_fits() {
    let mut backend = StProbe::new(FakeC0::new(), crate::StFamily::C0.plan());
    backend.target.flash_kb = 4;
    backend.target.flash = vec![0xff; 4 * 1024];
    let original = backend.target.flash.clone();

    let image = vec![0x5au8; 4096];
    let error = backend
        .erase(&Image {
            bytes: &image,
            base: C0_FLASH + STM32C0_PAGE,
        })
        .expect_err("the walk runs a page past the end of a 4 KB array");
    let text = format!("{error}");
    assert!(
        text.contains("4 KB"),
        "the error names the part's own answer: {text}"
    );
    assert!(backend.target.array_untouched(&original));
    assert!(
        !backend.target.log.contains(&"halt"),
        "halted before the refusal"
    );
    assert!(
        !backend.target.log.contains(&"erase_page"),
        "{:?}",
        backend.target.log
    );
}

/// An image larger than the fitted flash is refused before the first page erase.
#[test]
fn a_c0_image_larger_than_its_fitted_flash_is_refused_before_the_erase() {
    let mut backend = StProbe::new(FakeC0::new(), crate::StFamily::C0.plan());
    backend.target.flash_kb = 2;
    backend.target.flash = vec![0xff; 2 * 1024];
    let original = backend.target.flash.clone();

    let error = flash(
        &mut backend,
        &Image {
            bytes: &vec![0x11u8; 4096],
            base: C0_FLASH,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("4096 bytes do not fit in 2 KB");
    assert!(format!("{error}").contains("2 KB"), "{error}");
    assert!(backend.target.array_untouched(&original));
    assert!(
        !backend.target.log.contains(&"erase_page"),
        "{:?}",
        backend.target.log
    );
}

/// `Allow` can pin the sub-family, and a part outside it is refused between identify and erase.
#[test]
fn a_permission_naming_another_c0_sub_family_refuses_before_the_erase() {
    let mut backend = StProbe::new(FakeC0::new(), crate::StFamily::C0.plan());
    let original = backend.target.flash.clone();
    let only_c031 = Allow::Identities(vec![0x453]);

    let error = flash(
        &mut backend,
        &Image {
            bytes: &[1, 2, 3, 4],
            base: C0_FLASH,
        },
        VerifyPolicy::ReadBack,
        &only_c031,
    )
    .expect_err("a C071 is not a C031");
    assert!(backend.target.array_untouched(&original), "{error}");
    assert!(
        !backend.target.log.contains(&"erase_page"),
        "{:?}",
        backend.target.log
    );
}

/// The part enforces write-once, so programming without erasing FAILS rather than quietly
/// corrupting -- and this asserts the fake is strict enough to prove that.
#[test]
fn programming_a_double_word_that_is_not_erased_is_refused_by_the_part() {
    let mut backend = StProbe::new(FakeC0::new(), crate::StFamily::C0.plan());
    backend.target.flash[..8].copy_from_slice(&[0xaa; 8]);

    let error = backend
        .program(&Image {
            bytes: &[1, 2, 3, 4, 5, 6, 7, 8],
            base: C0_FLASH,
        })
        .expect_err("the target double word is not erased");
    assert!(format!("{error}").contains("PROGERR"), "{error}");
}


/// The FLASHCALW user interface -- Atmel-42023H section 14, and the offsets its register map gives.
///
/// **THESE ARE WRITTEN OUT HERE RATHER THAN IMPORTED, and that is deliberate**: the driver keeps
/// them private, and a fake that reached for the driver's own constants would agree with it by
/// construction. Reading them out of the datasheet a second time is what makes this a check.
const L4W_BASE: u32 = lamella_cmsis_dap_sam::SAM4L_FLASHCALW;
const L4W_FCMD: u32 = L4W_BASE + 0x04;
const L4W_FSR: u32 = L4W_BASE + 0x08;
const L4W_FPR: u32 = L4W_BASE + 0x0c;
const L4W_MAINT0: u32 = L4W_BASE + 0x420;
/// WARNING: `0xA5`. An EEFC's key is `0x5A` -- the same two nibbles, swapped -- so the fake
/// REFUSES a wrong key rather than ignoring the field. A permissive fake would pass a driver that
/// had copied its neighbour's constant, which is the single most likely mistake in this file.
const L4W_KEY: u32 = 0xa5 << 24;
const L4W_CMD_WP: u32 = 1;
const L4W_CMD_EP: u32 = 2;
const L4W_CMD_CPB: u32 = 3;
const L4W_CMD_QPR: u32 = 12;
const L4W_FRDY: u32 = 1 << 0;
const L4W_LOCKE: u32 = 1 << 2;
const L4W_PROGE: u32 = 1 << 3;
const L4W_SECURITY: u32 = 1 << 4;
const L4W_QPRR: u32 = 1 << 5;
const L4W_LOCK0: u32 = 16;
/// `PSZ` = 4 is a 512-byte page (32 << 4), which is what an ATSAM4LC8C reports.
const L4W_PSZ: u32 = 4;
/// `FSZ` = 3 is 32 KB -- 64 pages of 512, so the array is small enough to hold in a test and still
/// divides the sixteen lock regions evenly, at four pages each.
const L4W_FSZ: u32 = 3;
const L4W_PAGE: usize = 512;
const L4W_PAGES: usize = 64;
/// The CHIPID an ATSAM4LC8C actually answers, read off the board rather than off a table.
///
/// **THE EXID IS THE POINT.** `sam4_identify`'s SAM4L rows are the 48-pin LS parts and this pair is
/// not among them, so the exact-member lookup returns `None` for the one part this route was
/// measured on. The family guard is what accepts it, and this constant is why that matters.
/// What the backend calls itself in these tests. The real string comes from the ROUTE, and which
/// route reached a given controller is not what any test below is about.
const SAM_TEST_MECHANISM: &str = "a fake probe, by the part's own flash controller";
const L4W_CIDR: u32 = 0xab0b_0ae0;
const L4W_EXID: u32 = 0x1400_000f;
/// The ATSAM4LS8's pair, which IS on the member table -- the control for the family guard.
const L4W_LS8_EXID: u32 = 0x1200_0002;

/// A SAM4L modelled as its controller, its array, its page buffer AND its cache.
struct FakeSam4l {
    log: Vec<&'static str>,
    /// The array as the part holds it.
    flash: Vec<u8>,
    /// What a read over the wire sees, which is NOT the array until `MAINT0.INVALL` is written.
    ///
    /// **A REAL PicoCache ONLY HOLDS LINES SOMETHING HAS READ, so this is stricter than the part**
    /// -- every read is stale here, where on silicon only some are. Stricter is the right direction
    /// for a test: it makes the invalidate mandatory instead of usually-unnecessary, and "usually"
    /// is how a missing invalidate survives a test suite and fails on a bench.
    cache: Vec<u8>,
    /// The page buffer. **It can only clear bits and a write does not reset it**, which is the
    /// whole reason `Clear Page Buffer` is mandatory before every fill.
    buffer: Vec<u8>,
    /// `FSR` bits 31:16, one per lock region.
    locks: u16,
    secure: bool,
    /// Latched `PROGE` / `LOCKE`, cleared by a read of `FSR` as the real register is.
    errors: u32,
    /// The last `QPR` result, reported in `FSR.QPRR`.
    qpr: bool,
    /// What `CHIPID_EXID` answers. Settable because the two SAM4L pairs that matter here differ in
    /// this field alone: the fitted LC8C is not on the member table and an LS8 is.
    exid: u32,
    dhcsr: Dhcsr,
}

impl FakeSam4l {
    fn new() -> Self {
        FakeSam4l {
            dhcsr: Dhcsr::default(),
            log: Vec::new(),
            flash: vec![0xff; L4W_PAGE * L4W_PAGES],
            cache: vec![0xff; L4W_PAGE * L4W_PAGES],
            buffer: vec![0xff; L4W_PAGE],
            locks: 0,
            secure: false,
            errors: 0,
            qpr: false,
            exid: L4W_EXID,
        }
    }

    /// Commit the page buffer, the way flash commits: bits go from one to zero and never back.
    fn write_page(&mut self, page: usize) {
        let at = page * L4W_PAGE;
        let Some(target) = self.flash.get_mut(at..at + L4W_PAGE) else {
            self.errors |= L4W_PROGE;
            return;
        };
        for (cell, fill) in target.iter_mut().zip(self.buffer.iter()) {
            *cell &= *fill;
        }
        self.log.push("write_page");
    }
}

impl TargetAccess for FakeSam4l {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x2ba0_1477)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }

    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        match address {
            lamella_cmsis_dap_sam::SAM4_CHIPID_CIDR => Ok(L4W_CIDR),
            lamella_cmsis_dap_sam::SAM4_CHIPID_EXID => Ok(self.exid),
            L4W_FPR => Ok((L4W_PSZ << 8) | L4W_FSZ),
            L4W_FSR => {
                let mut fsr = L4W_FRDY | self.errors | (u32::from(self.locks) << L4W_LOCK0);
                if self.secure {
                    fsr |= L4W_SECURITY;
                }
                if self.qpr {
                    fsr |= L4W_QPRR;
                }
                self.errors = 0;
                Ok(fsr)
            }
            _ if (address as usize) < self.cache.len() => {
                let at = address as usize;
                let mut word = [0u8; 4];
                word.copy_from_slice(
                    self.cache
                        .get(at..at + 4)
                        .ok_or(ProbeError::Device("read past the array"))?,
                );
                Ok(u32::from_le_bytes(word))
            }
            _ => Err(ProbeError::Device(
                "read of an address this fake does not model",
            )),
        }
    }

    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off".into());
            }
            return Ok(());
        }
        match address {
            L4W_MAINT0 => {
                if value & 1 != 0 {
                    self.cache.copy_from_slice(&self.flash);
                    self.log.push("invalidate_cache");
                }
                Ok(())
            }
            L4W_FCMD => {
                if value & 0xff00_0000 != L4W_KEY {
                    self.errors |= L4W_PROGE;
                    self.log.push("bad_key");
                    return Ok(());
                }
                let page = ((value >> 8) & 0xffff) as usize;
                let region = (page * L4W_LOCK0 as usize) / L4W_PAGES;
                let locked = self.locks & (1 << region) != 0;
                match value & 0x3f {
                    L4W_CMD_CPB => {
                        self.buffer.iter_mut().for_each(|byte| *byte = 0xff);
                        self.log.push("clear_page_buffer");
                    }
                    L4W_CMD_EP if locked => {
                        self.errors |= L4W_LOCKE;
                        self.log.push("erase_locked");
                    }
                    L4W_CMD_EP => {
                        let at = page * L4W_PAGE;
                        match self.flash.get_mut(at..at + L4W_PAGE) {
                            Some(span) => {
                                span.iter_mut().for_each(|byte| *byte = 0xff);
                                self.log.push("erase_page");
                            }
                            None => self.errors |= L4W_PROGE,
                        }
                    }
                    L4W_CMD_WP if locked => {
                        self.errors |= L4W_LOCKE;
                        self.log.push("write_locked");
                    }
                    L4W_CMD_WP => self.write_page(page),
                    L4W_CMD_QPR => {
                        let at = page * L4W_PAGE;
                        self.qpr = self
                            .flash
                            .get(at..at + L4W_PAGE)
                            .is_some_and(|span| span.iter().all(|byte| *byte == 0xff));
                        self.log.push("quick_page_read");
                    }
                    _ => self.errors |= L4W_PROGE,
                }
                Ok(())
            }
            _ if (address as usize) < self.flash.len() => {
                let at = (address as usize) % L4W_PAGE;
                let slot = self
                    .buffer
                    .get_mut(at..at + 4)
                    .ok_or(ProbeError::Device("fill past the page buffer"))?;
                for (cell, byte) in slot.iter_mut().zip(value.to_le_bytes()) {
                    *cell &= byte;
                }
                Ok(())
            }
            _ => Err(ProbeError::Device(
                "write to an address this fake does not model",
            )),
        }
    }

    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + (index * 4) as u32)?;
        }
        Ok(())
    }

    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + (index * 4) as u32, *word)?;
        }
        Ok(())
    }

    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halt();
        self.log.push("halt");
        Ok(())
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.reset_and_run();
        self.log.push("reset_and_run");
        Ok(())
    }

    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        unreachable!("a flashing backend leaves the part through reset_and_run, not resume")
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    /// The hand-back that ends a write reads the halt state, so the fake reports it.
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        unreachable!("a flashing backend does not drive the reset line directly")
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        self.log.push("clear_breakpoints".into());
        Ok(())
    }
    fn call_target(
        &mut self,
        _address: u32,
        _args: &[u32],
        _frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        unreachable!("a flashing backend does not run code on the target")
    }
}

/// Two pages whose second would be destroyed by a missing Clear Page Buffer.
///
/// **THE VALUES ARE THE TEST.** The page buffer only clears bits, so a fill that skipped the clear
/// would commit `0xF0 & 0x0F` -- zero -- for every byte of the second page. Two pages of the same
/// pattern would come out right either way and prove nothing.
fn sam4l_image() -> Vec<u8> {
    let mut bytes = vec![0xf0u8; L4W_PAGE];
    bytes.extend(std::iter::repeat_n(0x0fu8, L4W_PAGE));
    bytes
}

/// The same validation the nRF and L0 backends get: a REAL part's primitives, composed by the
/// contract, in the order the contract guarantees.
#[test]
fn the_sam4l_primitives_compose_into_the_contracts_order() {
    let bytes = sam4l_image();
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    let report = flash(
        &mut backend,
        &Image { bytes: &bytes, base: 0 },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the sequence runs");

    assert!(matches!(report.verification, Verification::ReadBack));
    assert_eq!(
        backend.target.log,
        vec![
            "halt",
            "erase_page",
            "invalidate_cache",
            "erase_page",
            "invalidate_cache",
            "clear_page_buffer",
            "write_page",
            "invalidate_cache",
            "clear_page_buffer",
            "write_page",
            "invalidate_cache",
            "clear_breakpoints",
            "reset_and_run",
            "clear_breakpoints",
            "halting_debug_off",
        ],
        "{:?}",
        backend.target.log
    );
}

/// The second page is the image, not the image ANDed with the page before it.
///
/// **THIS IS THE DEFECT THE DRIVER'S OWN HEADER WARNS ABOUT, MADE INTO A CHECK.** The page buffer
/// is not reset by a write, so an implementation that issued `Clear Page Buffer` once -- or never,
/// since the buffer starts erased -- programs its FIRST page correctly and silently corrupts every
/// one after it. A single-page test passes against exactly that bug.
#[test]
fn every_page_is_cleared_before_its_fill_so_the_second_is_not_anded_with_the_first() {
    let bytes = sam4l_image();
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    flash(
        &mut backend,
        &Image { bytes: &bytes, base: 0 },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the sequence runs");

    assert_eq!(&backend.target.flash[..L4W_PAGE], &[0xf0u8; L4W_PAGE], "the first page");
    assert_eq!(
        &backend.target.flash[L4W_PAGE..L4W_PAGE * 2],
        &[0x0fu8; L4W_PAGE],
        "the second page, which is the one a missing clear destroys"
    );
    assert_eq!(
        backend.target.log.iter().filter(|step| **step == "clear_page_buffer").count(),
        2
    );
}

/// The verify reads the ARRAY, which on this family means the cache has to be invalidated first.
///
/// **A READ AFTER A PROGRAM IS NOT A VERIFICATION ON THIS FAMILY UNTIL THE CACHE IS INVALIDATED.**
/// The array can be correct while every read over the MEM-AP returns `0xFFFFFFFF`, whose first
/// reading is "the write silently failed". No other SAM in this file behaves this way, so every
/// habit built on the others says a read-back is the verification.
#[test]
fn a_verify_on_this_family_is_only_a_verify_once_the_cache_is_invalidated() {
    let bytes = sam4l_image();
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    let report = flash(
        &mut backend,
        &Image { bytes: &bytes, base: 0 },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the sequence runs");

    assert!(matches!(report.verification, Verification::ReadBack));
    assert_eq!(backend.target.cache, backend.target.flash);
}

/// A locked region is refused BEFORE the erase, and the array is the witness.
///
/// **THERE IS NO UNLOCK ON THIS ROUTE**, so a lock is a refusal rather than something to work
/// around -- and a lock violation discovered on page 40 has already destroyed pages 0 to 39. The
/// check is a read of a register the part already answers, placed before the halt.
#[test]
fn a_locked_region_is_refused_before_anything_is_erased() {
    let bytes = sam4l_image();
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    backend.target.locks = 0b1;
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: 0 },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("region 0 is locked");

    assert!(format!("{error}").contains("lock regions [0]"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was erased");
    assert!(!backend.target.log.contains(&"halt"), "{:?}", backend.target.log);
}

/// A locked region the image does not reach is not this write's problem.
///
/// **THE OPPOSITE ERROR IS AS REAL AS THE ONE ABOVE**: refusing on any lock bit anywhere would make
/// a part with its bootloader region locked unflashable everywhere else, which is the normal state
/// of a shipped board rather than an exceptional one.
#[test]
fn a_locked_region_the_image_never_reaches_does_not_refuse_the_write() {
    let bytes = sam4l_image();
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    backend.target.locks = 1 << 15;
    flash(
        &mut backend,
        &Image { bytes: &bytes, base: 0 },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the image is nowhere near region 15");
}

/// A protected part says so rather than failing at its first command.
#[test]
fn a_protected_part_is_refused_before_anything_is_erased() {
    let bytes = sam4l_image();
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    backend.target.secure = true;
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: 0 },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("the part is protected");

    assert!(format!("{error}").contains("FSR.SECURITY"), "{error}");
    assert!(format!("{error}").contains("chip-erase"), "{error}");
    assert!(!backend.target.log.contains(&"halt"), "{:?}", backend.target.log);
}

/// An image whose pages leave the array is refused before the halt, on the geometry the PART
/// reports rather than on a size written down here.
///
#[test]
fn a_sam4l_image_whose_pages_leave_the_array_is_refused_before_the_halt() {
    let bytes = vec![0xa5u8; L4W_PAGE * 4];
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    let base = ((L4W_PAGES - 3) * L4W_PAGE) as u32;
    let error = backend
        .erase(&Image { bytes: &bytes, base })
        .expect_err("the walk leaves the array");

    let text = format!("{error}");
    assert!(text.contains("32 KB"), "the part's own figure: {text}");
    assert!(text.contains("64 pages"), "and the figure it derived: {text}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was erased");
    assert!(!backend.target.log.contains(&"halt"), "{:?}", backend.target.log);
}

/// And the same bound reached the way a real deploy would reach it: an image longer than the
/// fitted array, starting where every image starts.
#[test]
fn a_sam4l_image_longer_than_the_fitted_array_is_refused_through_the_contract() {
    let bytes = vec![0xa5u8; L4W_PAGE * (L4W_PAGES + 1)];
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: 0 },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("the image is a page longer than the part");

    assert!(format!("{error}").contains("32 KB"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was erased");
}

/// An image that starts inside a page is refused rather than rounded.
///
/// **NEITHER ROUNDING IS SAFE.** Erasing the page the image starts inside destroys what is in front
/// of it; not erasing it leaves bits that cannot be set. A page is both the erase granule and the
/// write unit here, so there is no third option to fall back on.
#[test]
fn a_sam4l_image_that_starts_inside_a_page_is_refused_rather_than_rounded() {
    let bytes = vec![0xa5u8; 16];
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    let error = backend
        .erase(&Image { bytes: &bytes, base: 4 })
        .expect_err("the base is not a page boundary");

    assert!(format!("{error}").contains("page is 512"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was erased");
    assert!(!backend.target.log.contains(&"halt"), "{:?}", backend.target.log);
}

/// The part this route was measured on is accepted by FAMILY, and the member table does not name
/// it.
///
/// **THE EXACT-MEMBER LOOKUP MISSES THE ONE BOARD THAT CARRIES THIS FAMILY**, which is not a gap in
/// the table: `sam4_identify`'s SAM4L rows are the 48-pin ATSAM4LS parts that Atmel-42023H table
/// 9-1 tabulates, and a 100-pin LC part shares their CIDR while reporting a different EXID. So the
/// guard has to be the CIDR, which is what that crate documents, and the member is only the report.
#[test]
fn the_fitted_part_is_accepted_by_family_where_the_member_table_cannot_name_it() {
    assert_eq!(
        lamella_cmsis_dap_sam::sam4_identify(L4W_CIDR, L4W_EXID),
        None,
        "the ATSAM4LC8C is not on the member table, which is why the family guard exists"
    );
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM);
    let identity = backend.identify().expect("the CIDR names the family");
    assert_eq!(identity.value, u64::from(L4W_CIDR));
    assert!(identity.what.contains("SAM4L"), "{}", identity.what);
    assert!(identity.what.contains("not this board"), "{}", identity.what);
}

/// An EEFC route pointed at a SAM4L refuses rather than driving it.
///
/// **`sam4_identify` WILL NAME A SAM4L TO A CALLER DRIVING AN EEFC**, and its own table carries a
/// warning saying so in words. While the identify here consulted that lookup alone, a SAM4L
/// satisfied the EEFC route -- and an EEFC route drives `0x400E0A00`, where a SAM4L's flash
/// controller is not. Naming the families a route drives is what turns that warning into a refusal.
#[test]
fn an_eefc_route_refuses_a_sam4l_rather_than_driving_it() {
    let mut target = FakeSam4l::new();
    target.exid = L4W_LS8_EXID;
    assert!(
        lamella_cmsis_dap_sam::sam4_identify(L4W_CIDR, L4W_LS8_EXID).is_some(),
        "an ATSAM4LS8 is on the member table, so a member-only guard would have driven it"
    );

    let mut backend = SamProbe::new(target, crate::SamFamily::Sam4Eefc, SAM_TEST_MECHANISM);
    let error = backend.identify().expect_err("a SAM4L is not an EEFC part");
    assert!(format!("{error}").contains("single-plane SAM4 EEFC"), "{error}");

    let mut ls8 = FakeSam4l::new();
    ls8.exid = L4W_LS8_EXID;
    let identity = SamProbe::new(ls8, crate::SamFamily::Sam4l, SAM_TEST_MECHANISM)
        .identify()
        .expect("the SAM4L route drives a SAM4L");
    assert!(identity.what.contains("ATSAM4LS8"), "{}", identity.what);
}

/// The fake really would catch a missing Clear Page Buffer, which is what makes the test above a
/// check rather than a restatement.
///
/// **A FAKE THAT RESET THE BUFFER ON A WRITE WOULD PASS THE BROKEN DRIVER TOO**, so the model has
/// to be exercised directly: fill, commit, fill again with a different pattern, commit again --
/// with no clear anywhere -- and the second page has to come out as the AND of the two.
#[test]
fn the_page_buffer_ands_and_a_write_does_not_reset_it() {
    let mut target = FakeSam4l::new();
    target.write_words(0, &[0xf0f0_f0f0; L4W_PAGE / 4]).unwrap();
    target.write_word(L4W_FCMD, L4W_KEY | (0 << 8) | L4W_CMD_WP).unwrap();
    target
        .write_words(L4W_PAGE as u32, &[0x0f0f_0f0f; L4W_PAGE / 4])
        .unwrap();
    target.write_word(L4W_FCMD, L4W_KEY | (1 << 8) | L4W_CMD_WP).unwrap();

    assert_eq!(target.flash[0], 0xf0, "the first page is correct even so");
    assert_eq!(
        target.flash[L4W_PAGE], 0x00,
        "and the second is the AND of both -- the corruption a missing clear produces"
    );
}

/// And the key is checked, so a driver carrying an EEFC's `0x5A` reaches nothing.
#[test]
fn the_fake_refuses_the_eefc_key_the_way_the_part_does() {
    let mut target = FakeSam4l::new();
    target.write_word(L4W_FCMD, (0x5a << 24) | L4W_CMD_EP).unwrap();
    assert_eq!(target.log, vec!["bad_key"], "{:?}", target.log);
}

/// The address a route writes an image from and the address its backend expects are ONE fact.
///
/// **TWO ANSWERS TO IT DISAGREE SILENTLY, AND BOTH LOOK RIGHT IN ISOLATION.**
/// `Programmer::flash_base` answers for the route, the backend answers for itself, and
/// `lamella_flash_backend::flash` compares them before it erases anything -- so a mismatch refuses
/// every write as `WrongBase` while nothing on either side is visibly wrong. An EEFC part's base is
/// `0x00400000` and an NVMCTRL part's is `SAM_NVMCTRL_FLASH_BASE`, so a rule stated per VENDOR
/// rather than per FAMILY gets one of them wrong and reads as though it covers both.
///
/// NOTE: this check cannot be made by reading either side, because each is self-consistent on its
/// own. It has to compare them.
#[test]
fn a_routes_flash_base_is_the_one_its_backend_expects() {
    use crate::{PROGRAMMING, Programmer};
    let mut checked = 0;
    for row in PROGRAMMING {
        let Programmer::EdbgOnboard { family, .. } = row.programmer else {
            continue;
        };
        let backend = SamProbe::new(FakeSam4l::new(), family, SAM_TEST_MECHANISM);
        let base = row.programmer.flash_base().unwrap();
        assert_eq!(
            base,
            backend.flash_base(),
            "{} builds its image at {:#010x} and its backend writes from {:#010x}",
            row.board,
            base,
            backend.flash_base()
        );
        checked += 1;
    }
    assert!(checked > 0, "no EDBG row was checked, so this proves nothing");
    assert_ne!(
        crate::SamFamily::Sam4Eefc.flash_base(),
        crate::SamFamily::Samd21.flash_base(),
        "if these agreed, the loop above would pass with the defect still in"
    );
    assert_eq!(crate::SamFamily::Sam4l.flash_base(), 0, "the SAM4L maps its array at zero");
}


const L3X_FCR: u32 = 0x04;
const L3X_FSR: u32 = 0x08;
const L3X_FRR: u32 = 0x0c;
const L3X_KEY: u32 = 0x5a << 24;
const L3X_CMD_GETD: u32 = 0x00;
const L3X_CMD_EWP: u32 = 0x03;
const L3X_CMD_EA: u32 = 0x05;
const L3X_CMD_GLB: u32 = 0x0a;
const L3X_CMD_GGPB: u32 = 0x0d;
const L3X_FRDY: u32 = 1 << 0;
const L3X_FCMDE: u32 = 1 << 1;
const L3X_FLOCKE: u32 = 1 << 2;
/// The value an Arduino Due answers, and the part Atmel-11057 table 29-1 names for it.
const L3X_CIDR: u32 = 0x285e_0a60;
const L3X_PAGES_PER_PLANE: usize = SAM3X_PLANE_SIZE as usize / SAM3X_PAGE;

/// A SAM3X8E modelled as TWO controllers over TWO planes, with a latch buffer each.
struct FakeSam3x {
    log: Vec<String>,
    /// Both planes end to end, indexed from `SAM3X_FLASH0_BASE`, exactly as they are mapped.
    flash: Vec<u8>,
    /// One write latch per controller. **A fill goes here and NOT to the array**, which is what
    /// makes filling one plane's latch while commanding the other a silent success on the part.
    latch: [Vec<u8>; 2],
    /// Words a `GETD` / `GLB` / `GGPB` left for successive `FRR` reads to collect.
    results: Vec<u32>,
    /// Lock bits per controller.
    locks: [u32; 2],
    gpnvm: u32,
    /// Latched `FCMDE` / `FLOCKE`, reported on the next `FSR` read.
    errors: u32,
    cidr: u32,
    dhcsr: Dhcsr,
}

impl FakeSam3x {
    fn new() -> Self {
        FakeSam3x {
            dhcsr: Dhcsr::default(),
            log: Vec::new(),
            flash: vec![0xff; SAM3X_PLANE_SIZE as usize * 2],
            latch: [vec![0xff; SAM3X_PAGE], vec![0xff; SAM3X_PAGE]],
            results: Vec::new(),
            locks: [0, 0],
            gpnvm: 0,
            errors: 0,
            cidr: L3X_CIDR,
        }
    }

    /// Which controller a user-interface address belongs to, or `None` for anything else.
    fn controller(address: u32) -> Option<usize> {
        match address & !0xff {
            SAM3X_EEFC0 => Some(0),
            SAM3X_EEFC1 => Some(1),
            _ => None,
        }
    }

    /// The byte the plane holds, so a test can read the array without going through the cache-free
    /// read path and its offsets.
    fn at(&self, address: u32) -> u8 {
        self.flash[(address - SAM3X_FLASH0_BASE) as usize]
    }
}

impl TargetAccess for FakeSam3x {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x2ba0_1477)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }

    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        if address == SAM3X_CHIPID_CIDR {
            return Ok(self.cidr);
        }
        if address == SAM4_CHIPID_CIDR || address == SAM4_CHIPID_EXID {
            return Err(ProbeError::Device("a SAM4 chip-id read on a SAM3X"));
        }
        if let Some(unit) = FakeSam3x::controller(address & !0xf) {
            let _ = unit;
            return match address & 0xf {
                offset if offset == L3X_FSR => {
                    let fsr = L3X_FRDY | self.errors;
                    self.errors = 0;
                    Ok(fsr)
                }
                offset if offset == L3X_FRR => Ok(if self.results.is_empty() {
                    0
                } else {
                    self.results.remove(0)
                }),
                _ => Err(ProbeError::Device("an EEFC register this fake does not model")),
            };
        }
        let at = address.wrapping_sub(SAM3X_FLASH0_BASE) as usize;
        let mut word = [0u8; 4];
        word.copy_from_slice(
            self.flash
                .get(at..at + 4)
                .ok_or(ProbeError::Device("read of an address this fake does not model"))?,
        );
        Ok(u32::from_le_bytes(word))
    }

    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off".into());
            }
            return Ok(());
        }
        if let Some(unit) = FakeSam3x::controller(address & !0xf) {
            if address & 0xf != L3X_FCR {
                return Err(ProbeError::Device("a write to an EEFC register this fake refuses"));
            }
            if value & 0xff00_0000 != L3X_KEY {
                self.errors |= L3X_FCMDE;
                self.log.push(String::from("bad_key"));
                return Ok(());
            }
            let arg = (value >> 8) & 0xffff;
            match value & 0xff {
                L3X_CMD_GETD => {
                    self.results = vec![
                        1,
                        SAM3X_PLANE_SIZE,
                        SAM3X_PAGE as u32,
                        1,
                        SAM3X_PLANE_SIZE,
                    ];
                    self.log.push(format!("getd{unit}"));
                }
                L3X_CMD_GLB => {
                    self.results = vec![self.locks[unit]];
                    self.log.push(format!("glb{unit}"));
                }
                L3X_CMD_GGPB => {
                    self.results = vec![self.gpnvm];
                    self.log.push(String::from("ggpb"));
                }
                L3X_CMD_EA => {
                    let base = unit * SAM3X_PLANE_SIZE as usize;
                    self.flash[base..base + SAM3X_PLANE_SIZE as usize]
                        .iter_mut()
                        .for_each(|byte| *byte = 0xff);
                    self.log.push(format!("erase_all{unit}"));
                }
                L3X_CMD_EWP => {
                    let page = arg as usize;
                    if page >= L3X_PAGES_PER_PLANE {
                        self.errors |= L3X_FCMDE;
                        self.log.push(format!("ewp{unit}:{page}:out-of-plane"));
                        return Ok(());
                    }
                    if self.locks[unit] & (1 << (page as u32 / SAM3X_LOCK_PAGES)) != 0 {
                        self.errors |= L3X_FLOCKE;
                        self.log.push(format!("ewp{unit}:{page}:locked"));
                        return Ok(());
                    }
                    let at = unit * SAM3X_PLANE_SIZE as usize + page * SAM3X_PAGE;
                    self.flash[at..at + SAM3X_PAGE].copy_from_slice(&self.latch[unit]);
                    self.log.push(format!("ewp{unit}:{page}"));
                }
                _ => self.errors |= L3X_FCMDE,
            }
            return Ok(());
        }
        let at = address.wrapping_sub(SAM3X_FLASH0_BASE) as usize;
        if at >= self.flash.len() {
            return Err(ProbeError::Device("write to an address this fake does not model"));
        }
        let unit = at / SAM3X_PLANE_SIZE as usize;
        let within = at % SAM3X_PAGE;
        self.latch[unit][within..within + 4].copy_from_slice(&value.to_le_bytes());
        Ok(())
    }

    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + (index * 4) as u32)?;
        }
        Ok(())
    }

    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + (index * 4) as u32, *word)?;
        }
        Ok(())
    }

    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halt();
        self.log.push(String::from("halt"));
        Ok(())
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.reset_and_run();
        self.log.push(String::from("reset_and_run"));
        Ok(())
    }

    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        unreachable!("a flashing backend leaves the part through reset_and_run, not resume")
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    /// The hand-back that ends a write reads the halt state, so the fake reports it.
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        unreachable!("a flashing backend does not drive the reset line directly")
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        self.log.push("clear_breakpoints".into());
        Ok(())
    }
    fn call_target(
        &mut self,
        _address: u32,
        _args: &[u32],
        _frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        unreachable!("a flashing backend does not run code on the target")
    }
}

fn sam3x_backend() -> SamProbe<FakeSam3x> {
    SamProbe::new(FakeSam3x::new(), crate::SamFamily::Sam3x, SAM_TEST_MECHANISM)
}

/// The contract's order on a part with no erase command, and the erase step really is empty.
///
/// **THE ABSENCE IS THE ASSERTION.** Every other backend in this module erases in `erase`; here the
/// only thing that step may leave behind is the halt, because a pre-erase pass would erase each
/// page twice and the one bulk erase this part offers takes a whole 256 KB plane.
#[test]
fn the_sam3x_erase_step_erases_nothing_and_the_write_does_it_per_page() {
    let bytes = vec![0x5au8; SAM3X_PAGE * 2];
    let mut backend = sam3x_backend();
    let report = flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM3X_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the sequence runs");

    assert!(matches!(report.verification, Verification::ReadBack));
    assert_eq!(
        backend.target.log,
        vec![
            "ggpb", "getd0", "glb0", "halt",
            "ggpb", "getd0", "glb0",
            "ewp0:0",
            "ewp0:1",
            "clear_breakpoints",
            "reset_and_run",
            "clear_breakpoints",
            "halting_debug_off",
        ],
        "{:?}",
        backend.target.log
    );
    assert!(
        !backend.target.log.iter().any(|step| step.starts_with("erase_all")),
        "{:?}",
        backend.target.log
    );
    assert_eq!(
        backend.target.log.iter().filter(|step| step.starts_with("ewp")).count(),
        2,
        "two pages, written once each: {:?}",
        backend.target.log
    );
    assert_eq!(backend.target.at(SAM3X_FLASH0_BASE), 0x5a);
}

/// An image spanning the plane join is two command sequences, and the page number restarts.
///
/// **THIS IS THE ONE A SINGLE-PLANE TEST CANNOT REACH.** A walk that kept counting pages across the
/// join would command page 1024 of a plane that has 1024 -- and the SAM4S twin of this driver takes
/// `first_page` relative to the PLANE, so the mistake is one argument away in code that reads
/// correctly.
#[test]
fn an_image_across_the_plane_join_switches_controller_and_restarts_the_page_number() {
    let base = SAM3X_FLASH0_BASE + SAM3X_PLANE_SIZE - SAM3X_PAGE as u32;
    let bytes = vec![0xc3u8; SAM3X_PAGE * 2];
    let image = Image { bytes: &bytes, base };
    let mut backend = sam3x_backend();
    backend.erase(&image).expect("the guards pass");
    backend.program(&image).expect("both planes take their share");

    let last_of_plane0 = L3X_PAGES_PER_PLANE - 1;
    assert!(
        backend.target.log.contains(&format!("ewp0:{last_of_plane0}")),
        "{:?}",
        backend.target.log
    );
    assert!(backend.target.log.contains(&String::from("ewp1:0")), "{:?}", backend.target.log);
    assert!(
        !backend.target.log.iter().any(|step| step.contains("out-of-plane")),
        "{:?}",
        backend.target.log
    );
    assert_eq!(backend.target.at(base), 0xc3);
    assert_eq!(backend.target.at(SAM3X_FLASH1_BASE), 0xc3);
    assert_eq!(backend.target.at(base - 1), 0xff, "the page before it is untouched");
}

/// The plane-swap fuse is READ, and a part carrying it set is refused rather than driven.
///
/// **NO ADDRESS REVEALS THIS.** With `GPNVM2` set the two windows exchange controllers, so a route
/// that assumed the reset mapping fills one plane's latch and commits the other -- and every
/// command completes, so the failure is a successful write to the wrong place.
#[test]
fn a_swapped_plane_fuse_is_refused_before_anything_is_written() {
    let bytes = vec![0x5au8; SAM3X_PAGE];
    let mut backend = sam3x_backend();
    backend.target.gpnvm = 1 << SAM3X_GPNVM_PLANE_SWAP;
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM3X_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("the planes are swapped");

    assert!(format!("{error}").contains("plane swap"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was written");
    assert!(
        !backend.target.log.contains(&String::from("halt")),
        "{:?}",
        backend.target.log
    );
}

/// A locked region is refused before the write, and this route does not clear the lock.
///
/// **THERE IS A CLEAR-LOCK COMMAND AND NOT SENDING IT IS THE DECISION.** A lock bit is
/// non-volatile, so clearing one changes somebody's board permanently -- which is not what typing
/// `flash` asked for.
#[test]
fn a_locked_sam3x_region_is_refused_rather_than_unlocked() {
    let bytes = vec![0x5au8; SAM3X_PAGE];
    let mut backend = sam3x_backend();
    backend.target.locks[0] = 0b1;
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM3X_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("region 0 of plane 0 is locked");

    assert!(format!("{error}").contains("lock regions [0]"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was written");
    assert!(!backend.target.log.contains(&String::from("clb0")), "no lock was cleared");
}

/// A locked region in the OTHER plane does not refuse a write that never reaches it.
#[test]
fn a_lock_in_the_far_plane_does_not_refuse_an_image_in_the_near_one() {
    let bytes = vec![0x5au8; SAM3X_PAGE];
    let mut backend = sam3x_backend();
    backend.target.locks[1] = 0xffff;
    flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM3X_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the image is entirely in plane 0, whose controller reports no locks");
    assert!(!backend.target.log.contains(&String::from("glb1")), "{:?}", backend.target.log);
}

/// An image longer than the two planes together is refused before the write.
#[test]
fn a_sam3x_image_past_the_second_plane_is_refused() {
    let bytes = vec![0x5au8; SAM3X_PLANE_SIZE as usize * 2 + SAM3X_PAGE];
    let mut backend = sam3x_backend();
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM3X_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("a page more than the part holds");

    assert!(format!("{error}").contains("512 KB"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was written");
}

/// The SAM3X reads its OWN chip id, at its own address.
///
/// **A SAM4's `CHIPID` IS 0x200 LOWER AND THE FAKE REFUSES IT**, so a reader that carried the SAM4
/// constant across fails here rather than decoding a TWI controller as a chip id.
#[test]
fn the_sam3x_identify_reads_its_own_chipid_address() {
    let identity = sam3x_backend().identify().expect("the part answers");
    assert_eq!(identity.value, u64::from(L3X_CIDR));
    assert!(identity.what.contains("ATSAM3X8E"), "{}", identity.what);

    let mut other = FakeSam3x::new();
    other.cidr = 0x1234_5678;
    let error = SamProbe::new(other, crate::SamFamily::Sam3x, SAM_TEST_MECHANISM)
        .identify()
        .expect_err("not a SAM3X this tree knows");
    assert!(format!("{error}").contains("0x12345678"), "{error}");
}

/// The Due's row is the external-probe variant, and it declares the ambiguity rather than hiding
/// it.
///
/// **AN `EdbgOnboard` ROW WOULD HAVE COMPILED AND BEEN WRONG.** Its `usb_identity` narrows to a
/// debugger soldered to the board, and this board has none -- so a route that answered `Some` here
/// would filter a bench down to whichever kit happened to match and write the Due's image into it.
#[test]
fn the_due_is_routed_by_an_external_probe_and_says_so() {
    use crate::{PROGRAMMING, Programmer};
    let row = PROGRAMMING
        .iter()
        .find(|row| row.board == "arduino-due")
        .expect("arduino-due has a routing row");
    assert!(
        matches!(
            row.programmer,
            Programmer::SamExternalProbe { family: crate::SamFamily::Sam3x }
        ),
        "{:?}",
        row.programmer
    );
    assert_eq!(row.programmer.usb_identity(), None, "this board has no debugger to filter on");
    assert_eq!(row.alternate, None, "and no second route to offer");
    let base = row.programmer.flash_base().unwrap();
    assert_eq!(base, SAM3X_FLASH0_BASE);
    assert_ne!(base, crate::SamFamily::Sam4Eefc.flash_base());
    assert_ne!(base, crate::SamFamily::Samd21.flash_base());
}

/// The fake really would catch a page number that kept counting across the join.
///
/// **THE CONTROL FOR THE CROSSING TEST**, and it is not optional: a fake that wrapped a page number
/// into the next plane -- or into the start of its own -- would pass a route that never switched
/// controller, writing plane 0 twice and reporting success both times.
#[test]
fn the_fake_sam3x_refuses_a_page_number_outside_its_plane() {
    let mut target = FakeSam3x::new();
    let page = L3X_PAGES_PER_PLANE as u32;
    target
        .write_word(SAM3X_EEFC0 + L3X_FCR, L3X_KEY | (page << 8) | L3X_CMD_EWP)
        .unwrap();
    assert!(
        target.log.iter().any(|step| step.ends_with("out-of-plane")),
        "{:?}",
        target.log
    );
    let fsr = target.read_word(SAM3X_EEFC0 + L3X_FSR).unwrap();
    assert_eq!(fsr & L3X_FCMDE, L3X_FCMDE, "{fsr:#x}");
    assert!(target.flash.iter().all(|byte| *byte == 0xff), "and nothing was written");
}

/// And the control for the missing erase pass: `EA` really does take flash the image never covers.
///
/// **THIS IS WHY "ADAPT THE ERASE STEP" IS NOT AVAILABLE ON THIS PART.** The only erase command
/// below a whole plane is the one inside `EWP`, so an erase pass written for any other family here
/// would have to reach for `EA` -- and `EA` is 256 KB.
#[test]
fn erase_all_on_this_part_takes_the_whole_plane_and_not_the_image() {
    let mut target = FakeSam3x::new();
    let far = SAM3X_FLASH0_BASE + SAM3X_PLANE_SIZE - 4;
    target.flash[(far - SAM3X_FLASH0_BASE) as usize] = 0x11;

    target
        .write_word(SAM3X_EEFC0 + L3X_FCR, L3X_KEY | L3X_CMD_EA)
        .unwrap();

    assert_eq!(target.at(far), 0xff, "an erase-all pass would have taken this with it");
}


const L4S_FCR: u32 = 0x04;
const L4S_FSR: u32 = 0x08;
const L4S_FRR: u32 = 0x0c;
const L4S_KEY: u32 = 0x5a << 24;
const L4S_CMD_GETD: u32 = 0x00;
const L4S_CMD_WP: u32 = 0x01;
const L4S_CMD_EPA: u32 = 0x07;
const L4S_CMD_GLB: u32 = 0x0a;
const L4S_CMD_GGPB: u32 = 0x0d;
const L4S_FRDY: u32 = 1 << 0;
const L4S_FCMDE: u32 = 1 << 1;
const L4S_FLOCKE: u32 = 1 << 2;
/// The ATSAM4SD32C's `CHIPID_CIDR`, from the table this tree already carries.
const L4S_CIDR: u32 = 0x29a7_0ee0;
/// The ATSAM4SD32C's plane, which is the only geometry this route accepts.
///
/// **A SMALLER ONE WOULD BE REFUSED AND SHOULD BE**: the plan derives the second plane's window
/// from the first plane's own report and checks it against the published `SAM4S_FLASH1_BASE`, so a
/// made-up plane size lands somewhere the part does not have. The tests carry the 2 MB array that
/// costs, rather than testing a geometry no part has.
const L4S_PLANE: u32 = SAM4S_FLASH1_BASE - SAM4S_FLASH0_BASE;

/// A dual-plane SAM4S modelled as TWO controllers over TWO planes, with a latch buffer each.
struct FakeSam4sDual {
    log: Vec<String>,
    /// Both planes end to end, indexed from `SAM4S_FLASH0_BASE`, as they are mapped.
    flash: Vec<u8>,
    latch: [Vec<u8>; 2],
    results: Vec<u32>,
    /// 128 lock bits per controller.
    locks: [[u32; 4]; 2],
    gpnvm: u32,
    errors: u32,
    plane_size: u32,
    /// What each controller reports for `FL_NB_PLANE`.
    planes: u32,
    page_size: u32,
    /// Whether EEFC1 answers. A single-plane SAM4S has one controller, and an access to the second's
    /// registers is refused as a part with nothing there refuses it.
    second_controller: bool,
    dhcsr: Dhcsr,
}

impl FakeSam4sDual {
    fn new(plane_size: u32) -> Self {
        FakeSam4sDual {
            dhcsr: Dhcsr::default(),
            log: Vec::new(),
            flash: vec![0xff; plane_size as usize * 2],
            latch: [vec![0xff; SAM4S_PAGE], vec![0xff; SAM4S_PAGE]],
            results: Vec::new(),
            locks: [[0; 4]; 2],
            gpnvm: 0,
            errors: 0,
            plane_size,
            planes: 1,
            page_size: SAM4S_PAGE as u32,
            second_controller: true,
        }
    }

    fn controller(address: u32) -> Option<usize> {
        match address & !0xff {
            SAM4S_EEFC0 => Some(0),
            SAM4S_EEFC1 => Some(1),
            _ => None,
        }
    }

    fn at(&self, address: u32) -> u8 {
        self.flash[(address - SAM4S_FLASH0_BASE) as usize]
    }
}

impl TargetAccess for FakeSam4sDual {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x2ba0_1477)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }

    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        if address == SAM4_CHIPID_CIDR {
            return Ok(L4S_CIDR);
        }
        if address == SAM4_CHIPID_EXID {
            return Ok(0);
        }
        if let Some(unit) = FakeSam4sDual::controller(address & !0xf) {
            if unit == 1 && !self.second_controller {
                return Err(ProbeError::Device("no peripheral answers here on a single-plane part"));
            }
            return match address & 0xf {
                offset if offset == L4S_FSR => {
                    let fsr = L4S_FRDY | self.errors;
                    self.errors = 0;
                    Ok(fsr)
                }
                offset if offset == L4S_FRR => Ok(if self.results.is_empty() {
                    0
                } else {
                    self.results.remove(0)
                }),
                _ => Err(ProbeError::Device("an EEFC register this fake does not model")),
            };
        }
        let at = address.wrapping_sub(SAM4S_FLASH0_BASE) as usize;
        let mut word = [0u8; 4];
        word.copy_from_slice(
            self.flash
                .get(at..at + 4)
                .ok_or(ProbeError::Device("read of an address this fake does not model"))?,
        );
        Ok(u32::from_le_bytes(word))
    }

    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off".into());
            }
            return Ok(());
        }
        if let Some(unit) = FakeSam4sDual::controller(address & !0xf) {
            if unit == 1 && !self.second_controller {
                return Err(ProbeError::Device("no peripheral answers here on a single-plane part"));
            }
            if address & 0xf != L4S_FCR {
                return Err(ProbeError::Device("a write to an EEFC register this fake refuses"));
            }
            if value & 0xff00_0000 != L4S_KEY {
                self.errors |= L4S_FCMDE;
                self.log.push(String::from("bad_key"));
                return Ok(());
            }
            let arg = (value >> 8) & 0xffff;
            let pages_in_plane = self.plane_size / self.page_size;
            let page_bytes = self.page_size as usize;
            match value & 0xff {
                L4S_CMD_GETD => {
                    self.results = vec![
                        1,
                        self.plane_size,
                        self.page_size,
                        self.planes,
                        self.plane_size,
                    ];
                    self.log.push(format!("getd{unit}"));
                }
                L4S_CMD_GLB => {
                    self.results = self.locks[unit].to_vec();
                    self.log.push(format!("glb{unit}"));
                }
                L4S_CMD_GGPB => {
                    self.results = vec![self.gpnvm];
                    self.log.push(String::from("ggpb"));
                }
                L4S_CMD_EPA => {
                    let page = (arg & !0x7) as usize;
                    let code = arg & 0x3;
                    if code != 1 {
                        self.errors |= L4S_FCMDE;
                        self.log.push(format!("epa{unit}:{page}:code{code}"));
                        return Ok(());
                    }
                    if page + SAM4S_ERASE_PAGES as usize > pages_in_plane as usize {
                        self.errors |= L4S_FCMDE;
                        self.log.push(format!("epa{unit}:{page}:out-of-plane"));
                        return Ok(());
                    }
                    if self.locks[unit][(page as u32 / SAM4S_LOCK_PAGES / 32) as usize]
                        & (1 << (page as u32 / SAM4S_LOCK_PAGES % 32))
                        != 0
                    {
                        self.errors |= L4S_FLOCKE;
                        self.log.push(format!("epa{unit}:{page}:locked"));
                        return Ok(());
                    }
                    let at = unit * self.plane_size as usize + page * page_bytes;
                    let span = SAM4S_ERASE_PAGES as usize * page_bytes;
                    self.flash[at..at + span].iter_mut().for_each(|byte| *byte = 0xff);
                    self.log.push(format!("epa{unit}:{page}"));
                }
                L4S_CMD_WP => {
                    let page = arg as usize;
                    if page >= pages_in_plane as usize {
                        self.errors |= L4S_FCMDE;
                        self.log.push(format!("wp{unit}:{page}:out-of-plane"));
                        return Ok(());
                    }
                    let at = unit * self.plane_size as usize + page * page_bytes;
                    for (cell, fill) in self.flash[at..at + page_bytes]
                        .iter_mut()
                        .zip(self.latch[unit].iter())
                    {
                        *cell &= *fill;
                    }
                    self.log.push(format!("wp{unit}:{page}"));
                }
                _ => self.errors |= L4S_FCMDE,
            }
            return Ok(());
        }
        let at = address.wrapping_sub(SAM4S_FLASH0_BASE) as usize;
        if at >= self.flash.len() {
            return Err(ProbeError::Device("write to an address this fake does not model"));
        }
        let unit = at / self.plane_size as usize;
        let within = at % SAM4S_PAGE;
        self.latch[unit][within..within + 4].copy_from_slice(&value.to_le_bytes());
        Ok(())
    }

    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + (index * 4) as u32)?;
        }
        Ok(())
    }

    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + (index * 4) as u32, *word)?;
        }
        Ok(())
    }

    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halt();
        self.log.push(String::from("halt"));
        Ok(())
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.reset_and_run();
        self.log.push(String::from("reset_and_run"));
        Ok(())
    }

    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        unreachable!("a flashing backend leaves the part through reset_and_run, not resume")
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    /// The hand-back that ends a write reads the halt state, so the fake reports it.
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        unreachable!("a flashing backend does not drive the reset line directly")
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        self.log.push("clear_breakpoints".into());
        Ok(())
    }
    fn call_target(
        &mut self,
        _address: u32,
        _args: &[u32],
        _frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        unreachable!("a flashing backend does not run code on the target")
    }
}

fn sam4s_dual_backend(plane_size: u32) -> SamProbe<FakeSam4sDual> {
    SamProbe::new(
        FakeSam4sDual::new(plane_size),
        crate::SamFamily::Sam4sDual,
        SAM_TEST_MECHANISM,
    )
}

/// The contract's order on the dual-plane part, with the erase and the write both per controller.
#[test]
fn the_dual_plane_sam4s_erases_in_blocks_then_writes_in_pages() {
    let bytes = vec![0x5au8; SAM4S_PAGE * 2];
    let mut backend = sam4s_dual_backend(L4S_PLANE);
    let report = flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM4S_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the sequence runs");

    assert!(matches!(report.verification, Verification::ReadBack));
    assert_eq!(
        backend.target.log,
        vec![
            "ggpb", "getd0", "getd1", "glb0",
            "halt", "epa0:0",
            "ggpb", "getd0", "getd1", "glb0",
            "wp0:0", "wp0:1", "clear_breakpoints", "reset_and_run",
            "clear_breakpoints", "halting_debug_off",
        ],
        "{:?}",
        backend.target.log
    );
    assert_eq!(backend.target.at(SAM4S_FLASH0_BASE), 0x5a);
}

/// An image across the plane join switches controller and restarts BOTH the page number and the
/// erase block number.
///
/// **THE ERASE HAS ITS OWN COUNTER AND IT IS THE ONE THAT WOULD GO UNNOTICED.** A write to a page
/// past the end of a plane is a command error; an erase past it takes eight pages of somewhere
/// else, and the image that follows lands on top of a region that reads correct afterwards.
#[test]
fn a_dual_plane_image_across_the_join_restarts_the_block_and_the_page() {
    let plane = L4S_PLANE;
    let block = SAM4S_PAGE as u32 * SAM4S_ERASE_PAGES;
    let base = SAM4S_FLASH0_BASE + plane - block;
    let bytes = vec![0xc3u8; block as usize * 2];
    let image = Image { bytes: &bytes, base };
    let mut backend = sam4s_dual_backend(plane);
    backend.erase(&image).expect("the guards pass");
    backend.program(&image).expect("both planes take their share");

    let last_block = (plane - block) / SAM4S_PAGE as u32;
    assert!(backend.target.log.contains(&format!("epa0:{last_block}")), "{:?}", backend.target.log);
    assert!(backend.target.log.contains(&String::from("epa1:0")), "{:?}", backend.target.log);
    assert!(backend.target.log.contains(&String::from("wp1:0")), "{:?}", backend.target.log);
    assert!(
        !backend.target.log.iter().any(|step| step.contains("out-of-plane")),
        "{:?}",
        backend.target.log
    );
    assert_eq!(backend.target.at(base), 0xc3);
    assert_eq!(backend.target.at(SAM4S_FLASH0_BASE + plane), 0xc3);
    assert_eq!(backend.target.at(base - 1), 0xff, "the byte before it is untouched");
}

/// The second plane's window is DERIVED from the first plane's own report, and on the real
/// geometry the derivation lands exactly on the published constant.
///
/// **AND THE FIELD IT IS DERIVED FROM IS THE ONE THIS ROUTE GOT WRONG FIRST.** An ATSAM4SD32's
/// second plane is at `0x00500000`, exactly one plane above the first -- so asking the part how big
/// its FIRST PLANE is reproduces the published window. Deriving it from `FL_SIZE` instead lands one
/// whole plane too high, because that word is the DEVICE's flash and this part has two of them.
#[test]
fn the_second_plane_window_derived_from_the_part_is_the_published_one() {
    let real = SAM4S_FLASH1_BASE - SAM4S_FLASH0_BASE;
    let base = SAM4S_FLASH1_BASE;
    let bytes = vec![0x77u8; SAM4S_PAGE];
    let image = Image { bytes: &bytes, base };
    let mut backend = sam4s_dual_backend(real);
    backend.erase(&image).expect("the guards pass");
    backend.program(&image).expect("the second plane takes it");

    assert!(backend.target.log.contains(&String::from("wp1:0")), "{:?}", backend.target.log);
    assert_eq!(backend.target.at(SAM4S_FLASH1_BASE), 0x77);
    assert_eq!(backend.target.at(SAM4S_FLASH0_BASE), 0xff, "plane 0 is untouched");
}

/// A descriptor describes THE CONTROLLER THAT ANSWERED, so its two size words agree.
///
/// **THE TEMPTING WRONG MODEL IS "word 1 is the device and word 4 is the plane"**, which table 20-3
/// of Atmel-11100 permits on its own and s20.4.1 rules out in words: *"The embedded Flash is
/// composed of: One memory plane ... The EEFC returns a descriptor of the Flash controller."* An
/// ATSAM3X8E's EEFC0 and EEFC1 EACH report one 256 KiB plane, `FL_NB_PLANE` = 1 -- so a fake built
/// on the other model encodes a part that does not exist.
///
/// **WHAT THIS PINS IS THE AGREEMENT**, because that is the property a reader is tempted to break:
/// two words that always match are two chances to bound a walk by the one that only happens to be
/// right.
#[test]
fn a_descriptor_describes_the_controller_that_answered_so_its_size_words_agree() {
    let mut sam3x = FakeSam3x::new();
    let d0 = sam3x.sam3x_flash_descriptor(SAM3X_EEFC0).expect("GETD answers");
    assert_eq!(d0.size, SAM3X_PLANE_SIZE, "the controller's own plane, not the device");
    assert_eq!(d0.plane_bytes, d0.size, "and word 4 says the same thing");
    assert_eq!(d0.planes, 1, "one plane per controller");

    let d1 = sam3x.sam3x_flash_descriptor(SAM3X_EEFC1).expect("GETD answers");
    assert_eq!(d1, d0);

    let mut sam4s = FakeSam4sDual::new(L4S_PLANE);
    let d = sam4s.sam4s_flash_descriptor(SAM4S_EEFC0).expect("GETD answers");
    assert_eq!(d.plane_bytes, d.size, "the same agreement one family over");
    assert_eq!(d.planes, 1);
    let d1 = sam4s.sam4s_flash_descriptor(SAM4S_EEFC1).expect("the second controller answers");
    assert_eq!(d1, d);
}

/// The plane-swap fuse is READ, and a part carrying it set is refused rather than driven.
///
/// **WHICH CONTROLLER FRONTS WHICH WINDOW IS NOT DERIVABLE FROM AN ADDRESS** -- but it IS readable
/// from the part, over the same wire the write goes down. So the fuse is read rather than assumed,
/// and a part carrying it set is refused before anything is erased.
#[test]
fn a_swapped_sam4s_plane_fuse_is_refused_before_anything_is_erased() {
    let bytes = vec![0x5au8; SAM4S_PAGE];
    let mut backend = sam4s_dual_backend(L4S_PLANE);
    backend.target.gpnvm = 1 << SAM4S_GPNVM_PLANE_SWAP;
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM4S_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("the planes are swapped");

    assert!(format!("{error}").contains("plane swap"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was erased");
    assert!(!backend.target.log.contains(&String::from("halt")), "{:?}", backend.target.log);
}

/// A single-plane part on this route is refused, and it names the route that drives it.
///
/// **WHAT MAKES A PART DUAL-PLANE IS ITS SECOND CONTROLLER**, answering for a plane of its own:
/// each controller of a dual-plane part reports one plane, so the count cannot tell the parts
/// apart, and a single-plane part has no second controller to answer. Both parts answer the same
/// CHIPID family, so the refusal is on the part's own report.
#[test]
fn a_single_plane_part_on_the_dual_route_is_refused_on_the_parts_own_report() {
    let bytes = vec![0x5au8; SAM4S_PAGE];
    let mut backend = sam4s_dual_backend(L4S_PLANE);
    backend.target.second_controller = false;
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM4S_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("one controller is not this route");

    assert!(format!("{error}").contains("no second flash controller"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was erased");
}

/// The part the route was written for is driven, not refused: one plane behind EACH controller,
/// as the SAM4S Xplained Pro's ATSAM4SD32C reports it.
#[test]
fn a_dual_plane_part_reporting_one_plane_per_controller_is_driven() {
    let bytes = vec![0x5au8; SAM4S_PAGE];
    let mut backend = sam4s_dual_backend(L4S_PLANE);
    assert_eq!(backend.target.planes, 1, "the measured reading");
    flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM4S_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("one plane per controller is the dual-plane part");
    assert_eq!(&backend.target.flash[..SAM4S_PAGE], &bytes[..], "the page was written");
}

/// A controller reporting more than one plane is refused before anything is erased: no SAM4S
/// this route drives fronts more than one.
#[test]
fn a_controller_reporting_two_planes_is_refused() {
    let bytes = vec![0x5au8; SAM4S_PAGE];
    let mut backend = sam4s_dual_backend(L4S_PLANE);
    backend.target.planes = 2;
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM4S_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("two planes behind one controller is no SAM4S this route drives");

    assert!(format!("{error}").contains("2 flash planes"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was erased");
}

/// An image that does not start on an erase block is refused rather than reaching an assertion.
///
/// **`sam4s_erase_pages8` ASSERTS AN EIGHT-PAGE START**, so without this check an unaligned image
/// PANICS inside the part crate instead of being refused by the route -- a crash where a sentence
/// belongs, on the one path where the caller is holding somebody's board.
#[test]
fn an_unaligned_dual_plane_image_is_refused_rather_than_reaching_the_assertion() {
    let bytes = vec![0x5au8; SAM4S_PAGE];
    let mut backend = sam4s_dual_backend(L4S_PLANE);
    let error = backend
        .erase(&Image { bytes: &bytes, base: SAM4S_FLASH0_BASE + SAM4S_PAGE as u32 })
        .expect_err("one page in is not an eight-page boundary");

    assert!(format!("{error}").contains("EPA erase covers 8 pages"), "{error}");
    assert!(!backend.target.log.contains(&String::from("halt")), "{:?}", backend.target.log);
}

/// A locked region the image REACHES is refused, including one only the erase rounding reaches.
#[test]
fn a_locked_dual_plane_region_is_refused_before_anything_is_erased() {
    let bytes = vec![0x5au8; SAM4S_PAGE];
    let mut backend = sam4s_dual_backend(L4S_PLANE);
    backend.target.locks[0][0] = 0b1;
    let error = flash(
        &mut backend,
        &Image { bytes: &bytes, base: SAM4S_FLASH0_BASE },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect_err("region 0 of plane 0 is locked");

    assert!(format!("{error}").contains("lock regions [0]"), "{error}");
    assert!(backend.target.flash.iter().all(|byte| *byte == 0xff), "nothing was erased");
}

/// And the fake would catch a block number that kept counting past a plane.
#[test]
fn the_fake_sam4s_refuses_an_erase_block_outside_its_plane() {
    let mut target = FakeSam4sDual::new(L4S_PLANE);
    let past = L4S_PLANE / SAM4S_PAGE as u32;
    target
        .write_word(SAM4S_EEFC0 + L4S_FCR, L4S_KEY | ((past | 1) << 8) | L4S_CMD_EPA)
        .unwrap();
    assert!(
        target.log.iter().any(|step| step.ends_with("out-of-plane")),
        "{:?}",
        target.log
    );
    let fsr = target.read_word(SAM4S_EEFC0 + L4S_FSR).unwrap();
    assert_eq!(fsr & L4S_FCMDE, L4S_FCMDE, "{fsr:#x}");
}

/// `--via probe` on a board whose only route IS a probe says so, rather than denying it has one.
///
/// **`alternate: None` MEANS THERE IS NO SECOND ROUTE, NOT THAT THERE IS NO PROBE ROUTE.** An
/// Arduino Due's only route is an external probe, and every micro:bit and NUCLEO reaches the part
/// through the debugger soldered to it. A reader holding that probe must not be told the board has
/// none: the field is about a table, and the sentence would read as a claim about the hardware.
#[test]
fn asking_for_a_probe_on_a_board_that_is_already_one_says_which() {
    use crate::{PROGRAMMING, route_for};
    let due = PROGRAMMING.iter().find(|row| row.board == "arduino-due").expect("listed");
    let error = route_for(due, Some("probe")).expect_err("there is no SECOND route");
    assert!(error.contains("ALREADY a probe"), "{error}");
    assert!(error.contains("external SWD probe"), "the route is named: {error}");
    assert!(
        !error.contains("has no probe route"),
        "the old sentence, and it is the one thing this must not say: {error}"
    );

    assert!(due.programmer.writes_over_a_probe());
    assert!(
        !crate::Programmer::Uf2Volume { family: crate::RP2350_UF2_FAMILY, base: crate::RP2_XIP_BASE }
            .writes_over_a_probe(),
        "a bootloader volume is the one mechanism here that needs no probe"
    );
}

const F7_KEYR: u32 = 0x4002_3C04;
const F7_SR: u32 = 0x4002_3C0C;
const F7_CR: u32 = 0x4002_3C10;
const F7_OPTCR: u32 = 0x4002_3C14;
/// The aligned word holding the F7's flash-size halfword, which sits at `0x1FF0_F442`.
const F7_FSIZE_WORD: u32 = 0x1FF0_F440;
/// `FLASH_OPTCR`'s reset value in RM0410 3.7.6, with `nDBANK` set: one bank.
const F7_OPTCR_RESET: u32 = 0xFFFF_AAFD;
const F7_CR_LOCK: u32 = 1 << 31;
const F7_CR_PG: u32 = 1 << 0;
const F7_CR_SER: u32 = 1 << 1;
const F7_CR_STRT: u32 = 1 << 16;
const F7_SR_WRPERR: u32 = 1 << 4;
const F7_SR_ERSERR: u32 = 1 << 7;
/// The aligned word holding an STM32F4's flash-size halfword, which sits at `0x1FFF_7A22` (RM0090
/// 39.2).
const F4_FSIZE_WORD: u32 = 0x1FFF_7A20;
/// `FLASH_OPTCR`'s reset value on an STM32F42x or F43x in RM0090 3.9.10, with `DB1M` clear.
const F4_OPTCR_RESET: u32 = 0x0FFF_AAED;
/// `FLASH_OPTCR.DB1M`, bit 30 in RM0090 3.9.10: set, a 1 MB part's flash is two banks of 512 KB.
const F4_OPTCR_DB1M: u32 = 1 << 30;

/// An STM32F7 modelled as its controller and its array, with the two behaviors that decide whether
/// a backend is correct rather than lucky. It models an STM32F42x as well ([`FakeF7::f429`]): RM0090
/// gives that part's flash controller the same registers, keys and `FLASH_CR` bits, a flash-size
/// register at another address, and a numbering of its own for the sectors of bank 2.
///
/// **A SECTOR NUMBER MEANS AN ADDRESS ONLY UNDER THE MAP THE PART IS USING**, so this fake keeps its
/// OWN maps, written out from RM0385 Table 3, RM0410 Tables 3 and 4, and RM0090 Tables 6 and 7 and
/// 3.9.8, rather than borrowed from the part crate: a fake that asked the driver which bytes sector 5
/// covers would agree with the driver by construction. **AND A KEY SEQUENCE WRITTEN TO A REGISTER
/// THAT IS NOT LOCKED IS THE MANUAL'S WRONG SEQUENCE**, which locks the controller until reset.
struct FakeF7 {
    log: Vec<String>,
    dev_id: u32,
    flash_kb: u32,
    /// The aligned word that holds the flash-size register in its upper half.
    fsize_word: u32,
    optcr: u32,
    flash: Vec<u8>,
    locked: bool,
    /// Set by a wrong key sequence. Nothing unlocks the controller after that.
    wedged: bool,
    keys: Vec<u32>,
    cr: u32,
    sr: u32,
    /// Sector numbers erased, in the order they were commanded.
    erased: Vec<u32>,
    /// A sector whose erase latches `WRPERR`, as a write-protected one does.
    protected: Option<u32>,
    /// `DBGMCU_APB1_FZ`, whose bit 12 is what stops the independent watchdog while halted.
    apb1_fz: u32,
    dhcsr: Dhcsr,
    /// Whether the firmware the part was running had started its independent watchdog.
    iwdg_started: bool,
    /// The length in words of each block read of the array, in order: how many times a write read
    /// the image back.
    array_reads: Vec<usize>,
}

impl FakeF7 {
    /// A 2 MB STM32F769 in single-bank mode, erased and locked, as it comes out of reset.
    fn f769() -> Self {
        FakeF7 {
            log: Vec::new(),
            dev_id: 0x451,
            flash_kb: 2048,
            fsize_word: F7_FSIZE_WORD,
            optcr: F7_OPTCR_RESET,
            flash: vec![0xFF; 2048 * 1024],
            locked: true,
            wedged: false,
            keys: Vec::new(),
            cr: 0,
            sr: 0,
            erased: Vec::new(),
            protected: None,
            apb1_fz: 0,
            dhcsr: Dhcsr::default(),
            iwdg_started: false,
            array_reads: Vec::new(),
        }
    }

    /// Whether a watchdog the firmware started has reset the part: it counts through a halt unless
    /// `DBG_IWDG_STOP` is set.
    fn watchdog_fired(&mut self) -> bool {
        let fired = self.iwdg_started && self.dhcsr.halted && self.apb1_fz & (1 << 12) == 0;
        if fired {
            self.log.push("watchdog reset".to_owned());
        }
        fired
    }

    /// A 1 MB STM32F746, whose family has no dual-bank mode.
    fn f746() -> Self {
        FakeF7 {
            dev_id: 0x449,
            flash_kb: 1024,
            flash: vec![0xFF; 1024 * 1024],
            ..FakeF7::f769()
        }
    }

    /// A 2 MB STM32F429 as it comes out of reset: `DEV_ID` 0x419, two banks of 1 MB, erased and
    /// locked, and `FLASH_OPTCR` at the reset value RM0090 3.9.10 gives it.
    fn f429() -> Self {
        FakeF7 {
            dev_id: 0x419,
            fsize_word: F4_FSIZE_WORD,
            optcr: F4_OPTCR_RESET,
            ..FakeF7::f769()
        }
    }

    /// A 1 MB STM32F42x, erased and locked, with `FLASH_OPTCR` as `optcr`.
    fn f42x_one_megabyte(optcr: u32) -> Self {
        FakeF7 {
            flash_kb: 1024,
            flash: vec![0xFF; 1024 * 1024],
            optcr,
            ..FakeF7::f429()
        }
    }

    /// Where the sector commanded by the `SNB` value `number` starts and how long it is, under the map
    /// this part is in.
    fn sector(&self, number: u32) -> Option<(u32, u32)> {
        const K: u32 = 1024;
        const BANK_OF_TWELVE: [u32; 12] = [
            16 * K, 16 * K, 16 * K, 16 * K, 64 * K, 128 * K, 128 * K, 128 * K, 128 * K, 128 * K,
            128 * K, 128 * K,
        ];
        let single_bank = self.optcr & (1 << 29) != 0;
        let (sizes, bank_two): (&[u32], Option<(u32, u32)>) = match (self.dev_id, single_bank) {
            (0x449, _) => (&[32 * K, 32 * K, 32 * K, 32 * K, 128 * K, 256 * K, 256 * K, 256 * K][..], None),
            (0x451, true) => (
                &[
                    32 * K, 32 * K, 32 * K, 32 * K, 128 * K, 256 * K, 256 * K, 256 * K, 256 * K,
                    256 * K, 256 * K, 256 * K,
                ][..],
                None,
            ),
            (0x451, false) => (&BANK_OF_TWELVE[..], Some((12, 0x0810_0000))),
            (0x419, _) if self.flash_kb == 2048 => (&BANK_OF_TWELVE[..], Some((0b1_0000, 0x0810_0000))),
            (0x419, _) if self.optcr & F4_OPTCR_DB1M != 0 => {
                (&BANK_OF_TWELVE[..8], Some((0b1_0000, 0x0808_0000)))
            }
            (0x419, _) => (&BANK_OF_TWELVE[..], None),
            _ => return None,
        };
        let (index, bank_base) = match bank_two {
            Some((first, base)) if number >= first => (number - first, base),
            _ => (number, STM32F7_FLASH_BASE),
        };
        let index = usize::try_from(index).ok()?;
        let size = *sizes.get(index)?;
        Some((bank_base + sizes[..index].iter().sum::<u32>(), size))
    }

    fn array_end(&self) -> u32 {
        STM32F7_FLASH_BASE + u32::try_from(self.flash.len()).expect("the fake's array fits")
    }
}

impl TargetAccess for FakeF7 {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x5ba0_2477)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }

    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        match address {
            STM32F7_DBGMCU_IDCODE => Ok((0x1001 << 16) | self.dev_id),
            address if address == self.fsize_word => Ok(self.flash_kb << 16),
            F7_OPTCR => Ok(self.optcr),
            STM32F7_DBGMCU_APB1_FZ => Ok(self.apb1_fz),
            F7_CR => Ok(if self.locked { self.cr | F7_CR_LOCK } else { self.cr }),
            F7_SR => Ok(self.sr),
            _ if (STM32F7_FLASH_BASE..self.array_end()).contains(&address) => {
                let at = (address - STM32F7_FLASH_BASE) as usize;
                let cell = self
                    .flash
                    .get(at..at + 4)
                    .ok_or(ProbeError::Device("read past the array"))?;
                Ok(u32::from_le_bytes([cell[0], cell[1], cell[2], cell[3]]))
            }
            _ => Err(ProbeError::Device(
                "read of an address this fake does not model",
            )),
        }
    }

    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off".into());
            }
            return Ok(());
        }
        match address {
            STM32F7_DBGMCU_APB1_FZ => {
                self.apb1_fz = value;
                self.log.push(format!("apb1_fz {value:#06x}"));
                Ok(())
            }
            F7_KEYR => {
                if !self.locked || self.wedged {
                    self.locked = true;
                    self.wedged = true;
                    self.log.push("wedged".to_owned());
                    return Err(ProbeError::Device("bus error on FLASH_KEYR"));
                }
                self.keys.push(value);
                if self.keys.len() == 2 {
                    if (self.keys[0], self.keys[1]) == (0x4567_0123, 0xCDEF_89AB) {
                        self.locked = false;
                        self.log.push("unlock".to_owned());
                    } else {
                        self.wedged = true;
                    }
                    self.keys.clear();
                }
                Ok(())
            }
            F7_CR => {
                if self.locked {
                    return Ok(());
                }
                if value & F7_CR_LOCK != 0 {
                    self.locked = true;
                    self.log.push("lock".to_owned());
                }
                self.cr = value & !(F7_CR_LOCK | F7_CR_STRT);
                if value & F7_CR_STRT != 0 && value & F7_CR_SER != 0 {
                    if self.watchdog_fired() {
                        return Err(ProbeError::Device("the independent watchdog reset the part"));
                    }
                    let number = (value >> 3) & 0x1f;
                    if self.protected == Some(number) {
                        self.sr |= F7_SR_WRPERR;
                        return Ok(());
                    }
                    let (start, size) = self
                        .sector(number)
                        .ok_or(ProbeError::Device("a sector number this part does not have"))?;
                    let from = (start - STM32F7_FLASH_BASE) as usize;
                    let to = from + size as usize;
                    self.flash
                        .get_mut(from..to)
                        .ok_or(ProbeError::Device("a sector past the fake's array"))?
                        .iter_mut()
                        .for_each(|byte| *byte = 0xFF);
                    self.erased.push(number);
                    self.log.push(format!("erase_sector {number}"));
                }
                Ok(())
            }
            F7_SR => {
                self.sr &= !value;
                Ok(())
            }
            _ if (STM32F7_FLASH_BASE..self.array_end()).contains(&address) => {
                if self.watchdog_fired() {
                    return Err(ProbeError::Device("the independent watchdog reset the part"));
                }
                if self.locked || self.cr & F7_CR_PG == 0 {
                    self.sr |= F7_SR_ERSERR;
                    self.log.push("erserr".to_owned());
                    return Ok(());
                }
                let at = (address - STM32F7_FLASH_BASE) as usize;
                let cell = self
                    .flash
                    .get_mut(at..at + 4)
                    .ok_or(ProbeError::Device("write past the array"))?;
                let current = u32::from_le_bytes([cell[0], cell[1], cell[2], cell[3]]);
                cell.copy_from_slice(&(current & value).to_le_bytes());
                Ok(())
            }
            _ => Err(ProbeError::Device(
                "write to an address this fake does not model",
            )),
        }
    }

    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        if (STM32F7_FLASH_BASE..self.array_end()).contains(&address) {
            self.array_reads.push(out.len());
        }
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + (index * 4) as u32)?;
        }
        Ok(())
    }

    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        if self.log.last().map(String::as_str) != Some("program") {
            self.log.push("program".to_owned());
        }
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + (index * 4) as u32, *word)?;
        }
        Ok(())
    }

    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halt();
        self.log.push("halt".to_owned());
        Ok(())
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.reset_and_run();
        self.log.push("reset_and_run".to_owned());
        Ok(())
    }

    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        unreachable!("a flashing backend leaves the part through reset_and_run, not resume")
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    /// The hand-back that ends a write reads the halt state, so the fake reports it.
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        unreachable!("a flashing backend does not drive the reset line directly")
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        unreachable!("core registers are not the flashing path")
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("reset catch is not the flashing path")
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        self.log.push("clear_breakpoints".into());
        Ok(())
    }
    fn call_target(
        &mut self,
        _address: u32,
        _args: &[u32],
        _frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        unreachable!("a flashing backend does not run code on the target")
    }
}

/// Bytes whose top bit is always clear, so no word in them can pass for an erased one.
fn f7_pattern(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 127) as u8).collect()
}

fn f7_flash(backend: &mut StProbe<FakeF7>, bytes: &[u8]) -> Result<lamella_flash_backend::Report, FlashError> {
    flash(
        backend,
        &Image {
            bytes,
            base: STM32F7_FLASH_BASE,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
}

/// **THE WALK TAKES SECTORS BY NUMBER, AND ONLY THE ONES THE IMAGE OVERLAPS.** One byte past the
/// first 32 KB sector needs the second and nothing beyond it, and the steps run in the contract's
/// order.
#[test]
fn an_f7_image_erases_exactly_the_sectors_it_overlaps() {
    let bytes = f7_pattern(32 * 1024 + 1);
    let mut backend = StProbe::new(FakeF7::f769(), crate::StFamily::F7.plan());
    let report = f7_flash(&mut backend, &bytes).expect("the F7 sequence");

    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(backend.target.erased, vec![0, 1]);
    assert!(!backend.target.wedged, "{:?}", backend.target.log);

    let log = &backend.target.log;
    let step = |name: &str| {
        log.iter()
            .position(|entry| entry.starts_with(name))
            .unwrap_or_else(|| panic!("no {name} in {log:?}"))
    };
    assert!(step("halt") < step("erase_sector"), "{log:?}");
    assert!(step("erase_sector") < step("program"), "{log:?}");
    assert!(step("program") < step("reset_and_run"), "{log:?}");
    assert!(
        backend.target.flash[64 * 1024..].iter().all(|byte| *byte == 0xFF),
        "nothing past sector 1 was touched"
    );
}

/// Four 32 KB sectors and the 128 KB one cover 256 KB, so a 300 KB image's last 44 KB need the first
/// 256 KB sector -- on an F746, whose map is the F74x one.
#[test]
fn an_f746_image_past_its_128_kb_sector_takes_the_first_256_kb_one() {
    let bytes = f7_pattern(300 * 1024);
    let mut backend = StProbe::new(FakeF7::f746(), crate::StFamily::F7.plan());
    f7_flash(&mut backend, &bytes).expect("the F746 sequence");
    assert_eq!(backend.target.erased, vec![0, 1, 2, 3, 4, 5]);
}

/// The whole part: every sector once, in order, and every byte read back.
#[test]
fn a_whole_f769_image_erases_every_sector_once_in_order() {
    let bytes = f7_pattern(2048 * 1024);
    let mut backend = StProbe::new(FakeF7::f769(), crate::StFamily::F7.plan());
    let report = f7_flash(&mut backend, &bytes).expect("a whole 2 MB write");
    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(backend.target.erased, (0..12).collect::<Vec<u32>>());
}

/// **A DUAL-BANK F76x IS REFUSED BEFORE THE CORE IS HALTED.** Its sector numbers name other
/// addresses: sector 5 is 256 KB at `0x08040000` in single-bank mode and 128 KB at `0x08020000` in
/// dual-bank mode, so erasing by the wrong map erases flash the image does not cover.
#[test]
fn a_dual_bank_f769_is_refused_before_anything_is_halted_or_erased() {
    let mut part = FakeF7::f769();
    part.optcr &= !STM32F7_OPTCR_NDBANK;
    assert_eq!(part.sector(5), Some((0x0802_0000, 128 * 1024)), "the fake's own dual-bank map");
    let original = part.flash.clone();
    let bytes = f7_pattern(64 * 1024);
    let mut backend = StProbe::new(part, crate::StFamily::F7.plan());

    let error = f7_flash(&mut backend, &bytes).expect_err("a dual-bank part is refused");
    assert!(error.to_string().contains("nDBANK"), "{error}");
    assert!(backend.target.erased.is_empty());
    assert!(!backend.target.log.iter().any(|entry| entry == "halt"), "{:?}", backend.target.log);
    assert!(backend.target.flash == original, "not one byte changed");
}

/// **A CONTROLLER ITS FIRMWARE LEFT UNLOCKED IS USED AS FOUND, NOT KEYED AGAIN.** The manual's wrong
/// sequence locks `FLASH_CR` until reset, so a backend that re-keyed it would fail every erase after.
#[test]
fn an_f7_left_unlocked_by_its_firmware_is_written_without_being_keyed_again() {
    let mut part = FakeF7::f769();
    part.locked = false;
    let bytes = f7_pattern(1024);
    let mut backend = StProbe::new(part, crate::StFamily::F7.plan());
    f7_flash(&mut backend, &bytes).expect("an unlocked controller is used as it was found");
    assert!(!backend.target.wedged, "{:?}", backend.target.log);
    assert_eq!(backend.target.erased, vec![0]);

    let mut control = FakeF7::f769();
    control.locked = false;
    assert!(control.write_word(F7_KEYR, 0x4567_0123).is_err());
    assert!(control.wedged);
}

/// A flag a finished session left latched does not fail this session's erase. A write-protected
/// sector's flag, raised by this erase, fails it and names the rule.
#[test]
fn a_stale_f7_flag_is_cleared_but_a_protected_sector_fails_its_own_erase() {
    let mut stale = FakeF7::f769();
    stale.sr = F7_SR_ERSERR;
    let bytes = f7_pattern(1024);
    let mut backend = StProbe::new(stale, crate::StFamily::F7.plan());
    f7_flash(&mut backend, &bytes).expect("a stale flag is not this operation's failure");

    let mut protected = FakeF7::f769();
    protected.protected = Some(1);
    let bytes = f7_pattern(40 * 1024);
    let mut backend = StProbe::new(protected, crate::StFamily::F7.plan());
    let error = f7_flash(&mut backend, &bytes).expect_err("sector 1 is write protected");
    assert!(error.to_string().contains("WRPERR"), "{error}");
}

/// The bound is the flash the PART reports, whatever the map could describe: a 1 MB F76x is refused
/// an image one byte over 1 MB before anything is halted.
#[test]
fn an_f7_image_past_the_fitted_flash_is_refused_before_anything_is_erased() {
    let mut part = FakeF7::f769();
    part.flash_kb = 1024;
    let bytes = f7_pattern(1024 * 1024 + 1);
    let mut backend = StProbe::new(part, crate::StFamily::F7.plan());
    f7_flash(&mut backend, &bytes).expect_err("past the fitted flash");
    assert!(backend.target.erased.is_empty());
    assert!(!backend.target.log.iter().any(|entry| entry == "halt"), "{:?}", backend.target.log);
}

/// An F7 answering a `DEV_ID` neither manual gives is refused at identify, naming the ones they do.
#[test]
fn an_f7_route_refuses_a_device_id_its_manuals_do_not_give() {
    let mut part = FakeF7::f769();
    part.dev_id = 0x452;
    let bytes = f7_pattern(1024);
    let mut backend = StProbe::new(part, crate::StFamily::F7.plan());
    let error = f7_flash(&mut backend, &bytes).expect_err("an F72x is not covered");
    let text = error.to_string();
    assert!(text.contains("0x452") && text.contains("0x449") && text.contains("0x451"), "{text}");
    assert!(backend.target.erased.is_empty());
}

/// **A WATCHDOG THE FIRMWARE STARTED DOES NOT RESET THE PART MIDWAY**, because both watchdogs are
/// stopped before the core is -- and the register is put back as found before the part is released.
#[test]
fn an_f7_write_stops_the_watchdogs_before_it_halts_and_puts_the_register_back() {
    let mut part = FakeF7::f769();
    part.iwdg_started = true;
    part.apb1_fz = 0x0000_0001;
    let bytes = f7_pattern(40 * 1024);
    let mut backend = StProbe::new(part, crate::StFamily::F7.plan());
    f7_flash(&mut backend, &bytes).expect("a write the watchdog does not interrupt");

    let log = &backend.target.log;
    assert!(!log.iter().any(|entry| entry == "watchdog reset"), "{log:?}");
    let position = |wanted: &str| {
        log.iter()
            .position(|entry| entry == wanted)
            .unwrap_or_else(|| panic!("no {wanted} in {log:?}"))
    };
    assert!(position("apb1_fz 0x1801") < position("halt"), "{log:?}");
    assert!(position("apb1_fz 0x0001") < position("reset_and_run"), "{log:?}");
    assert_eq!(backend.target.apb1_fz, 0x0000_0001, "put back as found");

    let mut control = FakeF7::f769();
    control.iwdg_started = true;
    control.dhcsr.halted = true;
    control.locked = false;
    assert!(control.write_word(F7_CR, F7_CR_SER | F7_CR_STRT).is_err());
    assert!(control.log.iter().any(|entry| entry == "watchdog reset"));
}


fn f4_flash(backend: &mut StProbe<FakeF7>, bytes: &[u8]) -> Result<lamella_flash_backend::Report, FlashError> {
    flash(
        backend,
        &Image {
            bytes,
            base: STM32F4_FLASH_BASE,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
}

/// **AN IMAGE PAST BANK 1 OF A 2 MB F429 ERASES BANK 2's FIRST SECTOR BY THE VALUE RM0090 GIVES IT.**
/// One byte past the first megabyte needs bank 2's sector 12, which RM0090 3.9.8 commands as
/// `0b10000`, and nothing beyond it.
#[test]
fn an_f429_image_one_byte_into_bank_two_erases_sector_12_by_its_own_field_value() {
    let bytes = f7_pattern(1024 * 1024 + 1);
    let mut backend = StProbe::new(FakeF7::f429(), crate::StFamily::F4.plan());
    let report = f4_flash(&mut backend, &bytes).expect("the F4 sequence");

    assert_eq!(report.verification, Verification::ReadBack);
    let mut commanded: Vec<u32> = (0..12).collect();
    commanded.push(0b1_0000);
    assert_eq!(backend.target.erased, commanded, "{:?}", backend.target.log);
    assert!(!backend.target.wedged, "{:?}", backend.target.log);
    assert!(
        backend.target.flash[(1024 + 16) * 1024..].iter().all(|byte| *byte == 0xFF),
        "nothing past sector 12 was touched"
    );
}

/// The whole of a 2 MB F429: every sector of both banks erased once, in address order, bank 2's by
/// the values `0b10000` to `0b11011`, and every byte read back.
#[test]
fn a_whole_f429_image_erases_both_banks_once_in_order() {
    let bytes = f7_pattern(2048 * 1024);
    let mut backend = StProbe::new(FakeF7::f429(), crate::StFamily::F4.plan());
    let report = f4_flash(&mut backend, &bytes).expect("a whole 2 MB write");
    assert_eq!(report.verification, Verification::ReadBack);
    let commanded: Vec<u32> = (0..12).chain(0b1_0000..=0b1_1011).collect();
    assert_eq!(backend.target.erased, commanded);
}

/// **A 1 MB F42x IN TWO BANKS IS REFUSED BEFORE THE CORE IS HALTED.** With `DB1M` set its bank 2's
/// sectors are numbered from 12, so an erase that commanded them as 8 to 11 would erase nothing:
/// RM0090 3.9.10's note says the erase "is not performed".
#[test]
fn a_one_megabyte_f42x_in_two_banks_is_refused_before_anything_is_halted_or_erased() {
    let part = FakeF7::f42x_one_megabyte(F4_OPTCR_RESET | F4_OPTCR_DB1M);
    assert_eq!(part.sector(0b1_0000), Some((0x0808_0000, 16 * 1024)), "the fake's own two-bank map");
    let original = part.flash.clone();
    let mut backend = StProbe::new(part, crate::StFamily::F4.plan());

    let error = f4_flash(&mut backend, &f7_pattern(64 * 1024)).expect_err("a two-bank 1 MB part is refused");
    assert!(error.to_string().contains("DB1M"), "{error}");
    assert!(backend.target.erased.is_empty());
    assert!(!backend.target.log.iter().any(|entry| entry == "halt"), "{:?}", backend.target.log);
    assert!(backend.target.flash == original, "not one byte changed");
}

/// A 1 MB F42x in one bank takes its twelve sectors, and one byte more is refused before anything
/// is erased: the bound is the flash the part reports.
#[test]
fn a_one_megabyte_f42x_in_one_bank_takes_its_twelve_sectors_and_no_more() {
    let mut backend = StProbe::new(FakeF7::f42x_one_megabyte(F4_OPTCR_RESET), crate::StFamily::F4.plan());
    f4_flash(&mut backend, &f7_pattern(1024 * 1024)).expect("a whole 1 MB write");
    assert_eq!(backend.target.erased, (0..12).collect::<Vec<u32>>());

    let mut backend = StProbe::new(FakeF7::f42x_one_megabyte(F4_OPTCR_RESET), crate::StFamily::F4.plan());
    f4_flash(&mut backend, &f7_pattern(1024 * 1024 + 1)).expect_err("past the fitted flash");
    assert!(backend.target.erased.is_empty());
    assert!(!backend.target.log.iter().any(|entry| entry == "halt"), "{:?}", backend.target.log);
}

/// An F405 or F407 answers `DEV_ID` 0x413, and the F4 plan refuses it at its identity, naming the id
/// it takes and the manual. Its flash is one bank, and no board in the catalog carries one.
#[test]
fn an_f4_route_refuses_the_f40x_device_id_naming_the_one_it_takes() {
    let mut part = FakeF7::f429();
    part.dev_id = 0x413;
    let mut backend = StProbe::new(part, crate::StFamily::F4.plan());
    let error = f4_flash(&mut backend, &f7_pattern(1024)).expect_err("an F405 or F407 is not this route's part");
    let text = error.to_string();
    assert!(text.contains("0x413") && text.contains("0x419") && text.contains("RM0090"), "{text}");
    assert!(backend.target.erased.is_empty());
}

/// The two replies a DfuSe download receives when the device takes it: dfuDNBUSY with no wait asked,
/// then dfuDNLOAD-IDLE -- states 4 and 5 (DFU 1.1, 6.1.2; AN3156 Rev 18, 5.1 and 5.2).
fn taken() -> Vec<Vec<u8>> {
    vec![crate::dfu::scripted::status(0x00, 0, 4), crate::dfu::scripted::status(0x00, 0, 5)]
}

/// The replies one DfuSe read of `block` receives: its address pointer's download taken, then the block.
fn uploaded(block: &[u8]) -> Vec<Vec<u8>> {
    let mut replies = taken();
    replies.push(block.to_vec());
    replies
}

/// The reply that finds a bootloader already in dfuIDLE, state 2.
fn found_idle() -> Vec<u8> {
    crate::dfu::scripted::status(0x00, 0, 2)
}

/// An H7 backend over a pipe answering `replies`, at a transfer size of 1,024 bytes.
fn h7_over_dfu(replies: Vec<Vec<u8>>) -> StDfu<crate::dfu::scripted::Scripted> {
    StDfu::new(
        crate::dfu::DfuSe::new(crate::dfu::scripted::Scripted::answering(replies), 1024),
        crate::StFamily::H7.plan(),
        crate::StFamily::H7.system_bootloader().expect("the H7 plan names its bootloader"),
    )
}

/// Whether `sent` is a DfuSe Erase command: a download of block 0 whose first byte is 0x41 (AN3156
/// Rev 18, 5.3).
fn is_erase(sent: &crate::dfu::scripted::Sent) -> bool {
    matches!(sent, crate::dfu::scripted::Sent::Out { request: 1, value: 0, data } if data.first() == Some(&0x41))
}

/// A DFU write runs in the contract's order -- identify, erase, program, read back, leave -- and reports
/// a verified write, its tail padded with the erased byte to a whole 32-byte flash word.
#[test]
fn a_dfu_write_identifies_erases_programs_reads_back_and_leaves() {
    use crate::dfu::scripted::Sent;
    let image_bytes: Vec<u8> = (0..40).collect();
    let mut programmed = image_bytes.clone();
    programmed.resize(64, 0xFF);

    let mut replies = vec![found_idle()];
    replies.extend(uploaded(&[0x92, 0xFF]));
    replies.extend(uploaded(&[0x00, 0x08]));
    replies.extend(taken());
    replies.extend(taken());
    replies.extend(taken());
    replies.extend(uploaded(&programmed));
    replies.extend(taken());
    replies.push(crate::dfu::scripted::status(0x00, 0, 7));

    let mut backend = h7_over_dfu(replies);
    let image = Image { bytes: &image_bytes, base: 0x0800_0000 };
    let report = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any).expect("the write");
    assert_eq!(report.identity.value, 0x92);
    assert_eq!(report.verification, Verification::ReadBack);

    let sent = backend.into_dfu().into_pipe().sent;
    assert_eq!(sent.iter().filter(|sent| is_erase(sent)).count(), 1, "one sector erased");
    let erase = sent.iter().position(is_erase).expect("an erase");
    let program = sent
        .iter()
        .position(|sent| matches!(sent, Sent::Out { request: 1, value: 2, data } if *data == programmed))
        .expect("the padded image downloaded as block 2");
    let read_back = sent
        .iter()
        .position(|sent| matches!(sent, Sent::In { request: 2, value: 2, length: 64 }))
        .expect("64 bytes uploaded");
    assert!(erase < program && program < read_back, "{sent:?}");
}

/// A bootloader ID that AN2606 lists for no STM32H74xxx/75xxx bootloader is refused, naming what it read
/// and what the table lists, before anything is erased.
#[test]
fn a_bootloader_id_the_series_does_not_list_is_refused_before_any_erase() {
    let mut replies = vec![found_idle()];
    replies.extend(uploaded(&[0x31, 0xFF]));
    let mut backend = h7_over_dfu(replies);
    let image_bytes = [0u8; 32];
    let image = Image { bytes: &image_bytes, base: 0x0800_0000 };
    let text = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
        .expect_err("an unlisted bootloader")
        .to_string();
    assert!(text.contains("reads 0x31"), "names what it read: {text}");
    assert!(text.contains("0x92 (V9.2)"), "and what the table lists: {text}");
    assert!(!backend.into_dfu().into_pipe().sent.iter().any(is_erase), "nothing erased");
}

/// An image whose erase walk would reach past the flash the part reports fitted is refused before the
/// first erase.
#[test]
fn a_dfu_erase_that_would_walk_past_the_fitted_flash_erases_nothing() {
    let mut replies = vec![found_idle()];
    replies.extend(uploaded(&[0x92, 0xFF]));
    replies.extend(uploaded(&[0x00, 0x04]));
    let mut backend = h7_over_dfu(replies);
    let image_bytes = vec![0u8; 0x10_0001];
    let image = Image { bytes: &image_bytes, base: 0x0800_0000 };
    backend.identify().expect("identified");
    let text = backend.erase(&image).expect_err("one byte past 1,024 KB").to_string();
    assert!(text.contains("1024 KB"), "{text}");
    assert!(!backend.into_dfu().into_pipe().sent.iter().any(is_erase), "nothing erased");
}

/// Only bootloader V9.1 waits after an erase, and only after an erase in the second bank: AN2606 Rev 70,
/// Table 136 lists its bank-2 erase as answering early, with the datasheet's worst case as the wait.
#[test]
fn only_the_bootloader_that_answers_early_waits_after_a_second_bank_erase() {
    use crate::dfu::scripted::Sent;
    for (version, expected) in [(0x91u8, vec![4_000u32]), (0x90, vec![]), (0x92, vec![])] {
        let mut replies = vec![found_idle()];
        replies.extend(uploaded(&[version, 0xFF]));
        replies.extend(uploaded(&[0x00, 0x08]));
        for _ in 0..9 {
            replies.extend(taken());
        }
        let mut backend = h7_over_dfu(replies);
        let image_bytes = vec![0u8; 9 * 128 * 1024];
        let image = Image { bytes: &image_bytes, base: 0x0800_0000 };
        backend.identify().expect("identified");
        backend.erase(&image).expect("erased");
        let sent = backend.into_dfu().into_pipe().sent;
        assert_eq!(sent.iter().filter(|sent| is_erase(sent)).count(), 9, "version {version:#04x}");
        let waited: Vec<u32> = sent
            .iter()
            .filter_map(|sent| match sent {
                Sent::Pause(milliseconds) if *milliseconds > 0 => Some(*milliseconds),
                _ => None,
            })
            .collect();
        assert_eq!(waited, expected, "version {version:#04x}");
        let last_erase = sent.iter().rposition(is_erase).expect("the bank-2 erase");
        if !expected.is_empty() {
            assert!(
                sent[last_erase..].contains(&Sent::Pause(4_000)),
                "the wait follows the bank-2 erase: {:?}",
                &sent[last_erase..]
            );
        }
    }
}


/// The NVMCTRL registers the chip crate's `Samd21Flash` drives (DS40001882D 22.8).
const D21_CTRLA: u32 = 0x4100_4000;
const D21_CTRLB: u32 = 0x4100_4004;
const D21_PARAM: u32 = 0x4100_4008;
const D21_INTFLAG: u32 = 0x4100_4014;
const D21_STATUS: u32 = 0x4100_4018;
const D21_ADDR: u32 = 0x4100_401c;
const D21_LOCK: u32 = 0x4100_4020;
const D21_CMDEX: u32 = 0xa500;
const D21_CMD_ER: u32 = 0x02;
const D21_CMD_WP: u32 = 0x04;
const D21_CMD_PBC: u32 = 0x44;
const D21_CTRLB_MANW: u32 = 1 << 7;
const D21_STATUS_LOCKE: u32 = 1 << 3;
/// The DSU's DID (DS40001882D 13.13.9).
const D21_DSU_DID: u32 = 0x4100_2018;
/// The NVM user row (DS40001882D 10.3.1).
const D21_USER_ROW: u32 = 0x0080_4000;
/// An ATSAMD21G18A, as an Arduino Zero's DSU answers.
const D21_ZERO_DID: u32 = 0x1001_0305;
/// 4096 pages of 64 bytes: NVMP in bits 15:0 and PSZ = 3 in bits 18:16.
const D21_ZERO_PARAM: u32 = (3 << 16) | 4096;
const D21_FLASH_BYTES: usize = 256 * 1024;
const D21_PAGE: usize = 64;
const D21_ROW: usize = 256;
/// The first word of an Arduino Zero's user row, with BOOTPROT at 7: nothing protected.
const D21_ZERO_ROW_WORD0: u32 = 0xd8e0_c7ff;
/// A bootloader's vector table: the stack at the top of SRAM less the one word the Zero's
/// bootloader keeps across a reset, and a reset handler inside its 8 KB.
const D21_BOOTLOADER_TABLE: [u32; 2] = [0x2000_7ffc, 0x0000_0135];
/// An image that runs from address zero on its own: its reset handler is at 0x2A88, past the
/// bootloader's 8 KB.
const D21_OTHER_IMAGE_TABLE: [u32; 2] = [0x2000_8000, 0x0000_2a89];

/// A SAM D21's main array, user row and NVMCTRL, as the chip crate's `Samd21Flash` drives them.
struct FakeSamd21 {
    flash: Vec<u8>,
    user_row: [u32; 64],
    buffer: [u8; D21_PAGE],
    addr: u32,
    ctrlb: u32,
    status: u32,
    /// NVMCTRL.LOCK as it stands: bit n is region n, and 0 locks it.
    lock: u16,
    dhcsr: Dhcsr,
    /// Every command, halt and reset, in order, with the address each command acted on.
    log: Vec<String>,
}

impl FakeSamd21 {
    /// An Arduino Zero whose flash is erased except for `table` at 0x0 and a bootloader's 8 KB
    /// behind it, when a table is given, and whose BOOTPROT is `bootprot`.
    fn zero(table: Option<[u32; 2]>, bootprot: u32) -> Self {
        let mut flash = vec![0xff; D21_FLASH_BYTES];
        if let Some([stack, reset]) = table {
            flash[0..4].copy_from_slice(&stack.to_le_bytes());
            flash[4..8].copy_from_slice(&reset.to_le_bytes());
            flash[8..0x2000].fill(0xb0);
        }
        let mut user_row = [u32::MAX; 64];
        user_row[0] = (D21_ZERO_ROW_WORD0 & !0b111) | bootprot;
        user_row[1] = 0xffff_fc5d;
        FakeSamd21 {
            flash,
            user_row,
            buffer: [0xff; D21_PAGE],
            addr: 0,
            ctrlb: 0,
            status: 0,
            lock: 0xffff,
            dhcsr: Dhcsr::default(),
            log: Vec::new(),
        }
    }

    /// Whether the row or page at `at` sits in a locked region and outside the rows the EEPROM
    /// field reserves at the top of the array (DS40001882D 22.6.3 and Table 22-3).
    fn locked(&self, at: usize) -> bool {
        let eeprom = match (self.user_row[0] >> 4) & 0b111 {
            7 => 0,
            6 => 256,
            5 => 512,
            4 => 1024,
            3 => 2048,
            2 => 4096,
            1 => 8192,
            _ => 16384,
        };
        let region = at / (D21_FLASH_BYTES / 16);
        self.lock & (1 << region) == 0 && at < D21_FLASH_BYTES - eeprom
    }

    /// How many bytes from address zero BOOTPROT protects (DS40001882D Table 22-2).
    fn protected(&self) -> usize {
        match self.user_row[0] & 0b111 {
            7 => 0,
            6 => 512,
            5 => 1024,
            4 => 2048,
            3 => 4096,
            2 => 8192,
            1 => 16384,
            _ => 32768,
        }
    }

    fn command(&mut self, value: u32) -> Result<(), ProbeError> {
        if value & 0xff00 != D21_CMDEX {
            return Err(ProbeError::Device("a command without the CMDEX key"));
        }
        let at = self.addr as usize * 2;
        match value & 0x7f {
            D21_CMD_ER => {
                let row = at & !(D21_ROW - 1);
                if row >= D21_FLASH_BYTES {
                    return Err(ProbeError::Device("an erase past the array"));
                }
                if row < self.protected() || self.locked(row) {
                    self.status |= D21_STATUS_LOCKE;
                    self.log.push(format!("ER {row:#x} refused"));
                } else {
                    self.flash[row..row + D21_ROW].fill(0xff);
                    self.log.push(format!("ER {row:#x}"));
                }
            }
            D21_CMD_WP => {
                let page = at & !(D21_PAGE - 1);
                if page >= D21_FLASH_BYTES {
                    return Err(ProbeError::Device("a page write past the array"));
                }
                if page < self.protected() || self.locked(page) {
                    self.status |= D21_STATUS_LOCKE;
                    self.log.push(format!("WP {page:#x} refused"));
                } else {
                    for (cell, fill) in self.flash[page..page + D21_PAGE].iter_mut().zip(self.buffer)
                    {
                        *cell &= fill;
                    }
                    self.log.push(format!("WP {page:#x}"));
                }
                self.buffer = [0xff; D21_PAGE];
            }
            D21_CMD_PBC => self.buffer = [0xff; D21_PAGE],
            _ => return Err(ProbeError::Device("a command this fake does not model")),
        }
        Ok(())
    }
}

impl TargetAccess for FakeSamd21 {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x0bc1_1477)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        let at = address as usize;
        match address {
            D21_DSU_DID => Ok(D21_ZERO_DID),
            D21_PARAM => Ok(D21_ZERO_PARAM),
            D21_INTFLAG => Ok(1),
            D21_STATUS => Ok(self.status),
            D21_CTRLB => Ok(self.ctrlb),
            D21_LOCK => Ok(u32::from(self.lock)),
            _ if at.is_multiple_of(4) && at + 4 <= D21_FLASH_BYTES => Ok(u32::from_le_bytes(
                self.flash[at..at + 4].try_into().expect("a word"),
            )),
            _ if (D21_USER_ROW..D21_USER_ROW + 256).contains(&address) => {
                Ok(self.user_row[((address - D21_USER_ROW) / 4) as usize])
            }
            _ => Err(ProbeError::Device("a read this fake does not model")),
        }
    }
    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off".into());
            }
            return Ok(());
        }
        let at = address as usize;
        match address {
            D21_CTRLA => self.command(value)?,
            D21_ADDR => self.addr = value & 0x003f_ffff,
            D21_CTRLB => self.ctrlb = value,
            D21_STATUS => self.status &= !value,
            _ if at.is_multiple_of(4) && at + 4 <= D21_FLASH_BYTES => {
                if self.ctrlb & D21_CTRLB_MANW == 0 {
                    return Err(ProbeError::Device("a page-buffer write in automatic-write mode"));
                }
                let offset = at % D21_PAGE;
                self.buffer[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            _ => return Err(ProbeError::Device("a write this fake does not model")),
        }
        Ok(())
    }
    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        for (index, word) in out.iter_mut().enumerate() {
            *word = self.read_word(address + 4 * index as u32)?;
        }
        Ok(())
    }
    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + 4 * index as u32, *word)?;
        }
        Ok(())
    }
    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halt();
        self.log.push("halt".to_owned());
        Ok(())
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halted = false;
        self.log.push("resume".to_owned());
        Ok(())
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.reset_and_run();
        self.log.push("reset_and_run".to_owned());
        Ok(())
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        Err(ProbeError::Device("the reset line is not used on this path"))
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        self.log.push("clear_breakpoints".into());
        Ok(())
    }
    fn call_target(
        &mut self,
        _address: u32,
        _args: &[u32],
        _frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        Err(ProbeError::Device("not modelled"))
    }
}

/// Where the Zero's write puts an image when it keeps, or replaces, its bootloader: the board's
/// own facts, so these tests move with them.
fn zero_placement(choice: BootloaderChoice) -> Placement {
    let row = crate::programmer_for("arduino-zero").expect("the Zero is routed");
    crate::placement::placement_for(row, row.programmer, choice)
        .expect("the Zero states its bootloader")
}

fn samd21_backend(part: FakeSamd21, placement: &Placement) -> SamProbe<FakeSamd21> {
    SamProbe::new(part, crate::SamFamily::Samd21, SAM_TEST_MECHANISM).placed(placement)
}

/// An image of `length` bytes that is neither erased flash nor the bootloader's filler.
fn d21_image(length: usize) -> Vec<u8> {
    (0..length).map(|index| (index % 251) as u8).collect()
}

/// Behind a kept bootloader the image is written from where the bootloader ends and read back,
/// and the bootloader's 8 KB are byte for byte as they were.
#[test]
fn behind_a_kept_bootloader_the_image_is_written_and_the_bootloader_is_untouched() {
    let placement = zero_placement(BootloaderChoice::Keep);
    let part = FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 7);
    let bootloader = part.flash[..0x2000].to_vec();
    let mut backend = samd21_backend(part, &placement);
    let bytes = d21_image(1000);
    let image = Image { bytes: &bytes, base: placement.base() };
    let report = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any).expect("written");
    assert_eq!(report.base, 0x2000);
    assert_eq!(report.verification, Verification::ReadBack);
    let part = &backend.target;
    assert!(part.flash[..0x2000] == bootloader[..], "the bootloader's rows are untouched");
    assert!(part.flash[0x2000..0x2000 + 1000] == bytes[..], "the image is behind them");
    let erased: Vec<&str> = part
        .log
        .iter()
        .map(String::as_str)
        .filter(|line| line.starts_with("ER"))
        .collect();
    assert_eq!(erased, ["ER 0x2000", "ER 0x2100", "ER 0x2200", "ER 0x2300"], "{:?}", part.log);
    assert_eq!(part.log.first().map(String::as_str), Some("halt"), "{:?}", part.log);
    let tail: Vec<&str> = part.log.iter().rev().take(3).rev().map(String::as_str).collect();
    assert_eq!(tail, ["reset_and_run", "clear_breakpoints", "halting_debug_off"], "{:?}", part.log);
}

/// A write that keeps a bootloader the part does not hold is refused before anything is halted or
/// erased: erased flash, an image that runs from zero on its own, and a table no core would take.
#[test]
fn a_kept_bootloader_the_part_does_not_hold_is_refused_before_anything_is_erased() {
    let placement = zero_placement(BootloaderChoice::Keep);
    let cases = [
        (None, "the flash at 0x00000000 is erased"),
        (
            Some(D21_OTHER_IMAGE_TABLE),
            "starts code at 0x00002a88, outside the bootloader's 8192 bytes",
        ),
        (Some([0, 0]), "without bit 0 set"),
    ];
    for (table, expected) in cases {
        let part = FakeSamd21::zero(table, 7);
        let before = part.flash.clone();
        let mut backend = samd21_backend(part, &placement);
        let bytes = d21_image(1000);
        let image = Image { bytes: &bytes, base: placement.base() };
        let why = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
            .expect_err("no bootloader to keep")
            .to_string();
        assert!(why.contains(expected), "{expected:?} in {why}");
        assert!(why.contains("Arduino Zero Bootloader at 0x00000000-0x00001fff"), "{why}");
        assert!(why.contains("Nothing was erased") && why.contains("--replace-bootloader"), "{why}");
        assert!(backend.target.log.is_empty(), "no halt, no command: {:?}", backend.target.log);
        assert!(backend.target.flash == before, "{expected}: the flash is as it was");
    }
}

/// Over the bootloader, the image is written from the start of flash, and a replace erases the
/// rows the image covers and no more.
#[test]
fn over_the_bootloader_the_image_is_written_from_the_start_of_flash() {
    let placement = zero_placement(BootloaderChoice::Replace);
    let part = FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 7);
    let mut backend = samd21_backend(part, &placement);
    let bytes = d21_image(600);
    let image = Image { bytes: &bytes, base: placement.base() };
    let report = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any).expect("written");
    assert_eq!(report.base, 0);
    let part = &backend.target;
    assert!(part.flash[..600] == bytes[..], "the image is at the start of flash");
    assert!(part.flash[600..768].iter().all(|&byte| byte == 0xff), "its last row, erased");
    assert!(part.flash[768..0x2000].iter().all(|&byte| byte == 0xb0), "the rest, untouched");
}

/// An image that starts in the rows BOOTPROT protects is refused before anything is halted or
/// erased, on a write placed either way and on a write that was not placed at all. Rows it
/// protects that are all in front of the image are no obstacle.
#[test]
fn an_image_starting_in_rows_bootprot_protects_is_refused_before_anything_is_erased() {
    let over = zero_placement(BootloaderChoice::Replace);
    let keep = zero_placement(BootloaderChoice::Keep);
    let cases = [
        (Some(&over), 2, true),
        (None, 2, true),
        (Some(&keep), 2, false),
        (Some(&keep), 1, true),
    ];
    for (placement, bootprot, refused) in cases {
        let part = FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), bootprot);
        let before = part.flash.clone();
        let mut backend = match placement {
            Some(placement) => samd21_backend(part, placement),
            None => SamProbe::new(part, crate::SamFamily::Samd21, SAM_TEST_MECHANISM),
        };
        let bytes = d21_image(1000);
        let image = Image { bytes: &bytes, base: backend.flash_base() };
        let outcome = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any);
        let case = format!("BOOTPROT {bootprot}, from {:#x}", image.base);
        if refused {
            let why = outcome.expect_err(&case).to_string();
            assert!(why.contains(&format!("BOOTPROT is {bootprot}")), "{case}: {why}");
            assert!(why.contains("--clear-bootprot"), "{case}: {why}");
            assert!(backend.target.log.is_empty(), "{case}: {:?}", backend.target.log);
            assert!(backend.target.flash == before, "{case}: the flash is as it was");
        } else {
            outcome.unwrap_or_else(|why| panic!("{case}: {why}"));
        }
    }
}

/// The control for the refusal above: this fake leaves a protected row unerased and sets LOCKE,
/// as the part does, so without the refusal such a write would fail only at its read-back.
#[test]
fn the_fake_samd21_leaves_a_protected_row_unerased() {
    let mut part = FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 2);
    let before = part.flash[..D21_ROW].to_vec();
    part.erase_flash_row(0).expect("the command is taken");
    assert_eq!(part.status & D21_STATUS_LOCKE, D21_STATUS_LOCKE, "LOCKE is set");
    assert!(part.flash[..D21_ROW] == before[..], "and the row keeps its bytes");
    part.erase_flash_row(0x2000).expect("the command is taken");
    assert!(part.flash[0x2000..0x2100].iter().all(|&byte| byte == 0xff), "a free row erases");
}

/// The control for the lock refusals below: this fake leaves a row in a locked region unerased and
/// sets LOCKE, as the part does, except in the rows the EEPROM field reserves, which it erases.
#[test]
fn the_fake_samd21_leaves_a_locked_region_unerased() {
    let mut part = FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 7);
    part.lock = 0x7ffe;
    part.user_row[0] = (part.user_row[0] & !0x70) | (6 << 4);
    let top = D21_FLASH_BYTES - D21_ROW;
    part.flash[top - D21_ROW..].fill(0xb0);
    part.flash[0x4000..0x4100].fill(0xb0);
    let cases = [(0, true), (0x4000, false), (top - D21_ROW, true), (top, false)];
    for (row, kept) in cases {
        part.status = 0;
        let before = part.flash[row..row + D21_ROW].to_vec();
        part.erase_flash_row(row as u32).expect("the command is taken");
        let locke = part.status & D21_STATUS_LOCKE != 0;
        let erased = part.flash[row..row + D21_ROW].iter().all(|&byte| byte == 0xff);
        assert_eq!((locke, !erased), (kept, kept), "the row at {row:#x}");
        assert!(!kept || part.flash[row..row + D21_ROW] == before[..], "{row:#x} keeps its bytes");
    }
}

/// An image whose erase walk reaches a locked region is refused before anything is halted or
/// erased, on a write placed either way, and the refusal says whether a reset lifts the lock. A
/// locked region the walk does not reach is no obstacle, and neither is one that begins exactly
/// where the walk ends.
#[test]
fn an_image_reaching_a_locked_region_is_refused_before_anything_is_erased() {
    let over = zero_placement(BootloaderChoice::Replace);
    let keep = zero_placement(BootloaderChoice::Keep);
    let region = D21_FLASH_BYTES / 16;
    let first = "\n    region 0   0x00000000-0x00003fff";
    let second = "\n    region 1   0x00004000-0x00007fff";
    let both = format!("{first}{second}");
    let cases = [
        (&over, 0xfffe, 0xffff_u16, 1000, Some((first, "A reset lifts it,"))),
        (&over, 0xfffe, 0xfffe, 1000, Some((first, "LOCK field is 0xfffe"))),
        (&keep, 0xfffe, 0xffff, 1000, Some((first, "A reset lifts it,"))),
        (&over, 0xfffd, 0xffff, region, None),
        (&over, 0xfffd, 0xffff, region + 1, Some((second, "A reset lifts it,"))),
        (&over, 0xfffc, 0xffff, region + 1, Some((both.as_str(), "A reset lifts them,"))),
        (&over, 0x7fff, 0xffff, 1000, None),
    ];
    for (placement, lock, row_lock, length, refusal) in cases {
        let mut part = FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 7);
        part.lock = lock;
        part.user_row[1] = (part.user_row[1] & 0xffff) | (u32::from(row_lock) << 16);
        let before = part.flash.clone();
        let mut backend = samd21_backend(part, placement);
        let bytes = d21_image(length);
        let image = Image { bytes: &bytes, base: backend.flash_base() };
        let outcome = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any);
        let case = format!("LOCK {lock:#06x}, row {row_lock:#06x}, {length} B from {:#x}", image.base);
        match refusal {
            Some((regions, origin)) => {
                let why = outcome.expect_err(&case).to_string();
                assert!(why.contains(&format!("NVMCTRL.LOCK reads {lock:#06x}")), "{case}: {why}");
                assert!(why.contains(&format!("Nothing was erased.\n{regions}\n\n")), "{case}: {why}");
                assert!(why.contains(origin), "{case}: {why}");
                assert!(why.lines().all(|line| line.len() <= 100), "{case}: {why}");
                assert!(backend.target.log.is_empty(), "{case}: {:?}", backend.target.log);
                assert!(backend.target.flash == before, "{case}: the flash is as it was");
            }
            None => {
                outcome.unwrap_or_else(|why| panic!("{case}: {why}"));
            }
        }
    }
}

/// The rows the EEPROM field reserves at the top of the array are written whatever their region's
/// lock says, so a write that reaches only them goes ahead and lands, while one that also reaches
/// the row in front of them is refused.
#[test]
fn the_eeprom_rows_of_a_locked_region_are_written() {
    let eeprom_row = D21_FLASH_BYTES - D21_ROW;
    for (base, refused) in [(eeprom_row, false), (eeprom_row - D21_ROW, true)] {
        let mut part = FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 7);
        part.lock = 0x7fff;
        part.user_row[0] = (part.user_row[0] & !0x70) | (6 << 4);
        let before = part.flash.clone();
        let placement = Placement::Behind(ShippedBootloader {
            name: "A Bootloader".to_owned(),
            base: 0,
            size: base as u32,
            reset_wait_ms: None,
        });
        let mut backend = samd21_backend(part, &placement);
        let bytes = d21_image(D21_FLASH_BYTES - base);
        let image = Image { bytes: &bytes, base: base as u32 };
        let outcome = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any);
        let case = format!("from {base:#x}");
        if refused {
            let why = outcome.expect_err(&case).to_string();
            assert!(why.contains("\n    region 15  0x0003c000-0x0003ffff\n"), "{case}: {why}");
            assert!(backend.target.log.is_empty(), "{case}: {:?}", backend.target.log);
            assert!(backend.target.flash == before, "{case}: the flash is as it was");
        } else {
            outcome.unwrap_or_else(|why| panic!("{case}: {why}"));
            assert!(backend.target.flash[base..] == bytes[..], "{case}: the row holds the image");
        }
    }
}

/// A write placed inside an erase row is refused before anything is halted or erased, because the
/// erase would take the bytes in front of the image with it.
#[test]
fn a_write_placed_inside_an_erase_row_is_refused_before_anything_is_erased() {
    let odd = Placement::Behind(ShippedBootloader {
        name: "A Bootloader".to_owned(),
        base: 0,
        size: 0x2010,
        reset_wait_ms: None,
    });
    let mut backend = samd21_backend(FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 7), &odd);
    let bytes = d21_image(64);
    let image = Image { bytes: &bytes, base: odd.base() };
    let why = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
        .expect_err("inside a row")
        .to_string();
    assert!(why.contains("0x00002010") && why.contains("256-byte erase units"), "{why}");
    assert!(backend.target.log.is_empty(), "{:?}", backend.target.log);
}

/// Behind a bootloader the walk is bounded by where the ARRAY ends: exactly the flash the
/// bootloader leaves is erased, and one byte more is refused naming the array's end.
#[test]
fn behind_a_bootloader_the_walk_is_bounded_by_the_array_and_not_by_the_write() {
    let placement = zero_placement(BootloaderChoice::Keep);
    let window = D21_FLASH_BYTES - 0x2000;

    let mut backend = samd21_backend(FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 7), &placement);
    let bytes = d21_image(window);
    let image = Image { bytes: &bytes, base: placement.base() };
    backend.erase(&image).expect("the flash the bootloader leaves");
    assert_eq!(
        backend.target.log.iter().filter(|line| line.starts_with("ER")).count(),
        window / D21_ROW
    );

    let mut backend = samd21_backend(FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 7), &placement);
    let bytes = d21_image(window + 1);
    let image = Image { bytes: &bytes, base: placement.base() };
    let why = backend.erase(&image).expect_err("one byte too many").to_string();
    assert!(why.contains("past the 256 KB") && why.contains("0x00040000"), "{why}");
    assert!(backend.target.log.is_empty(), "{:?}", backend.target.log);
}

/// A backend placed behind a bootloader by hand, on a family whose arm cannot keep one, is refused
/// before it erases.
#[test]
fn a_kept_bootloader_on_a_family_that_cannot_keep_one_is_refused() {
    let placement = zero_placement(BootloaderChoice::Keep);
    let mut backend = SamProbe::new(FakeSam4l::new(), crate::SamFamily::Sam4l, SAM_TEST_MECHANISM)
        .placed(&placement);
    let bytes = [0u8; 512];
    let image = Image { bytes: &bytes, base: placement.base() };
    let why = backend.erase(&image).expect_err("not a SAM D21").to_string();
    assert!(why.contains("keeping one is built for a SAM D21"), "{why}");
}

/// An RP2350 as its bootrom flash API shows itself to a probe: the ROM table the part routine finds
/// its four functions in, `flash_op` erasing and programming a byte array behind the XIP window from
/// the staging RAM a program round fills, and the OTP chip id. Each read of the XIP window is
/// counted, because how many times a write reads the image back is part of what a route promises.
///
/// **THE BOOTROM's NUMBERS ARE WRITTEN OUT HERE**, from RP2350 datasheet 5.4 rather than borrowed
/// from the part crate, which keeps them private: the magic at 0x10, the table's address at 0x14,
/// and the Secure-Arm function flag 0x0004. A fake that disagreed with the part crate would fail
/// the lookup loudly rather than pass.
struct FakeRp2350 {
    log: Vec<String>,
    program_clock: Option<(std::rc::Rc<std::cell::Cell<std::time::Instant>>, std::collections::VecDeque<std::time::Instant>)>,
    flash_ops: Vec<(u32, u32, usize)>,
    fail_xip_read: bool,
    /// Which read of the XIP window the part answers with a transfer fault, once: the first from now on is 1.
    fault_at_xip_read: Option<usize>,
    corrupt_after_program: Option<usize>,
    /// The flash behind the XIP window, from its base.
    flash: Vec<u8>,
    /// Every word written outside the flash: the stubs, the staged image, the debug registers.
    ram: std::collections::HashMap<u32, u32>,
    /// The ROM from address 0: the magic, the table's address, and the table.
    rom: Vec<u8>,
    /// The length in words of each read of the XIP window, in order.
    xip_reads: Vec<usize>,
    /// Every erase, program and read of the XIP window, in the order they happened, each with its
    /// address and its length: `erase 0x10001000 4096`, `program ...` in bytes, `read ...` in words.
    events: Vec<String>,
    /// What the next staging write fails with, once: the image crossing the wire into RAM is where
    /// most of a write's transfers are, so it is where a fault in them lands.
    fail_staging: Option<ProbeError>,
    /// The halt polls one erased sector costs the probe waiting on it, or 0 for an erase that returns
    /// at once. The bootrom erases a sector at a time, so an erase's time grows with its bytes, and
    /// a call whose sectors cost more polls than its frame allows is given up on before it returns.
    erase_polls_per_sector: u32,
    /// An address whose erase never returns: the call that covers it erases the sectors below it
    /// and is given up on.
    erase_hangs_at: Option<u32>,
    /// Whether `FLASH_DEVINFO`'s D8h bit was set when each erase call began, in call order: what
    /// decides, on a real part, whether that call erases by 64 KiB block.
    erase_with_d8h: Vec<bool>,
    /// What the next read of `FLASH_DEVINFO`'s word fails with, once, while its D8h bit is set: the
    /// read a write makes right after setting the bit.
    fail_devinfo_read_while_set: Option<ProbeError>,
    /// What the next write through boot RAM's clear alias fails with, once.
    fail_clear: Option<ProbeError>,
    dhcsr: Dhcsr,
    /// Whether reads of the XIP window go through a cache: after an erase or a program they show
    /// the flash as it was before it, until `flash_flush_cache` is called (datasheet 5.4.8.9).
    models_cache: bool,
    /// The flash as the cache holds it, while it holds bytes an erase or program has changed.
    xip_cache: Option<Vec<u8>>,
    /// What the chip's second processor core does.
    core1: Core1,
    /// Whether core 1's bit in the register that holds a core in reset does not take.
    core1_cannot_be_held: bool,
    /// Whether the program in the flash uses core 1: each time it starts, it asks the boot ROM on
    /// core 1 to start that core too (datasheet 5.3).
    program_uses_core1: bool,
    /// Whether the program asked for core 1 when that core was not in the boot ROM to answer. The
    /// program then waits for the answer for ever.
    program_waits_for_core1: bool,
    /// Whether the boot ROM's resident partition table is loaded. While it is not, `flash_op`
    /// permits nothing and answers -4, `BOOTROM_ERROR_NOT_PERMITTED` (datasheet 5.4.8.9). A boot
    /// that finishes loads it, and so does a call to `load_partition_table` (5.4.8.20); a reset the
    /// routine catches at the reset vector leaves it as the last boot did. Loaded unless a test says
    /// the chip was caught before its last boot loaded it.
    partition_table_loaded: bool,
    /// How many times `load_partition_table` was called.
    partition_table_loads: usize,
    /// A status `load_partition_table` answers with instead of loading the table, for a boot ROM
    /// that cannot load it.
    refuse_partition_table: Option<u32>,
    /// A status every `flash_op` answers with instead of doing anything, for a boot ROM that
    /// refuses whatever the table says.
    refuse_flash_op: Option<u32>,
}

/// The fake RP2350's second processor core. A reset that a probe asks core 0 for leaves it as it is
/// (datasheet, `AIRCR.SYSRESETREQ`: "This resets only the core on which SYSRESETREQ is asserted").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Core1 {
    /// It waits in the boot ROM until a program starts it, as after a power-on.
    Waiting,
    /// It runs the board's program. The program may store into any SRAM, so while it runs the fake
    /// lets no call succeed that uses the SRAM or the flash.
    Running,
    /// It is held in reset, through its bit in `PSM_FRCE_OFF` (datasheet 7.4).
    Held,
}

/// `PSM_FRCE_OFF`, with the aliases that set and clear the bits written as 1 (datasheet 2.1.3), and
/// core 1's bit in it (datasheet 7.4.4).
const RP2350_PSM_FRCE_OFF: u32 = 0x4001_8004;
const RP2350_PSM_FRCE_OFF_SET: u32 = 0x4001_a004;
const RP2350_PSM_FRCE_OFF_CLEAR: u32 = 0x4001_b004;
const RP2350_PSM_PROC1: u32 = 1 << 24;

/// Where the fake's ROM table starts, and the addresses its four functions answer at.
const RP2350_TABLE: u32 = 0x7000;
const RP2350_CONNECT_INTERNAL_FLASH: u16 = 0x7100;
const RP2350_FLASH_EXIT_XIP: u16 = 0x7102;
const RP2350_FLASH_OP: u16 = 0x7104;
const RP2350_FLASH_FLUSH_CACHE: u16 = 0x7106;
const RP2350_LOAD_PARTITION_TABLE: u16 = 0x7108;
/// The largest work area `load_partition_table` refuses as too small, in bytes. The boot ROM checks
/// the area before it does anything else, and it needs more than the 3,064 bytes its datasheet
/// gives (5.4.8.20): it refused a 3 KiB area with -13, `BOOTROM_ERROR_BUFFER_TOO_SMALL`.
const RP2350_PARTITION_TABLE_WORK_AREA_REFUSED: u32 = 3 * 1024;
/// Where the part routine runs its two secure-setup stubs (the part crate's `STUB_BASE`).
const RP2350_STUBS: u32 = 0x2000_8000;
/// Where the fake's ROM keeps the 32-bit pointer literal that its 'F','D' data item names.
const RP2350_DEVINFO_LITERAL: u32 = RP2350_TABLE + 0x38;
/// The boot-RAM halfword that pointer leads to, `FLASH_DEVINFO`: the upper half of its word, so
/// that a write disturbing the lower half would show.
const RP2350_DEVINFO: u32 = 0x400e_0016;
/// The boot-RAM word around it as a boot leaves it: `FLASH_DEVINFO`'s default (16 MB on chip
/// select 0, no D8h support) above, and below it a neighbour no write may change.
const RP2350_DEVINFO_WORD: u32 = 0x0c00_beef;
/// `FLASH_DEVINFO`'s D8h bit, where it sits in that word.
const RP2350_DEVINFO_D8H: u32 = 0x80 << 16;

impl FakeRp2350 {
    fn new() -> Self {
        FakeRp2350::with_flash(64 * 1024)
    }

    /// A board whose flash holds `bytes` bytes, all of them erased.
    fn with_flash(bytes: usize) -> Self {
        let mut rom = vec![0u8; RP2350_TABLE as usize + 64];
        rom[0x10..0x14].copy_from_slice(&0x0002_754d_u32.to_le_bytes());
        rom[0x14..0x18].copy_from_slice(&RP2350_TABLE.to_le_bytes());
        let mut at = RP2350_TABLE as usize;
        rom[at..at + 2].copy_from_slice(b"FD");
        rom[at + 2..at + 4].copy_from_slice(&0x0040_u16.to_le_bytes());
        rom[at + 4..at + 6].copy_from_slice(&(RP2350_DEVINFO_LITERAL as u16).to_le_bytes());
        at += 6;
        let literal = RP2350_DEVINFO_LITERAL as usize;
        rom[literal..literal + 4].copy_from_slice(&RP2350_DEVINFO.to_le_bytes());
        for (code, address) in [
            (*b"IF", RP2350_CONNECT_INTERNAL_FLASH),
            (*b"EX", RP2350_FLASH_EXIT_XIP),
            (*b"FO", RP2350_FLASH_OP),
            (*b"FC", RP2350_FLASH_FLUSH_CACHE),
            (*b"LP", RP2350_LOAD_PARTITION_TABLE),
        ] {
            rom[at..at + 2].copy_from_slice(&code);
            rom[at + 2..at + 4].copy_from_slice(&0x0004_u16.to_le_bytes());
            rom[at + 4..at + 6].copy_from_slice(&address.to_le_bytes());
            at += 6;
        }
        FakeRp2350 {
            dhcsr: Dhcsr::default(),
            log: Vec::new(),
            program_clock: None,
            flash_ops: Vec::new(),
            fail_xip_read: false,
            fault_at_xip_read: None,
            corrupt_after_program: None,
            flash: vec![0xFF; bytes],
            ram: std::collections::HashMap::from([(RP2350_DEVINFO & !3, RP2350_DEVINFO_WORD)]),
            rom,
            xip_reads: Vec::new(),
            events: Vec::new(),
            fail_staging: None,
            erase_polls_per_sector: 0,
            erase_hangs_at: None,
            erase_with_d8h: Vec::new(),
            fail_devinfo_read_while_set: None,
            fail_clear: None,
            models_cache: false,
            xip_cache: None,
            core1: Core1::Waiting,
            core1_cannot_be_held: false,
            program_uses_core1: false,
            program_waits_for_core1: false,
            partition_table_loaded: true,
            partition_table_loads: 0,
            refuse_partition_table: None,
            refuse_flash_op: None,
        }
    }

    /// Where `address` falls in the flash, when it is behind the XIP window.
    fn in_flash(&self, address: u32) -> Option<usize> {
        let offset = address.checked_sub(lamella_cmsis_dap_rp2350::XIP_BASE)? as usize;
        (offset < self.flash.len()).then_some(offset)
    }

    /// The boot-RAM word that holds `FLASH_DEVINFO`.
    fn devinfo_word(&self) -> u32 {
        self.ram[&(RP2350_DEVINFO & !3)]
    }

    /// Points the ROM's `FLASH_DEVINFO` literal at `address` instead.
    fn point_devinfo_at(&mut self, address: u32) {
        let literal = RP2350_DEVINFO_LITERAL as usize;
        self.rom[literal..literal + 4].copy_from_slice(&address.to_le_bytes());
    }
}

impl TargetAccess for FakeRp2350 {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x4c01_3477)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        if address == RP2350_DEVINFO & !3 && self.devinfo_word() & RP2350_DEVINFO_D8H != 0 {
            if let Some(error) = self.fail_devinfo_read_while_set.take() {
                self.log.push("FLASH_DEVINFO read failed".to_owned());
                return Err(error);
            }
        }
        if let Some(at) = self.in_flash(address) {
            let cell = &self.xip_cache.as_ref().unwrap_or(&self.flash)[at..at + 4];
            return Ok(u32::from_le_bytes([cell[0], cell[1], cell[2], cell[3]]));
        }
        let at = address as usize;
        if at + 4 <= self.rom.len() {
            let cell = &self.rom[at..at + 4];
            return Ok(u32::from_le_bytes([cell[0], cell[1], cell[2], cell[3]]));
        }
        Ok(match address {
            OTP_CHIPID_BASE => 0x1122_3344,
            _ if address == OTP_CHIPID_BASE + 4 => 0x5566_7788,
            0x400e_0810 => self.ram.get(&address).copied().unwrap_or(1),
            RP2350_PSM_FRCE_OFF => if self.core1 == Core1::Held { RP2350_PSM_PROC1 } else { 0 },
            _ => self.ram.get(&address).copied().unwrap_or(0),
        })
    }
    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off".into());
            }
            return Ok(());
        }
        if address == 0xe000_ed0c {
            self.dhcsr.halted = true;
        }
        if self.in_flash(address).is_some() {
            return Err(ProbeError::Device("flash is written through flash_op, not by a store"));
        }
        let (alias, plain) = (address & 0xffff_f000, address & !0x3000);
        if alias == 0x400e_2000 || alias == 0x400e_3000 {
            let what = if alias == 0x400e_2000 { "set" } else { "clear" };
            if what == "clear" {
                if let Some(error) = self.fail_clear.take() {
                    self.log.push(format!("boot RAM clear failed at {plain:#010x}"));
                    return Err(error);
                }
            }
            let word = self.ram.entry(plain).or_insert(0);
            if what == "set" { *word |= value } else { *word &= !value }
            self.log.push(format!("boot RAM {what} {value:#010x} at {plain:#010x}"));
            return Ok(());
        }
        if address == RP2350_PSM_FRCE_OFF_SET || address == RP2350_PSM_FRCE_OFF_CLEAR {
            assert_eq!(value, RP2350_PSM_PROC1, "a write holds core 1 in reset and no other block");
            if address == RP2350_PSM_FRCE_OFF_SET {
                self.log.push("core 1 into reset".to_owned());
                if !self.core1_cannot_be_held {
                    self.core1 = Core1::Held;
                }
            } else {
                self.log.push("core 1 out of reset".to_owned());
                if self.core1 == Core1::Held {
                    self.core1 = Core1::Waiting;
                }
            }
            return Ok(());
        }
        if address == RP2350_PSM_FRCE_OFF {
            return Err(ProbeError::Device("PSM_FRCE_OFF is written only through its set and clear aliases"));
        }
        if address == RP2350_DEVINFO & !3 {
            return Err(ProbeError::Device("FLASH_DEVINFO's word is written only through an alias"));
        }
        self.ram.insert(address, value);
        Ok(())
    }
    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        if self.in_flash(address).is_some() {
            self.xip_reads.push(out.len());
            self.events.push(format!("read {address:#010x} {}", out.len()));
            if self.fail_xip_read {
                return Err(ProbeError::Device("flash read failed"));
            }
            if let Some(left) = self.fault_at_xip_read.take() {
                if left == 1 {
                    return Err(ProbeError::Ack(lamella_probe_core::Ack::Fault));
                }
                self.fault_at_xip_read = Some(left - 1);
            }
        }
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + (index * 4) as u32)?;
        }
        Ok(())
    }
    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        if let Some(error) = self.fail_staging.take() {
            self.log.push("staging failed".to_owned());
            return Err(error);
        }
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + (index * 4) as u32, *word)?;
        }
        Ok(())
    }
    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halt();
        self.log.push("halt".to_owned());
        Ok(())
    }
    /// The hand-back that ends a write reads the halt state, so the fake reports it.
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.reset_and_run();
        self.partition_table_loaded = true;
        self.log.push("reset_and_run".to_owned());
        if self.program_uses_core1 {
            self.program_waits_for_core1 = self.core1 != Core1::Waiting;
            if self.core1 == Core1::Waiting {
                self.core1 = Core1::Running;
            }
        }
        Ok(())
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        Ok(())
    }
    fn call_target(
        &mut self,
        address: u32,
        args: &[u32],
        frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        if self.core1 == Core1::Running {
            return Err(ProbeError::Device("core 1 runs the board's program and wrote over this call's SRAM"));
        }
        let named = |function: u16| address == u32::from(function);
        if named(RP2350_FLASH_FLUSH_CACHE) {
            self.xip_cache = None;
            return Ok(0);
        }
        if address == RP2350_STUBS || named(RP2350_CONNECT_INTERNAL_FLASH) || named(RP2350_FLASH_EXIT_XIP) {
            return Ok(0);
        }
        if named(RP2350_LOAD_PARTITION_TABLE) {
            if let Some(status) = self.refuse_partition_table {
                self.log.push(format!("load_partition_table refused with {status:#010x}"));
                return Ok(status);
            }
            if !args[0].is_multiple_of(4) {
                self.log.push(format!("load_partition_table refused the unaligned work area {:#010x}", args[0]));
                return Ok((-11_i32).cast_unsigned());
            }
            if args[1] <= RP2350_PARTITION_TABLE_WORK_AREA_REFUSED {
                self.log.push(format!("load_partition_table refused a work area of {} bytes", args[1]));
                return Ok((-13_i32).cast_unsigned());
            }
            assert_eq!(args[2], 0, "a write has no reason to force a reload");
            self.partition_table_loaded = true;
            self.partition_table_loads += 1;
            return Ok(0);
        }
        if !named(RP2350_FLASH_OP) {
            return Err(ProbeError::Device("a call to an address this fake does not model"));
        }
        if let Some(status) = self.refuse_flash_op {
            self.log.push(format!("flash_op refused with {status:#010x}"));
            return Ok(status);
        }
        if !self.partition_table_loaded {
            self.log.push("flash_op refused: no partition table loaded".to_owned());
            return Ok((-4_i32).cast_unsigned());
        }
        let (operation, at, length, from) = (args[0] >> 16, args[1], args[2] as usize, args[3]);
        self.flash_ops.push((operation, at, length));
        let step = if operation == 0 { "erase" } else { "program" };
        self.events.push(format!("{step} {at:#010x} {length}"));
        let offset = self
            .in_flash(at)
            .ok_or(ProbeError::Device("a flash_op outside the modelled flash"))?;
        if self.models_cache && self.xip_cache.is_none() {
            self.xip_cache = Some(self.flash.clone());
        }
        match operation {
            0 => {
                self.erase_with_d8h.push(self.devinfo_word() & RP2350_DEVINFO_D8H != 0);
                let sectors = length / 4096;
                let hang = self
                    .erase_hangs_at
                    .filter(|hangs| (at..at + length as u32).contains(hangs))
                    .map(|hangs| (hangs - at) as usize / 4096);
                let afforded = frame.poll_tries.checked_div(self.erase_polls_per_sector);
                let erased = [hang, afforded.map(|n| n as usize)]
                    .into_iter()
                    .flatten()
                    .fold(sectors, usize::min);
                self.flash[offset..offset + erased * 4096].fill(0xFF);
                if erased < sectors {
                    self.log.push(format!("erase {length} given up after {}", erased * 4096));
                    return Err(ProbeError::Timeout("call_target: the callee did not return"));
                }
                self.log.push(format!("erase {length}"));
            }
            1 => {
                for index in 0..length / 4 {
                    let word = self.ram.get(&(from + (index * 4) as u32)).copied().unwrap_or(0);
                    self.flash[offset + index * 4..offset + index * 4 + 4]
                        .copy_from_slice(&word.to_le_bytes());
                }
                self.log.push(format!("program {length}"));
                if let Some((clock, times)) = &mut self.program_clock {
                    clock.set(times.pop_front().expect("a completion time per program call"));
                }
                if let Some(offset) = self.corrupt_after_program.take() {
                    self.flash[offset] ^= 1;
                }
            }
            _ => return Err(ProbeError::Device("a flash_op this fake does not model")),
        }
        Ok(0)
    }

    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        unreachable!("a flashing backend leaves the part through reset_and_run, not resume")
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        unreachable!("the routine resets by SYSRESETREQ, not by this seam")
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        unreachable!("a flashing backend does not drive the reset line directly")
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        unreachable!("core registers are the call seam's business, and it is modelled whole")
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        unreachable!("core registers are the call seam's business, and it is modelled whole")
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("the routine catches the reset through DEMCR, written as memory")
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("the routine catches the reset through DEMCR, written as memory")
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
}

/// Bytes no erased word can be mistaken for.
fn rp2350_image(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

/// **THE RP2350 ROUTE SAYS ITS PROGRESS TO ITS CALLER**, each line indented under the caller's own,
/// and prints none of it: under `lamella run`, standard output is the program's alone.
#[test]
fn the_rp2350_route_says_its_progress_to_its_caller() {
    let bytes = rp2350_image(1000);
    let lines = std::cell::RefCell::new(Vec::<String>::new());
    let mut backend = Rp2350Probe::new(FakeRp2350::new(), 0x4c01_3477, "an RP2350")
        .saying(|line: &str| lines.borrow_mut().push(line.to_owned()));
    let report = flash(
        &mut backend,
        &Image {
            bytes: &bytes,
            base: lamella_cmsis_dap_rp2350::XIP_BASE,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the RP2350 sequence");

    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(&backend.target.flash[..bytes.len()], &bytes[..], "{:?}", backend.target.log);
    let lines = lines.borrow();
    assert_eq!(
        lines.first().map(String::as_str),
        Some("  reset-halt into the secure boot context..."),
        "{lines:?}"
    );
    assert!(lines.iter().any(|line| line == "  verifying (full read-back over XIP)..."), "{lines:?}");
    assert!(lines.iter().all(|line| line.starts_with("  ")), "{lines:?}");
    let run_lines: Vec<_> = lines.iter().map(|line| line.trim_start())
        .filter(|line| line.starts_with("Writing flash:") || *line == "Flash complete"
            || *line == "Erasing the program area of flash...").collect();
    assert_eq!(run_lines, ["Erasing the program area of flash...",
        "Writing flash: 1024 of 1024 bytes.", "Flash complete"]);
    let verified = first_at(&lines, |line| line.contains("verifying (full read-back"));
    let completed = first_at(&lines, |line| line.trim() == "Flash complete");
    assert!(verified < completed);
}

use lamella_cmsis_dap_rp2350::Erase;

/// Writes `bytes` through an RP2350 probe route over `board`, erasing the way `erase` says, and
/// hands back the write's outcome, the part, and the lines it said.
fn rp2350_write(
    board: FakeRp2350,
    bytes: &[u8],
    erase: Erase,
) -> (Result<lamella_flash_backend::Report, FlashError>, FakeRp2350, Vec<String>) {
    let lines = std::cell::RefCell::new(Vec::<String>::new());
    let mut backend = Rp2350Probe::new(board, 0x4c01_3477, "an RP2350")
        .erasing(erase)
        .saying(|line: &str| lines.borrow_mut().push(line.to_owned()));
    let image = Image {
        bytes,
        base: lamella_cmsis_dap_rp2350::XIP_BASE,
    };
    let outcome = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any);
    (outcome, backend.target, lines.into_inner())
}

/// A fast write still transfers and verifies every chunk, but reports only its final chunk.
#[test]
fn fast_rp2350_probe_chunk_lines_only_report_the_final_chunk() {
    let bytes = rp2350_image(2 * 320 * 1024 + 256);
    let board = FakeRp2350::with_flash(1024 * 1024);
    let (outcome, board, lines) = rp2350_write(board, &bytes, Erase::Sectors);
    assert_eq!(outcome.unwrap().verification, Verification::ReadBack);
    assert_eq!(&board.flash[..bytes.len()], &bytes);
    assert_eq!(board.flash_ops.iter().filter(|op| op.0 == 1).count(), 3);
    assert_eq!(lines.iter().filter_map(|line| lamella_flash_backend::progress::for_run(line))
        .collect::<Vec<_>>(), ["Erasing the program area of flash...",
            "Writing flash: 655616 of 655616 bytes.", "Flash complete"]);
}

#[test]
fn rp2350_probe_chunk_lines_follow_completed_chunks_and_the_clock() {
    use std::time::{Duration, Instant};
    use lamella_flash_backend::progress;

    for (times, reported) in [
        (vec![100, 200, 300, 400, 500], vec![5]),
        (vec![2999, 3000, 5999, 6000, 6100], vec![2, 4, 5]),
        (vec![3500, 6000, 6500, 6600, 6700], vec![1, 3, 5]),
        (vec![4000, 8000, 12000, 16000, 20000], vec![1, 2, 3, 4, 5]),
    ] {
        let base = Instant::now();
        let start = base + Duration::from_secs(60);
        let clock = std::rc::Rc::new(std::cell::Cell::new(base));
        let mut board = FakeRp2350::with_flash(24 * 4096);
        let bytes = rp2350_image(board.flash.len());
        board.flash.copy_from_slice(&bytes);
        for sector in [1, 5, 9, 13, 17] { board.flash[sector * 4096] ^= 1; }
        board.program_clock = Some((clock.clone(), times.iter()
            .map(|&ms| start + Duration::from_millis(ms)).collect()));
        let mut lines = Vec::new();
        lamella_cmsis_dap_rp2350::flash_image_with_clock(&mut board, &bytes, Erase::Sectors,
            &mut Default::default(), |line| {
                if line == progress::ERASING {
                    clock.set(start);
                }
                if let Some(line) = progress::for_run(line) {
                    lines.push((clock.get().duration_since(start).as_millis(), line.to_owned()));
                }
            }, || clock.get()).unwrap();
        let mut expected = vec![(0, progress::ERASING.to_owned())];
        for chunk in reported {
            expected.push((u128::from(times[chunk - 1]), format!("Writing flash: {} of 20480 bytes.", chunk * 4096)));
        }
        expected.push((u128::from(*times.last().unwrap()), progress::COMPLETE.to_owned()));
        assert_eq!(lines, expected, "{times:?}");
        assert_eq!(board.flash, bytes);
        assert_eq!(board.flash_ops.iter().filter(|op| op.0 == 1).count(), 5);
        assert_eq!(board.xip_reads, [bytes.len() / 4, bytes.len() / 4]);
        assert!(board.program_clock.unwrap().1.is_empty());
    }
}

/// An equal image, including its sector padding, needs no flash operation at all.
#[test]
fn an_rp2350_unchanged_image_is_compared_without_erasing_or_programming() {
    let bytes = rp2350_image(9001);
    let mut board = FakeRp2350::new();
    board.flash[..bytes.len()].copy_from_slice(&bytes);
    let before = board.flash.clone();
    let (outcome, board, lines) = rp2350_write(board, &bytes, Erase::Blocks);
    let report = outcome.unwrap();
    assert_eq!(report.verification, Verification::ReadBack);
    assert!(report.held, "nothing was erased or programmed, and the report says so");
    assert!(lines.iter().all(|line| lamella_flash_backend::progress::for_run(line).is_none()), "{lines:?}");
    assert!(board.flash_ops.is_empty(), "{:?}", board.flash_ops);
    assert_eq!(board.flash, before);
    assert_eq!(board.xip_reads, [3 * 4096 / 4], "one complete comparison");
    assert!(board.log.iter().any(|line| line == "reset_and_run"));
}

/// Two separated differences do not erase or program the matching sectors between them.
#[test]
fn an_rp2350_sparse_change_rewrites_only_its_different_sectors() {
    let bytes = rp2350_image(20 * 4096);
    let mut board = FakeRp2350::with_flash(24 * 4096);
    board.flash[..bytes.len()].copy_from_slice(&bytes);
    board.flash[4096 + 23] ^= 1;
    board.flash[17 * 4096 + 9] ^= 1;
    board.flash[bytes.len()..].fill(0x5a);
    let tail = board.flash[bytes.len()..].to_vec();
    let (outcome, board, lines) = rp2350_write(board, &bytes, Erase::Blocks);
    outcome.unwrap();
    assert_eq!(lines.iter().filter_map(|line| lamella_flash_backend::progress::for_run(line)).collect::<Vec<_>>(),
        ["Erasing the program area of flash...",
            "Writing flash: 8192 of 8192 bytes.", "Flash complete"]);
    assert_eq!(board.flash_ops, [
        (0, 0x1000_1000, 4096), (0, 0x1001_1000, 4096),
        (1, 0x1000_1000, 4096), (1, 0x1001_1000, 4096),
    ]);
    assert_eq!(&board.flash[..bytes.len()], &bytes);
    assert_eq!(&board.flash[bytes.len()..], &tail);
    assert_eq!(board.xip_reads, [bytes.len() / 4, bytes.len() / 4],
        "comparison, then full verification including unchanged sectors");
}

/// Padding belongs to the last image sector; bytes beyond that sector belong to neither write.
#[test]
fn an_rp2350_change_in_sector_padding_is_erased_but_the_next_sector_is_kept() {
    let bytes = rp2350_image(257);
    let mut board = FakeRp2350::new();
    board.flash[..bytes.len()].copy_from_slice(&bytes);
    board.flash[4095] = 0;
    board.flash[4096] = 0x5a;
    let (outcome, board, _) = rp2350_write(board, &bytes, Erase::Sectors);
    assert!(!outcome.unwrap().held, "one sector was written");
    assert_eq!(board.flash_ops, [(0, 0x1000_0000, 4096), (1, 0x1000_0000, 512)]);
    assert_eq!(&board.flash[..bytes.len()], &bytes);
    assert!(board.flash[bytes.len()..4096].iter().all(|&byte| byte == 0xff));
    assert_eq!(board.flash[4096], 0x5a);
    assert_eq!(board.xip_reads, [1024, 128]);
}

/// A failed comparison cannot be treated as a reason to erase unknown flash contents.
#[test]
fn an_rp2350_failed_comparison_stops_before_any_erase_or_program() {
    let bytes = rp2350_image(1000);
    let mut board = FakeRp2350::new();
    board.fail_xip_read = true;
    let (outcome, board, _) = rp2350_write(board, &bytes, Erase::Sectors);
    assert!(matches!(outcome, Err(FlashError::Probe(ProbeError::Device("flash read failed")))));
    assert!(board.flash_ops.is_empty(), "{:?}", board.flash_ops);
    assert!(!board.log.iter().any(|line| line == "reset_and_run"));
}

/// Verification still covers a sector that matched before the write began.
#[test]
fn an_rp2350_partial_write_verifies_the_whole_image_before_booting() {
    let bytes = rp2350_image(3 * 4096);
    let mut board = FakeRp2350::new();
    board.flash[..bytes.len()].copy_from_slice(&bytes);
    board.flash[17] ^= 1;
    board.corrupt_after_program = Some(2 * 4096 + 7);
    let (outcome, board, lines) = rp2350_write(board, &bytes, Erase::Sectors);
    assert!(matches!(outcome, Err(FlashError::Probe(ProbeError::Timeout("flash verify mismatch")))));
    assert!(!lines.iter().any(|line| line.trim() == "Flash complete"));
    assert_eq!(board.flash_ops, [(0, 0x1000_0000, 4096), (1, 0x1000_0000, 4096)]);
    assert_eq!(board.xip_reads, [3 * 1024, 3 * 1024]);
    assert!(!board.log.iter().any(|line| line == "reset_and_run"));
}

/// Where in `log` the first entry `matching` sits.
fn first_at(log: &[String], matching: impl Fn(&str) -> bool) -> usize {
    log.iter().position(|entry| matching(entry)).unwrap_or_else(|| panic!("{log:?}"))
}

/// **A BOARD WHOSE FLASH TAKES THE BLOCK ERASE ERASES WITH `FLASH_DEVINFO`'s D8h BIT SET, AND THE
/// BIT IS CLEARED BEFORE ANYTHING IS PROGRAMMED.** The bit goes on through boot RAM's set alias
/// and off through its clear alias, so the halfword beside it is never rewritten, and the word ends
/// as the write found it.
#[test]
fn an_rp2350_write_by_block_erase_sets_the_d8h_bit_for_the_erase_alone() {
    let bytes = rp2350_image(2 * 64 * 1024 + 4096 + 100);
    let board = FakeRp2350::with_flash(4 * 64 * 1024);
    let (outcome, part, lines) = rp2350_write(board, &bytes, Erase::Blocks);

    outcome.unwrap_or_else(|why| panic!("{why}: {:?}", part.log));
    assert_eq!(&part.flash[..bytes.len()], &bytes[..]);
    assert_eq!(part.erase_with_d8h, [true, true, true], "two whole blocks, then the last 8 KiB");
    assert_eq!(part.devinfo_word(), RP2350_DEVINFO_WORD, "boot RAM's word as the write found it");
    let set = first_at(&part.log, |entry| entry == "boot RAM set 0x00800000 at 0x400e0014");
    let first_erase = first_at(&part.log, |entry| entry.starts_with("erase "));
    let clear = first_at(&part.log, |entry| entry == "boot RAM clear 0x00800000 at 0x400e0014");
    let last_erase = part.log.iter().rposition(|entry| entry.starts_with("erase ")).expect("one");
    let first_program = first_at(&part.log, |entry| entry.starts_with("program "));
    assert!(set < first_erase && last_erase < clear && clear < first_program, "{:?}", part.log);
    let said = "bytes a call, each whole 64 KiB block by one block erase...";
    assert!(lines.iter().any(|line| line.ends_with(said)), "{lines:?}");
}

/// **A SECTOR ERASE LEAVES `FLASH_DEVINFO` ALONE**: what every route did before the block erase
/// existed, and what a board whose flash part nobody named still gets.
#[test]
fn an_rp2350_write_by_sector_erase_never_touches_flash_devinfo() {
    let bytes = rp2350_image(64 * 1024 + 100);
    let board = FakeRp2350::with_flash(2 * 64 * 1024);
    let (outcome, part, _) = rp2350_write(board, &bytes, Erase::Sectors);

    outcome.unwrap_or_else(|why| panic!("{why}: {:?}", part.log));
    assert_eq!(part.erase_with_d8h, [false, false]);
    assert!(part.log.iter().all(|entry| !entry.starts_with("boot RAM")), "{:?}", part.log);
    assert_eq!(part.devinfo_word(), RP2350_DEVINFO_WORD);
}

/// **AN ERASE THAT FAILS STILL CLEARS THE BIT**, and the write reports the erase's failure, which
/// is why it stopped.
#[test]
fn an_rp2350_block_erase_that_fails_still_clears_the_d8h_bit() {
    let mut board = FakeRp2350::with_flash(4 * 64 * 1024);
    board.erase_hangs_at = Some(lamella_cmsis_dap_rp2350::XIP_BASE + 64 * 1024 + 4096);
    let bytes = rp2350_image(3 * 64 * 1024);
    let (outcome, part, _) = rp2350_write(board, &bytes, Erase::Blocks);

    let why = outcome.expect_err("the second call hangs").to_string();
    assert!(why.contains("did not return"), "{why}");
    assert_eq!(part.erase_with_d8h, [true, true], "the first call, then the one that hung");
    assert_eq!(part.devinfo_word(), RP2350_DEVINFO_WORD, "{:?}", part.log);
    assert!(part.log.iter().all(|entry| !entry.starts_with("program ")), "{:?}", part.log);
}

/// **A BIT THE CHIP's OTP ALREADY SET IS LEFT SET**: the bootrom erases by block for such a part
/// whatever this write does, and clearing the bit afterwards would undo the chip's own setting.
#[test]
fn an_rp2350_block_erase_leaves_a_d8h_bit_it_did_not_set() {
    let mut board = FakeRp2350::with_flash(2 * 64 * 1024);
    board.ram.insert(RP2350_DEVINFO & !3, RP2350_DEVINFO_WORD | RP2350_DEVINFO_D8H);
    let bytes = rp2350_image(64 * 1024);
    let (outcome, part, lines) = rp2350_write(board, &bytes, Erase::Blocks);

    outcome.unwrap_or_else(|why| panic!("{why}: {:?}", part.log));
    assert_eq!(part.erase_with_d8h, [true]);
    assert_eq!(part.devinfo_word(), RP2350_DEVINFO_WORD | RP2350_DEVINFO_D8H);
    assert!(part.log.iter().all(|entry| !entry.starts_with("boot RAM")), "{:?}", part.log);
    let said = "  FLASH_DEVINFO already allows the 64 KiB block erase";
    assert!(lines.iter().any(|line| line == said), "{lines:?}");
}

/// **A POINTER THAT DOES NOT LEAD INTO BOOT RAM IS NOT WRITTEN THROUGH**: the erase goes a sector
/// at a time, as it would have, and the write says why.
#[test]
fn an_rp2350_block_erase_writes_through_no_pointer_outside_boot_ram() {
    let mut board = FakeRp2350::with_flash(2 * 64 * 1024);
    board.point_devinfo_at(0x2000_0100);
    let bytes = rp2350_image(64 * 1024);
    let (outcome, part, lines) = rp2350_write(board, &bytes, Erase::Blocks);

    outcome.unwrap_or_else(|why| panic!("{why}: {:?}", part.log));
    assert_eq!(part.erase_with_d8h, [false]);
    assert!(part.log.iter().all(|entry| !entry.starts_with("boot RAM")), "{:?}", part.log);
    let said = "0x20000100 is not in boot RAM, so the erase goes a 4 KiB sector at a time";
    assert!(lines.iter().any(|line| line.contains(said)), "{lines:?}");
}

/// **A FAULT RIGHT AFTER THE D8h BIT GOES ON STILL CLEARS IT**: the read that checks the set is the
/// first transfer after it, and its fault stops the write before anything is erased, with the bit
/// cleared on the way out and the fault reported.
#[test]
fn an_rp2350_block_erase_clears_the_d8h_bit_when_the_read_after_the_set_faults() {
    let mut board = FakeRp2350::with_flash(2 * 64 * 1024);
    board.fail_devinfo_read_while_set = Some(ProbeError::Ack(lamella_probe_core::Ack::Fault));
    let bytes = rp2350_image(64 * 1024);
    let (outcome, part, _) = rp2350_write(board, &bytes, Erase::Blocks);

    let why = outcome.expect_err("the read after the set faults");
    assert!(
        matches!(why, FlashError::Probe(ProbeError::Ack(lamella_probe_core::Ack::Fault))),
        "{why}"
    );
    assert_eq!(part.devinfo_word(), RP2350_DEVINFO_WORD, "{:?}", part.log);
    let set = first_at(&part.log, |entry| entry == "boot RAM set 0x00800000 at 0x400e0014");
    let failed = first_at(&part.log, |entry| entry == "FLASH_DEVINFO read failed");
    let clear = first_at(&part.log, |entry| entry == "boot RAM clear 0x00800000 at 0x400e0014");
    assert!(set < failed && failed < clear, "{:?}", part.log);
    assert!(part.erase_with_d8h.is_empty(), "nothing erased: {:?}", part.log);
}

/// **A CLEAR THAT FAILS TOO IS SAID, AND THE WRITE's SECOND ATTEMPT CLEARS THE BIT THE FIRST SET.**
/// The fault at the faster clock makes the write again at the fallback clock, whose reset-halt
/// leaves boot RAM as the first attempt left it, with the D8h bit set. Handed the record of the bit
/// as the write first found it, the second attempt erases by block and clears the bit, rather than
/// taking it for the chip's own setting.
#[test]
fn a_clear_that_fails_is_said_and_the_second_attempt_clears_the_bit_the_first_set() {
    use lamella_cmsis_dap_rp2350::{FALLBACK_SWD_CLOCK_HZ, SWD_CLOCK_HZ};
    use lamella_probe_core::Ack;

    let bytes = rp2350_image(64 * 1024 + 100);
    let board = FakeRp2350::with_flash(4 * 64 * 1024);
    let (written, clocks, lines, board) =
        write_rp2350_over(board, &bytes, Erase::Blocks, |clock_hz, board| {
            if clock_hz == SWD_CLOCK_HZ {
                board.fail_devinfo_read_while_set = Some(ProbeError::Ack(Ack::Fault));
                board.fail_clear = Some(ProbeError::Ack(Ack::Fault));
            }
        });

    let report = written.unwrap_or_else(|why| panic!("{why}: {:?} {lines:?}", board.log));
    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(clocks, vec![SWD_CLOCK_HZ, FALLBACK_SWD_CLOCK_HZ]);
    assert_eq!(&board.flash[..bytes.len()], &bytes[..]);
    assert_eq!(board.devinfo_word(), RP2350_DEVINFO_WORD, "{:?}", board.log);
    assert_eq!(board.erase_with_d8h, [true, true], "the second attempt erased by block");
    let unclear = "  FLASH_DEVINFO's D8h bit could not be cleared (the board's chip refused the debug \
                   request); the chip's next boot sets FLASH_DEVINFO up afresh";
    assert!(lines.iter().any(|line| line == unclear), "{lines:?}");
    let still = "  FLASH_DEVINFO still has the D8h bit an earlier attempt of this write set, so \
                 it is cleared after the erase";
    assert!(lines.iter().any(|line| line == still), "{lines:?}");
    assert!(!lines.iter().any(|line| line.contains("already allows")), "{lines:?}");
}

/// **A WRITE THAT PANICS WHILE THE D8h BIT IS SET CLEARS IT AS IT UNWINDS**: here the line that
/// says the erase panics, as printing it does when standard output has gone.
#[test]
fn a_write_that_panics_while_the_d8h_bit_is_set_clears_it_as_it_unwinds() {
    let bytes = rp2350_image(64 * 1024);
    let board = FakeRp2350::with_flash(2 * 64 * 1024);
    let mut backend = Rp2350Probe::new(board, 0x4c01_3477, "an RP2350")
        .erasing(Erase::Blocks)
        .saying(|line: &str| assert!(!line.contains("flash_op ERASE"), "standard output has gone"));
    let image = Image {
        bytes: &bytes,
        base: lamella_cmsis_dap_rp2350::XIP_BASE,
    };
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
    }));

    assert!(unwound.is_err(), "the line panicked");
    let part = &backend.target;
    assert_eq!(part.devinfo_word(), RP2350_DEVINFO_WORD, "{:?}", part.log);
    let set = first_at(&part.log, |entry| entry == "boot RAM set 0x00800000 at 0x400e0014");
    let clear = first_at(&part.log, |entry| entry == "boot RAM clear 0x00800000 at 0x400e0014");
    assert!(set < clear && part.erase_with_d8h.is_empty(), "{:?}", part.log);
}

/// **A WRITE HOLDS CORE 1 IN RESET FROM BEFORE ITS FIRST CALL UNTIL ITS LAST BYTE IS CHECKED.** The
/// reset that begins a write stops core 0 alone. A program that the board runs on core 1 would go on
/// reading its code out of the flash that is being erased, and storing into the SRAM that the image
/// is staged in. Once the image is written, core 1 comes out of its reset and waits in the boot ROM
/// for the new program to start it, as it does after a power-on.
#[test]
fn an_rp2350_write_holds_core_1_until_the_image_is_written() {
    let bytes = rp2350_image(1000);
    let mut board = FakeRp2350::new();
    board.core1 = Core1::Running;
    let (outcome, board, _) = rp2350_write(board, &bytes, Erase::Sectors);

    outcome.unwrap_or_else(|why| panic!("{why}: {:?}", board.log));
    assert_eq!(&board.flash[..bytes.len()], &bytes[..]);
    let held = first_at(&board.log, |entry| entry == "core 1 into reset");
    let erased = first_at(&board.log, |entry| entry.starts_with("erase "));
    let programmed = first_at(&board.log, |entry| entry.starts_with("program "));
    let let_go = first_at(&board.log, |entry| entry == "core 1 out of reset");
    let started = first_at(&board.log, |entry| entry == "reset_and_run");
    assert!(held < erased && programmed < let_go && let_go < started, "{:?}", board.log);
    assert_eq!(board.core1, Core1::Waiting);
}

/// Checks that a program that uses core 1 has what it needs after a write: it started once, and it
/// has core 1.
fn started_once_with_core_1(board: &FakeRp2350) {
    let starts = board.log.iter().filter(|entry| *entry == "reset_and_run").count();
    assert_eq!(starts, 1, "the program starts once: {:?}", board.log);
    assert_eq!(board.core1, Core1::Running, "{:?}", board.log);
    assert!(!board.program_waits_for_core1, "{:?}", board.log);
}

/// **A WRITE STARTS THE PROGRAM ONCE**, whether it writes an image, writes several spans, or finds
/// the image on the board already. Each start resets core 0 alone. A program that uses core 1 has
/// started it by the time a second start comes. The program then begins again and asks for core 1,
/// which is no longer in the boot ROM to answer, and it waits for ever.
#[test]
fn an_rp2350_write_starts_the_program_once() {
    let bytes = rp2350_image(1000);
    for already_there in [false, true] {
        let mut board = FakeRp2350::new();
        board.program_uses_core1 = true;
        if already_there {
            board.flash[..bytes.len()].copy_from_slice(&bytes);
        }
        let (outcome, board, _) = rp2350_write(board, &bytes, Erase::Sectors);
        outcome.unwrap_or_else(|why| panic!("{why}: {:?}", board.log));
        assert_eq!(board.flash_ops.is_empty(), already_there, "{:?}", board.flash_ops);
        started_once_with_core_1(&board);
    }

    let mut board = FakeRp2350::new();
    board.program_uses_core1 = true;
    let mut route = Rp2350Probe::new(board, 0x4c01_3477, "an RP2350");
    let spans = [(0, &bytes[..]), (8192, &bytes[..500])]
        .map(|(offset, bytes)| lamella_cmsis_dap_rp2350::Span { offset, bytes, header: 0 });
    route.write_spans(&spans, &[], &Allow::Any).expect("both spans are written");
    started_once_with_core_1(&route.target);
}

/// A write that finds the image on the board already only compares it, and holds core 1 for that
/// too: the comparison also runs from SRAM and reads the flash through the boot ROM's settings.
#[test]
fn an_rp2350_comparison_alone_holds_core_1_too() {
    let bytes = rp2350_image(1000);
    let mut board = FakeRp2350::new();
    board.flash[..bytes.len()].copy_from_slice(&bytes);
    board.core1 = Core1::Running;
    let (outcome, board, _) = rp2350_write(board, &bytes, Erase::Sectors);

    outcome.unwrap_or_else(|why| panic!("{why}: {:?}", board.log));
    assert!(board.flash_ops.is_empty(), "{:?}", board.flash_ops);
    let let_go = first_at(&board.log, |entry| entry == "core 1 out of reset");
    let started = first_at(&board.log, |entry| entry == "reset_and_run");
    assert!(let_go < started, "{:?}", board.log);
    assert_eq!(board.core1, Core1::Waiting);
}

/// **A WRITE THAT STOPS PART WAY LETS CORE 1 OUT OF ITS RESET**, whichever step stopped it. A board
/// whose core 1 stayed in reset would start the next program with half of it dead.
#[test]
fn an_rp2350_write_that_fails_lets_core_1_out_of_its_reset() {
    let bytes = rp2350_image(1000);
    let stops: [(&str, fn(&mut FakeRp2350)); 4] = [
        ("the comparison", |board| board.fail_xip_read = true),
        ("the erase", |board| board.erase_hangs_at = Some(lamella_cmsis_dap_rp2350::XIP_BASE)),
        ("the staging", |board| board.fail_staging = Some(ProbeError::Device("the staging RAM refused"))),
        ("the read-back", |board| board.corrupt_after_program = Some(7)),
    ];
    for (step, stop) in stops {
        let mut board = FakeRp2350::new();
        board.core1 = Core1::Running;
        stop(&mut board);
        let (outcome, board, _) = rp2350_write(board, &bytes, Erase::Sectors);
        assert!(outcome.is_err(), "{step} did not stop the write");
        assert_eq!(board.core1, Core1::Waiting, "{step} stopped the write: {:?}", board.log);
    }
}

/// A write that panics while core 1 is held lets it out of its reset as it unwinds: here the line
/// that says the erase panics, as printing it does when standard output has gone.
#[test]
fn a_write_that_panics_lets_core_1_out_of_its_reset_as_it_unwinds() {
    let bytes = rp2350_image(1000);
    let mut board = FakeRp2350::new();
    board.core1 = Core1::Running;
    let mut backend = Rp2350Probe::new(board, 0x4c01_3477, "an RP2350")
        .saying(|line: &str| assert!(!line.contains("flash_op ERASE"), "standard output has gone"));
    let image = Image {
        bytes: &bytes,
        base: lamella_cmsis_dap_rp2350::XIP_BASE,
    };
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
    }));

    let part = &backend.target;
    assert!(matches!(unwound, Err(_)), "the line panicked: {:?}", part.log);
    assert_eq!(part.core1, Core1::Waiting, "{:?}", part.log);
}

/// **A CORE 1 THAT DOES NOT GO INTO RESET STOPS THE WRITE BEFORE ANYTHING IS ERASED**, and the write
/// says which core it is.
#[test]
fn an_rp2350_write_stops_before_the_erase_when_core_1_is_not_held() {
    let bytes = rp2350_image(1000);
    let mut board = FakeRp2350::new();
    board.core1 = Core1::Running;
    board.core1_cannot_be_held = true;
    let (outcome, board, _) = rp2350_write(board, &bytes, Erase::Sectors);

    let why = outcome.expect_err("core 1 still runs").to_string();
    assert!(why.contains("core 1 did not go into reset"), "{why}");
    assert!(board.flash_ops.is_empty(), "{:?}", board.flash_ops);
}

/// **THE RP2350 ROUTE READS THE IMAGE BACK ONCE**, inside the part routine, and the contract compares
/// that one read against the caller's bytes. A second read of the same window would take as long
/// as the first, and could find nothing the first did not.
#[test]
fn the_rp2350_route_reads_the_image_back_once() {
    let bytes = rp2350_image(1000);
    let mut backend = Rp2350Probe::new(FakeRp2350::new(), 0x4c01_3477, "an RP2350");
    let report = flash(
        &mut backend,
        &Image {
            bytes: &bytes,
            base: lamella_cmsis_dap_rp2350::XIP_BASE,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the RP2350 sequence");

    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(backend.target.xip_reads, vec![1024, 256], "{:?}", backend.target.log);
    let log = &backend.target.log;
    assert!(!log.iter().any(|step| step == "halt"), "no halt for a second read: {log:?}");
}

/// Drives [`write_rp2350`] over one fake board kept across its attempts, each attempt's staging write
/// failing with what `fault` gives for that attempt's clock. Returns what the write returned, the
/// clock of each attempt, every line said, and the board as the attempts left it.
fn write_rp2350_on_a_fake(
    bytes: &[u8],
    mut fault: impl FnMut(u32) -> Option<ProbeError>,
) -> (Result<Report, String>, Vec<u32>, Vec<String>, FakeRp2350) {
    write_rp2350_over(FakeRp2350::new(), bytes, Erase::Sectors, |clock_hz, board| {
        board.fail_staging = fault(clock_hz);
    })
}

/// [`write_rp2350_on_a_fake`] over `board`, erasing the way `erase` says, with `prepare` setting
/// the board up for each attempt at that attempt's clock. Each attempt is handed the record of boot
/// RAM's D8h bit the one before it left, as the route hands it.
fn write_rp2350_over(
    board: FakeRp2350,
    bytes: &[u8],
    erase: Erase,
    mut prepare: impl FnMut(u32, &mut FakeRp2350),
) -> (Result<Report, String>, Vec<u32>, Vec<String>, FakeRp2350) {
    let image = Image {
        bytes,
        base: lamella_cmsis_dap_rp2350::XIP_BASE,
    };
    let mut board = Some(board);
    let mut clocks = Vec::new();
    let mut lines = Vec::new();
    let written = write_rp2350(
        |clock_hz, earlier, say| {
            clocks.push(clock_hz);
            let mut fake = board.take().expect("the board, back from the last attempt");
            prepare(clock_hz, &mut fake);
            let mut backend = Rp2350Probe::new(fake, 0x4c01_3477, "an RP2350")
                .erasing(erase)
                .remembering(earlier.clone())
                .saying(&mut *say);
            let written = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
                .map_err(|why| rp2350_failure(why, clock_hz));
            *earlier = backend.remembered();
            board = Some(backend.target);
            written
        },
        &mut |line: &str| lines.push(line.to_owned()),
    );
    (written, clocks, lines, board.expect("the board"))
}

/// The erases, programs and failed stagings on a fake board, in order.
fn rp2350_steps(board: &FakeRp2350) -> Vec<&str> {
    board
        .log
        .iter()
        .map(String::as_str)
        .filter(|step| {
            step.starts_with("erase") || step.starts_with("program") || *step == "staging failed"
        })
        .collect()
}

/// **A PROBE THAT CANNOT BE OPENED IS REFUSED SAYING THAT NOTHING WAS WRITTEN, BEFORE THE FIRST
/// WRITE ONLY.** The attempt at the faster clock opens the probe before anything else, so one it
/// cannot open has written nothing; the attempt at the fallback clock follows one that erased the
/// flash and began the write, so its refusal claims nothing of the kind.
#[test]
fn a_probe_that_cannot_be_opened_says_nothing_was_written_before_the_first_write_only() {
    let missing = "no probe is attached, or the one that is reports no serial number and so cannot be named.";
    let first =
        write_rp2350(|_, _, _| Err(Rp2350Failure::Unopened(missing.to_owned())), &mut |_| {});
    assert_eq!(first.err().as_deref(), Some(format!("{missing}\n\nNothing was written.").as_str()));
    let mut attempts = 0;
    let retried = write_rp2350(
        |_, _, _| {
            attempts += 1;
            Err(if attempts == 1 {
                Rp2350Failure::AtSpeed("the part answered FAULT".to_owned())
            } else {
                Rp2350Failure::Unopened(missing.to_owned())
            })
        },
        &mut |_| {},
    );
    assert_eq!(retried.err().as_deref(), Some(missing), "the first attempt had begun the write");
}

/// **A WRITE MADE AGAIN AT THE FALLBACK CLOCK SAYS WHAT BOTH ATTEMPTS DID.** The second finds the image on
/// the board when the first programmed it and failed after that, and the image was written all the same.
/// When the first failed while it compared, it had erased nothing, and the board did hold the image.
#[test]
fn a_write_made_again_is_held_only_when_the_first_attempt_wrote_nothing() {
    use lamella_cmsis_dap_rp2350::SWD_CLOCK_HZ;

    let bytes = rp2350_image(1000);
    for held_before in [false, true] {
        let mut board = FakeRp2350::new();
        if held_before {
            board.flash[..bytes.len()].copy_from_slice(&bytes);
        }
        let (written, clocks, lines, board) =
            write_rp2350_over(board, &bytes, Erase::Sectors, |clock_hz, board| {
                let failing = if held_before { 1 } else { 2 };
                board.fault_at_xip_read = (clock_hz == SWD_CLOCK_HZ).then_some(failing);
            });
        let report = written.expect("the write at the fallback clock");
        assert_eq!(clocks.len(), 2, "{lines:?}");
        assert_eq!(board.flash_ops.is_empty(), held_before, "{:?}", board.flash_ops);
        assert_eq!(&board.flash[..bytes.len()], &bytes[..]);
        assert!(lines.iter().any(|line| line.contains("image already matches")), "{lines:?}");
        assert_eq!(report.held, held_before, "{lines:?}");
    }
}

/// **EACH SPAN's COUNTS ARE THE WHOLE WRITE's**, over both attempts. The first attempt wrote two spans and failed
/// as it read the second one back, so the next attempt finds all three on the board: two were written all the
/// same, and the third, which the board held from the start, was not.
#[test]
fn a_write_made_again_counts_what_both_attempts_did_to_each_span() {
    let bytes = rp2350_image(1000);
    let mut board = FakeRp2350::with_flash(64 * 1024);
    board.flash[0x8000..0x8000 + 500].copy_from_slice(&bytes[..500]);
    let spans = [(0, &bytes[..]), (0x4000, &bytes[..700]), (0x8000, &bytes[..500])]
        .map(|(offset, bytes)| lamella_cmsis_dap_rp2350::Span { offset, bytes, header: 0 });
    board.fault_at_xip_read = Some(5);
    let mut first = Rp2350Probe::new(board, 0x4c01_3477, "an RP2350");
    let stopped = first.write_spans(&spans, &[], &Allow::Any);
    assert!(matches!(stopped, Err(FlashError::Probe(ProbeError::Ack(_)))), "{stopped:?}");
    let earlier = first.remembered();
    assert_eq!(first.target.flash_ops.len(), 4, "{:?}", first.target.flash_ops);

    let mut second = Rp2350Probe::new(first.target, 0x4c01_3477, "an RP2350").remembering(earlier);
    let (_, written) = second.write_spans(&spans, &[], &Allow::Any).expect("the second attempt");
    assert_eq!(second.target.flash_ops.len(), 4, "the second attempt only compared");
    let counts: Vec<_> = written.iter().map(|span| (span.sectors_erased, span.bytes_programmed)).collect();
    assert_eq!(counts, [(1, 1024), (1, 768), (0, 0)]);
}

/// **A TRANSFER FAULT AT THE FASTER CLOCK MAKES THE WHOLE WRITE AGAIN AT THE FALLBACK CLOCK**: one
/// line says so, and the second write erases, programs and reads back the whole image from the
/// start, on the board the first left erased and half-written.
#[test]
fn a_transfer_fault_at_the_faster_clock_makes_the_whole_write_again_at_the_fallback_clock() {
    use lamella_cmsis_dap_rp2350::{FALLBACK_SWD_CLOCK_HZ, SWD_CLOCK_HZ};

    let bytes = rp2350_image(1000);
    let (written, clocks, lines, board) = write_rp2350_on_a_fake(&bytes, |clock_hz| {
        (clock_hz == SWD_CLOCK_HZ).then_some(ProbeError::Ack(lamella_probe_core::Ack::Fault))
    });

    let report = written.expect("the write at the fallback clock");
    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(clocks, vec![SWD_CLOCK_HZ, FALLBACK_SWD_CLOCK_HZ]);
    assert_eq!(&board.flash[..bytes.len()], &bytes[..], "{:?}", board.log);
    assert_eq!(
        rp2350_steps(&board),
        ["erase 4096", "staging failed", "erase 4096", "program 1024"],
        "{:?}",
        board.log
    );
    assert_eq!(board.xip_reads, vec![1024, 1024, 256],
        "each attempt compares first; the second verifies the whole image after writing");
    let said: Vec<&String> = lines.iter().filter(|line| !line.starts_with("  ")).collect();
    assert_eq!(
        said,
        [&format!(
            "the write at {} MHz failed (the board's chip refused the debug request), so it is made again \
             from the start at {} MHz",
            SWD_CLOCK_HZ / 1_000_000,
            FALLBACK_SWD_CLOCK_HZ / 1_000_000
        )],
        "{lines:?}"
    );
}

/// **EVERY TRANSFER FAULT IS ONE THE FALLBACK ANSWERS, AND NOTHING ELSE IS**: no acknowledge, a WAIT
/// past the retries, a FAULT and a parity error at the faster clock; at the fallback clock nothing,
/// and at either clock no failure that is not a transfer's.
#[test]
fn only_a_transfer_fault_at_the_faster_clock_is_answered_at_the_fallback_clock() {
    use lamella_cmsis_dap_rp2350::{FALLBACK_SWD_CLOCK_HZ, SWD_CLOCK_HZ};
    use lamella_probe_core::Ack;

    let at_speed = |error: FlashError, clock_hz: u32| {
        matches!(rp2350_failure(error, clock_hz), Rp2350Failure::AtSpeed(_))
    };
    for ack in [Ack::NoAck, Ack::Wait, Ack::Fault, Ack::Unknown(0x08)] {
        assert!(at_speed(FlashError::Probe(ProbeError::Ack(ack)), SWD_CLOCK_HZ), "{ack:?}");
        assert!(!at_speed(FlashError::Probe(ProbeError::Ack(ack)), FALLBACK_SWD_CLOCK_HZ), "{ack:?}");
    }
    for error in [
        FlashError::Probe(ProbeError::Transport("the probe stopped answering".to_owned())),
        FlashError::Probe(ProbeError::Timeout("flash verify mismatch")),
        FlashError::Verify {
            address: 0x1000_0000,
            expected: 1,
            got: 2,
        },
    ] {
        let named = error.to_string();
        assert!(!at_speed(error, SWD_CLOCK_HZ), "{named}");
    }
}

/// A failure that is not a transfer fault is the answer at once: the write is not made again, and
/// nothing says it will be.
#[test]
fn a_failure_that_is_not_a_transfer_fault_is_not_made_again() {
    use lamella_cmsis_dap_rp2350::SWD_CLOCK_HZ;

    let bytes = rp2350_image(1000);
    let (written, clocks, lines, _) = write_rp2350_on_a_fake(&bytes, |_| {
        Some(ProbeError::Device("the staging RAM refused the image"))
    });

    let why = written.expect_err("a device error at either clock");
    assert!(why.contains("the staging RAM refused the image"), "{why}");
    assert_eq!(clocks, vec![SWD_CLOCK_HZ]);
    assert!(lines.iter().all(|line| line.starts_with("  ")), "{lines:?}");
}

/// A transfer fault at the fallback clock is the answer: there is no third write.
#[test]
fn a_transfer_fault_at_the_fallback_clock_is_the_answer() {
    use lamella_cmsis_dap_rp2350::{FALLBACK_SWD_CLOCK_HZ, SWD_CLOCK_HZ};

    let bytes = rp2350_image(1000);
    let (written, clocks, lines, board) = write_rp2350_on_a_fake(&bytes, |_| {
        Some(ProbeError::Ack(lamella_probe_core::Ack::NoAck))
    });

    let why = written.expect_err("a fault at both clocks");
    assert!(why.contains("the board did not answer the probe"), "{why}");
    assert_eq!(clocks, vec![SWD_CLOCK_HZ, FALLBACK_SWD_CLOCK_HZ]);
    assert_eq!(lines.iter().filter(|line| !line.starts_with("  ")).count(), 1, "{lines:?}");
    assert_eq!(rp2350_steps(&board), ["erase 4096", "staging failed", "erase 4096", "staging failed"]);
}

/// **AN IMAGE OF SIX AND A HALF MEGABYTES IS ERASED IN CALLS ITS POLL BUDGET COVERS.** The bootrom
/// erases a sector at a time, so an erase takes longer the more bytes it covers, while each call is
/// polled for its return a fixed number of times. So the route erases in calls of one 64 KiB block
/// each, and the image is erased, written and read back whole.
#[test]
fn an_image_of_six_and_a_half_megabytes_is_erased_in_calls_its_poll_budget_covers() {
    let bytes = rp2350_image(6_503_752);
    let mut board = FakeRp2350::with_flash(8 * 1024 * 1024);
    board.erase_polls_per_sector = 130;
    let mut backend = Rp2350Probe::new(board, 0x4c01_3477, "an RP2350");
    let written = flash(
        &mut backend,
        &Image {
            bytes: &bytes,
            base: lamella_cmsis_dap_rp2350::XIP_BASE,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    );

    let erases: Vec<&str> =
        rp2350_steps(&backend.target).into_iter().filter(|step| step.starts_with("erase")).collect();
    let report = written.unwrap_or_else(|why| panic!("{why}, after {erases:?}"));
    assert_eq!(report.verification, Verification::ReadBack);
    assert!(backend.target.flash[..bytes.len()] == bytes[..], "the image, whole");
    assert_eq!(erases.len(), 100, "{erases:?}");
    assert!(erases[..99].iter().all(|step| *step == "erase 65536"), "{erases:?}");
    assert_eq!(erases[99], "erase 16384");
}

/// **AN ERASE CALL THAT DOES NOT RETURN IS NAMED, AND THE NEXT WRITE STARTS OVER WITHOUT THE PROGRAM
/// IT DESTROYED.** The failure says which call and where, nothing is programmed after it, and the
/// board it leaves -- erased up to the call that hung, its last program no longer whole -- takes the
/// next write whole, because that write reads nothing of the program it replaces.
#[test]
fn an_erase_call_that_does_not_return_is_named_and_the_next_write_starts_over() {
    let old = vec![0x5a; 512 * 1024];
    let new = rp2350_image(500 * 1024);
    let mut board = FakeRp2350::with_flash(1024 * 1024);
    board.flash[..old.len()].copy_from_slice(&old);
    board.erase_hangs_at = Some(lamella_cmsis_dap_rp2350::XIP_BASE + 0x3_1000);
    let image = Image {
        bytes: &new,
        base: lamella_cmsis_dap_rp2350::XIP_BASE,
    };

    let lines = std::cell::RefCell::new(Vec::<String>::new());
    let mut backend = Rp2350Probe::new(board, 0x4c01_3477, "an RP2350")
        .saying(|line: &str| lines.borrow_mut().push(line.to_owned()));
    let why = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
        .expect_err("the fourth call never returns")
        .to_string();
    assert!(why.contains("the callee did not return"), "{why}");
    let failed = "  flash_op ERASE call 4 of 8 (65536 bytes at 0x10030000) did not complete: timed out \
                  waiting for call_target: the callee did not return";
    assert!(lines.borrow().iter().any(|line| line == failed), "{:?}", lines.borrow());
    let mut board = backend.target;
    assert!(board.flash[..0x3_1000].iter().all(|byte| *byte == 0xFF), "erased up to the hang");
    assert!(board.flash[0x3_1000..old.len()].iter().all(|byte| *byte == 0x5a), "the rest untouched");
    let steps = rp2350_steps(&board);
    assert!(!steps.iter().any(|step| step.starts_with("program")), "programmed after: {steps:?}");

    board.erase_hangs_at = None;
    board.log.clear();
    let mut backend = Rp2350Probe::new(board, 0x4c01_3477, "an RP2350");
    let report = flash(&mut backend, &image, VerifyPolicy::ReadBack, &Allow::Any)
        .expect("the write after the failed one");
    assert_eq!(report.verification, Verification::ReadBack);
    assert!(backend.target.flash[..new.len()] == new[..], "the new image, whole");
}

use lamella_cmsis_dap_rp2350::{Span, SpanWrite};

/// The span tests' board's flash: 1 MiB, with an image's place at its start, a region's at
/// [`REGION_AT`], and a stored network in its last two sectors, [`KEPT`].
const SPAN_FLASH: usize = 1024 * 1024;
/// Where the span tests' region starts, in bytes from the start of the flash.
const REGION_AT: u32 = 0xC_0000;
/// The two sectors the span tests' board keeps its stored network in.
const KEPT: core::ops::Range<u32> = 0xF_E000..0x10_0000;
/// One erase unit.
const SECTOR: usize = 4096;
/// DEMCR, which the part routine writes to catch the reset it starts every write with.
const DEMCR: u32 = 0xe000_edfc;

/// A board for the span tests: erased, but for a program deployed between the image's place and
/// the region's, and a stored network in its last two sectors.
fn span_board() -> FakeRp2350 {
    let mut board = FakeRp2350::with_flash(SPAN_FLASH);
    board.flash[0x2_0000..0x3_0000].fill(0x5a);
    for (index, byte) in board.flash[KEPT.start as usize..].iter_mut().enumerate() {
        *byte = (index % 13) as u8;
    }
    board
}

/// A region's bytes: `sectors` erase units, its first sector its directory, with `seed` making two
/// regions differ.
fn region_bytes(sectors: usize, seed: u8) -> Vec<u8> {
    (0..sectors * SECTOR).map(|index| ((index % 241) as u8) ^ seed).collect()
}

/// The span of `bytes` from `offset`, its first `header` bytes its directory.
fn span(offset: u32, bytes: &[u8], header: u32) -> Span<'_> {
    Span { offset, bytes, header }
}

/// The region at [`REGION_AT`] with its directory, then the image at the start of the flash: the
/// order an RP2350 probe write takes them in.
fn region_then_image<'a>(region: &'a [u8], image: &'a [u8]) -> [Span<'a>; 2] {
    [
        Span { offset: REGION_AT, bytes: region, header: SECTOR as u32 },
        Span { offset: 0, bytes: image, header: 0 },
    ]
}

/// What [`Rp2350Probe::write_spans`] answers: the part's identity and what was done to each span.
type SpansWritten = Result<(PartIdentity, Vec<SpanWrite>), FlashError>;

/// Writes `spans` through an RP2350 probe route over `board`, keeping `keep`, and hands back the
/// outcome, the board, and the lines the write said.
fn write_spans_over(
    board: FakeRp2350,
    spans: &[Span<'_>],
    keep: &[core::ops::Range<u32>],
) -> (SpansWritten, FakeRp2350, Vec<String>) {
    let lines = std::cell::RefCell::new(Vec::<String>::new());
    let mut backend = Rp2350Probe::new(board, 0x4c01_3477, "an RP2350")
        .saying(|line: &str| lines.borrow_mut().push(line.to_owned()));
    let outcome = backend.write_spans(spans, keep, &Allow::Any);
    (outcome, backend.target, lines.into_inner())
}

/// Where in `board`'s events the first one starting with `prefix` sits.
fn first_event(board: &FakeRp2350, prefix: &str) -> usize {
    board
        .events
        .iter()
        .position(|event| event.starts_with(prefix))
        .unwrap_or_else(|| panic!("no `{prefix}`: {:?}", board.events))
}

/// The bytes the region at [`REGION_AT`] covers on `board`, `len` of them.
fn region_on(board: &FakeRp2350, len: usize) -> &[u8] {
    &board.flash[REGION_AT as usize..REGION_AT as usize + len]
}

/// The part as a refused write leaves it: no flash operation, no read of the flash, no reset, no
/// stub staged, and every byte of the flash as it was.
fn assert_untouched(case: &str, board: &FakeRp2350, before: &[u8]) {
    assert!(board.flash_ops.is_empty(), "{case}: {:?}", board.flash_ops);
    assert!(board.xip_reads.is_empty(), "{case}: {:?}", board.xip_reads);
    assert!(!board.ram.contains_key(&DEMCR), "{case}: the part was reset");
    assert!(!board.ram.contains_key(&RP2350_STUBS), "{case}: a stub was staged");
    assert!(board.flash == before, "{case}: the flash changed");
}

/// **AN IMAGE AND A REGION ARE WRITTEN EACH AS ITS OWN SPAN, AND NOTHING BETWEEN OR BESIDE THEM IS
/// TOUCHED**: the program deployed between them and the stored network above the region keep every
/// byte, every erase and program lies inside one span's sectors, and the image's last sector is
/// padded erased.
#[test]
fn rp2350_spans_erase_and_program_only_their_own_sectors() {
    let image = rp2350_image(2 * SECTOR + 100);
    let region = region_bytes(5, 0x33);
    let board = span_board();
    let between = board.flash[3 * SECTOR..REGION_AT as usize].to_vec();
    let above = board.flash[REGION_AT as usize + region.len()..].to_vec();
    let spans = region_then_image(&region, &image);
    let (outcome, board, _) = write_spans_over(board, &spans, &[KEPT]);
    let (_, written) = outcome.expect("both spans written");

    assert_eq!(&board.flash[..image.len()], &image[..]);
    assert!(board.flash[image.len()..3 * SECTOR].iter().all(|&byte| byte == 0xFF), "erased padding");
    assert_eq!(region_on(&board, region.len()), &region[..]);
    assert!(board.flash[3 * SECTOR..REGION_AT as usize] == between[..], "the program between the spans");
    assert!(board.flash[REGION_AT as usize + region.len()..] == above[..], "the stored network above");
    for &(_, at, length) in &board.flash_ops {
        let inside = spans.iter().any(|span| {
            let start = XIP_BASE + span.offset;
            let end = start + (span.bytes.len().div_ceil(SECTOR) * SECTOR) as u32;
            at >= start && at + length as u32 <= end
        });
        assert!(inside, "{at:#x}+{length} is outside every span: {:?}", board.flash_ops);
    }
    assert_eq!((written[0].sectors_erased, written[0].bytes_programmed), (5, region.len()));
    assert_eq!((written[1].sectors_erased, written[1].bytes_programmed), (3, 2 * SECTOR + 256));
}

/// **A REGION THE FLASH ALREADY HOLDS IS HELD WHOLE**: nothing of it is erased or programmed, and it
/// is read once, by the comparison, while the image beside it is written.
#[test]
fn an_rp2350_region_the_flash_already_holds_is_held_whole() {
    let image = rp2350_image(SECTOR);
    let region = region_bytes(5, 0x33);
    let mut board = span_board();
    board.flash[REGION_AT as usize..REGION_AT as usize + region.len()].copy_from_slice(&region);
    let (outcome, board, _) = write_spans_over(board, &region_then_image(&region, &image), &[KEPT]);
    let (_, written) = outcome.expect("the image written beside the held region");

    assert_eq!((written[0].sectors_erased, written[0].bytes_programmed), (0, 0), "the region held");
    assert_eq!(written[0].read.len(), region.len() / 4, "its comparison's read, handed back");
    let read_at = format!("read {:#010x}", XIP_BASE + REGION_AT);
    let reads = board.events.iter().filter(|event| event.starts_with(&read_at)).count();
    assert_eq!(reads, 1, "one comparison and no second read: {:?}", board.events);
    assert!(board.flash_ops.iter().all(|&(_, at, _)| at < XIP_BASE + REGION_AT), "{:?}", board.flash_ops);
    assert_eq!((written[1].sectors_erased, written[1].bytes_programmed), (1, SECTOR));
}

/// **A SPAN WITH A DIRECTORY, WRITTEN ALONE AND ALREADY HELD, IS NOT CALLED AN IMAGE**: the part
/// routine says the flash holds the bytes it compared, and an image written alone and held keeps its
/// own line.
#[test]
fn an_rp2350_region_alone_the_flash_already_holds_is_not_called_an_image() {
    let held = |lines: &[String], said: &str| lines.iter().any(|line| line.trim_start() == said);
    let region = region_bytes(5, 0x33);
    let mut board = span_board();
    board.flash[REGION_AT as usize..REGION_AT as usize + region.len()].copy_from_slice(&region);
    let (outcome, _, lines) = write_spans_over(board, &[span(REGION_AT, &region, SECTOR as u32)], &[KEPT]);
    let (_, written) = outcome.expect("the region alone, held");
    assert_eq!((written[0].sectors_erased, written[0].bytes_programmed), (0, 0), "the region held");
    assert!(
        held(&lines, "the flash already holds these bytes; resetting the chip without erasing or programming."),
        "{lines:?}"
    );
    assert!(lines.iter().all(|line| !line.contains("image")), "{lines:?}");

    let image = rp2350_image(SECTOR);
    let mut board = span_board();
    board.flash[..image.len()].copy_from_slice(&image);
    let (outcome, _, lines) = write_spans_over(board, &[span(0, &image, 0)], &[KEPT]);
    let (_, written) = outcome.expect("the image alone, held");
    assert_eq!((written[0].sectors_erased, written[0].bytes_programmed), (0, 0), "the image held");
    assert!(held(&lines, "image already matches; resetting to boot it without erasing or programming."), "{lines:?}");
}

/// **A CHANGE TO THE IMAGE ALONE REWRITES THE IMAGE's DIFFERING SECTOR ALONE**, and the region beside
/// it is held.
#[test]
fn an_rp2350_image_only_change_rewrites_only_its_own_sector() {
    let image = rp2350_image(3 * SECTOR);
    let region = region_bytes(5, 0x33);
    let mut board = span_board();
    board.flash[..image.len()].copy_from_slice(&image);
    board.flash[SECTOR + 9] ^= 1;
    board.flash[REGION_AT as usize..REGION_AT as usize + region.len()].copy_from_slice(&region);
    let (outcome, board, _) = write_spans_over(board, &region_then_image(&region, &image), &[KEPT]);
    let (_, written) = outcome.expect("the image's one sector");

    let changed = XIP_BASE + SECTOR as u32;
    assert_eq!(board.flash_ops, [(0, changed, SECTOR), (1, changed, SECTOR)]);
    assert_eq!((written[0].sectors_erased, written[0].bytes_programmed), (0, 0), "the region held");
    assert_eq!((written[1].sectors_erased, written[1].bytes_programmed), (1, SECTOR));
    assert_eq!(&board.flash[..image.len()], &image[..]);
}

/// **A CHANGE TO THE REGION ALONE REWRITES ITS DIFFERING SECTOR AND ITS DIRECTORY, AND NOTHING
/// ELSE**: the directory erased first and programmed last, even though its own bytes matched, and the
/// image held.
#[test]
fn an_rp2350_region_only_change_rewrites_its_sector_and_its_directory() {
    let image = rp2350_image(3 * SECTOR);
    let region = region_bytes(5, 0x33);
    let mut board = span_board();
    board.flash[..image.len()].copy_from_slice(&image);
    board.flash[REGION_AT as usize..REGION_AT as usize + region.len()].copy_from_slice(&region);
    board.flash[REGION_AT as usize + 3 * SECTOR + 17] ^= 1;
    let (outcome, board, _) = write_spans_over(board, &region_then_image(&region, &image), &[KEPT]);
    let (_, written) = outcome.expect("the region's sector and its directory");

    let directory = XIP_BASE + REGION_AT;
    let changed = directory + 3 * SECTOR as u32;
    assert_eq!(
        board.flash_ops,
        [(0, directory, SECTOR), (0, changed, SECTOR), (1, changed, SECTOR), (1, directory, SECTOR)]
    );
    assert_eq!((written[0].sectors_erased, written[0].bytes_programmed), (2, 2 * SECTOR));
    assert_eq!((written[1].sectors_erased, written[1].bytes_programmed), (0, 0), "the image held");
    assert_eq!(region_on(&board, region.len()), &region[..]);
}

/// **A REGION's DIRECTORY IS ERASED BEFORE ANY OTHER SECTOR OF THE REGION, AND PROGRAMMED ONLY AFTER
/// EVERY OTHER SECTOR HAS BEEN PROGRAMMED AND READ BACK.**
#[test]
fn an_rp2350_region_directory_is_erased_first_and_programmed_last_over_a_verified_body() {
    let region = region_bytes(5, 0x33);
    let spans = [Span { offset: REGION_AT, bytes: &region, header: SECTOR as u32 }];
    let (outcome, board, _) = write_spans_over(span_board(), &spans, &[KEPT]);
    outcome.expect("the region written");

    let directory = XIP_BASE + REGION_AT;
    let body = directory + SECTOR as u32;
    let directory_erased = first_event(&board, &format!("erase {directory:#010x}"));
    let body_erased = first_event(&board, &format!("erase {body:#010x}"));
    let body_programmed = first_event(&board, &format!("program {body:#010x}"));
    let body_read = first_event(&board, &format!("read {body:#010x}"));
    let directory_programmed = first_event(&board, &format!("program {directory:#010x}"));
    assert!(directory_erased < body_erased, "{:?}", board.events);
    assert!(body_erased < body_programmed && body_programmed < body_read, "{:?}", board.events);
    assert!(body_read < directory_programmed, "the body read back first: {:?}", board.events);
    assert_eq!(region_on(&board, region.len()), &region[..]);
}

/// **A WRITE CUT SHORT BEFORE ITS DIRECTORY IS PROGRAMMED LEAVES THE DIRECTORY ERASED**: a body that
/// does not read back right stops the write with the directory erased and never programmed, and an
/// erase that does not return stops it the same way.
#[test]
fn an_rp2350_write_cut_short_before_its_directory_is_programmed_leaves_it_erased() {
    let old = region_bytes(5, 0x11);
    let new = region_bytes(5, 0x33);
    let spans = [Span { offset: REGION_AT, bytes: &new, header: SECTOR as u32 }];
    let directory = XIP_BASE + REGION_AT;
    for cut in ["a body that does not read back", "an erase that does not return"] {
        let mut board = span_board();
        board.flash[REGION_AT as usize..REGION_AT as usize + old.len()].copy_from_slice(&old);
        if cut.starts_with("a body") {
            board.corrupt_after_program = Some(REGION_AT as usize + 2 * SECTOR + 5);
        } else {
            board.erase_hangs_at = Some(directory + 3 * SECTOR as u32);
        }
        let (outcome, board, _) = write_spans_over(board, &spans, &[KEPT]);
        assert!(outcome.is_err(), "{cut}");
        assert!(region_on(&board, SECTOR).iter().all(|&byte| byte == 0xFF), "{cut}: the directory erased");
        let programmed = format!("program {directory:#010x}");
        assert!(!board.events.iter().any(|event| event.starts_with(&programmed)), "{cut}: {:?}", board.events);
        assert!(!board.log.iter().any(|step| step == "reset_and_run"), "{cut}: {:?}", board.log);
    }
}

/// **A SPAN THAT REACHES THE FLASH THE WRITE KEEPS IS REFUSED BEFORE ANYTHING IS RESET**: a region
/// reaching into the board's stored network leaves every byte as it was, and the part not reset.
#[test]
fn an_rp2350_span_reaching_the_stored_network_is_refused_before_anything_is_reset() {
    let image = rp2350_image(SECTOR);
    let region = region_bytes(2, 0x33);
    let board = span_board();
    let before = board.flash.clone();
    let spans = [
        Span { offset: KEPT.start - SECTOR as u32, bytes: &region, header: SECTOR as u32 },
        Span { offset: 0, bytes: &image, header: 0 },
    ];
    let (outcome, board, lines) = write_spans_over(board, &spans, &[KEPT]);
    let why = outcome.expect_err("a span over the stored network").to_string();
    assert!(why.contains("keep"), "{why}");
    assert!(lines.iter().any(|line| line.contains("0x000fe000")), "the line names the place: {lines:?}");
    assert_untouched("the stored network", &board, &before);
}

/// **SPANS THAT SHARE A SECTOR, A SPAN THAT STARTS INSIDE ONE OR PASSES THE FLASH's 16 MiB, AND A
/// DIRECTORY THAT IS NOT WHOLE SECTORS INSIDE ITS SPAN ARE EACH REFUSED BEFORE ANYTHING IS RESET.**
#[test]
fn rp2350_spans_that_cannot_be_written_sector_by_sector_are_refused_before_anything_is_reset() {
    let two = rp2350_image(SECTOR + 1);
    let one = region_bytes(1, 0x33);
    let cases = [
        ("two spans sharing a sector", vec![span(0, &two, 0), span(SECTOR as u32, &one, 0)]),
        ("a span starting inside a sector", vec![span(0x800, &one, 0)]),
        ("a span past the flash's 16 MiB", vec![span(0x00FF_F000, &two, 0)]),
        ("a directory that is not whole sectors", vec![span(REGION_AT, &one, 100)]),
        ("a directory longer than its span", vec![span(REGION_AT, &one, 2 * SECTOR as u32)]),
    ];
    for (case, spans) in cases {
        let board = span_board();
        let before = board.flash.clone();
        let (outcome, board, _) = write_spans_over(board, &spans, &[KEPT]);
        assert!(outcome.is_err(), "{case}");
        assert_untouched(case, &board, &before);
    }
}

/// **AN RP2350 PROBE WRITE TAKES ITS REGIONS BY THEIR BASES, THEN ITS IMAGE**, each at its offset in
/// the flash; a region alone is a write, and a piece placed below the flash's window is refused.
#[test]
fn an_rp2350_probe_write_takes_its_regions_by_base_then_its_image() {
    use crate::region::RegionSpan;
    use crate::Piece::{Image as TheImage, Region};

    let region = |name: &str, base: u32| RegionSpan {
        name: name.to_owned(),
        base,
        bytes: vec![1; SECTOR],
        sha256: [0; 32],
        header: SECTOR as u32,
        notices: Vec::new(),
    };
    let regions = [region("high", XIP_BASE + 0xE_0000), region("low", XIP_BASE + REGION_AT)];
    let image = [7u8; 10];
    let order = crate::rp2350_order(Some(&image), &regions);
    assert_eq!(order, [Region(1), Region(0), TheImage]);
    let spans = crate::rp2350_spans(XIP_BASE, Some(&image), &regions, &order).expect("the spans");
    let placed: Vec<_> = spans.iter().map(|span| (span.offset, span.bytes.len(), span.header)).collect();
    assert_eq!(placed, [(REGION_AT, SECTOR, 4096), (0xE_0000, SECTOR, 4096), (0, 10, 0)]);
    assert_eq!(crate::rp2350_order(None, &regions), [Region(1), Region(0)], "a region alone");
    let below = [region("low.region.bin", 0x0800_0000)];
    let why = crate::rp2350_spans(XIP_BASE, None, &below, &crate::rp2350_order(None, &below))
        .expect_err("below the flash's window");
    assert!(why.contains("low.region.bin") && why.contains("0x08000000"), "{why}");
}

/// **THE FLASH AN RP2350 PROBE WRITE KEEPS IS THE BOARD's OWN STORED NETWORK**, at the place its own
/// facts state: a Pico Plus 2 W's last two sectors of 16 MB, a Pico 2 W's of 4 MB, and nothing on a
/// board that keeps none.
#[test]
fn an_rp2350_probe_write_keeps_the_boards_own_stored_network() {
    let last_two_of_16_mb = 0xFF_E000..0x100_0000;
    let last_two_of_4_mb = 0x3F_E000..0x40_0000;
    assert_eq!(crate::rp2350_kept("pimoroni-pico-plus-2-w").expect("its place"), [last_two_of_16_mb]);
    assert_eq!(crate::rp2350_kept("raspberrypi-pico-2-w").expect("its place"), [last_two_of_4_mb]);
    assert_eq!(crate::rp2350_kept("raspberrypi-pico-2").expect("no place"), []);
    assert!(crate::rp2350_kept("no-such-board").is_err());
}

/// **EACH REGION's READ-BACK IS CHECKED AGAINST ITS RECORD's SHA-256**, and each piece is reported,
/// held or written, in the order the write took it.
#[test]
fn an_rp2350_probe_write_reports_each_region_and_checks_its_hash() {
    use crate::region::{RegionOutcome, RegionSpan};

    let bytes = region_bytes(2, 0x33);
    let region = |name: &str, base: u32, sha256: [u8; 32]| RegionSpan {
        name: name.to_owned(),
        base,
        bytes: bytes.clone(),
        sha256,
        header: SECTOR as u32,
        notices: Vec::new(),
    };
    let words = |bytes: &[u8]| -> Vec<u32> {
        bytes.chunks(4).map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]])).collect()
    };
    let good = lamella_pe::sha256::sha256(&bytes);
    let regions = [region("radio", XIP_BASE + REGION_AT, good), region("extra", XIP_BASE + 0xE_0000, good)];
    let mut image = rp2350_image(100);
    let order = crate::rp2350_order(Some(&image), &regions);
    image.resize(256, 0xFF);
    let written = [
        SpanWrite { sectors_erased: 2, bytes_programmed: bytes.len(), read: words(&bytes) },
        SpanWrite { sectors_erased: 0, bytes_programmed: 0, read: words(&bytes) },
        SpanWrite { sectors_erased: 1, bytes_programmed: 256, read: words(&image) },
    ];
    let identity = PartIdentity { value: 0x5566_7788_1122_3344, what: "an RP2350" };
    let mechanism = "an SWD probe, by the chip's own bootrom flash API";
    let report = crate::rp2350_report(identity.clone(), mechanism, XIP_BASE, Some(&image[..100]), &regions, &order, &written)
        .expect("the report");
    assert_eq!(
        report.regions,
        [
            ("radio".to_owned(), RegionOutcome::Written { sectors: 2, bytes: bytes.len() }),
            ("extra".to_owned(), RegionOutcome::Held),
        ]
    );
    let shown = report.image.expect("the image's report");
    assert!(!shown.held, "the image was programmed");
    assert_eq!((shown.base, shown.bytes, shown.verification), (XIP_BASE, 100, Verification::ReadBack));

    let held = [
        SpanWrite { sectors_erased: 0, bytes_programmed: 0, read: words(&bytes) },
        SpanWrite { sectors_erased: 0, bytes_programmed: 0, read: words(&bytes) },
        SpanWrite { sectors_erased: 0, bytes_programmed: 0, read: words(&image) },
    ];
    let report = crate::rp2350_report(identity.clone(), mechanism, XIP_BASE, Some(&image[..100]), &regions, &order, &held)
        .expect("the report");
    let shown = report.image.expect("the image's report");
    assert!(shown.held, "the flash already held the image: nothing was erased or programmed");

    let wrong = [region("radio", XIP_BASE + REGION_AT, [0xab; 32])];
    let why = crate::rp2350_report(identity, mechanism, XIP_BASE, None, &wrong, &crate::rp2350_order(None, &wrong), &written[..1])
        .expect_err("a read-back whose hash is not the record's");
    assert!(why.contains("radio") && why.contains(&"ab".repeat(32)) && why.contains(&hex(&good)), "{why}");
}

/// **A REGION WRITTEN ALONE STILL SAYS WHICH PART IT WROTE**: with no image's report to carry it, the
/// write's report keeps what the part answered before the write, whether the region was written or held.
#[test]
fn an_rp2350_probe_write_of_a_region_alone_reports_the_part() {
    use crate::region::RegionSpan;

    let bytes = region_bytes(2, 0x33);
    let regions = [RegionSpan {
        name: "radio".to_owned(),
        base: XIP_BASE + REGION_AT,
        bytes: bytes.clone(),
        sha256: lamella_pe::sha256::sha256(&bytes),
        header: SECTOR as u32,
        notices: Vec::new(),
    }];
    let read: Vec<u32> = bytes.chunks(4).map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]])).collect();
    let identity = PartIdentity { value: 0x5566_7788_1122_3344, what: "an RP2350" };
    let mechanism = "an SWD probe, by the chip's own bootrom flash API";
    let order = crate::rp2350_order(None, &regions);
    for (sectors_erased, bytes_programmed) in [(2, bytes.len()), (0, 0)] {
        let written = [SpanWrite { sectors_erased, bytes_programmed, read: read.clone() }];
        let report = crate::rp2350_report(identity.clone(), mechanism, XIP_BASE, None, &regions, &order, &written)
            .expect("the report");
        assert!(report.image.is_none(), "no image was written");
        assert_eq!(report.part.as_ref(), Some(&identity), "the part's answer, with {sectors_erased} sectors erased");
    }
}

/// `bytes` as lowercase hexadecimal.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

use crate::settings::SettingsFlash;
use lamella_cmsis_dap_rp2350::{FlashSession, XIP_BASE};
use lamella_net_core::wifi::{BootConnection, RecordWrite, Reconnection, security};
use lamella_stored_settings::{Record, RegionStore};

/// Where a Pico 2 W keeps its stored settings: the last two 4 KiB sectors of its 4 MB flash.
const SETTINGS_AT: u32 = 0x3F_E000;
/// One slot: one erase unit of the flash.
const SETTINGS_UNIT: u32 = 0x1000;
/// The boot ROM's flash lock in boot RAM, as the part crate claims and releases it.
const BOOTLOCK_FLASH_OP: u32 = 0x400e_0810;

/// A Pico 2 W's flash behind the RP2350 fake, whose XIP reads show what the cache holds until the
/// cache is flushed, as the part's own do.
fn settings_board() -> FakeRp2350 {
    let mut board = FakeRp2350::with_flash(0x40_0000);
    board.models_cache = true;
    board
}

/// A secured network, as `lamella wifi set` stores one.
fn stored_network(name: &[u8], secret: &[u8]) -> Record {
    Record::new(name, secret, security::WPA2 | security::WPA3, Reconnection::Automatic, BootConnection::Background)
        .expect("a network")
}

/// Runs `work` on the stored-settings slots of `board`'s flash through one session of its probe
/// route, then closes the session.
fn through_the_route<R>(board: &mut FakeRp2350, work: impl FnOnce(&mut RegionStore<'_, SettingsFlash<'_, FakeRp2350>>) -> R) -> R {
    let mut flash = SettingsFlash::Rp2350(FlashSession::open(board).expect("the session opens"));
    let mut store = RegionStore::open(&mut flash, SETTINGS_AT, SETTINGS_UNIT).expect("both slots read");
    let outcome = work(&mut store);
    assert_eq!(store.error(), None, "the flash gave no error");
    drop(store);
    flash.close().expect("the board starts again");
    outcome
}

/// **A NETWORK STORED THROUGH A PROBE LANDS AT THE PLACE THE BOARD STATES, AND NOWHERE ELSE**: one
/// page programmed at the first slot, which reads erased and so takes no erase, every other byte of
/// the flash as it was, the boot ROM's lock released and the board started again.
#[test]
fn a_network_stored_through_the_rp2350_route_lands_at_the_boards_place_and_the_board_starts_again() {
    let mut board = settings_board();
    let written = through_the_route(&mut board, |store| {
        lamella_stored_settings::store(store, &stored_network(b"Home Net", b"hunter2hunter2"))
    });
    assert_eq!(written, RecordWrite::Written);
    let at = SETTINGS_AT as usize;
    assert_eq!(&board.flash[at..at + 4], b"LWFR", "format 1's magic at the first slot");
    assert_eq!(board.flash_ops, [(1, XIP_BASE + SETTINGS_AT, 256)], "{:?}", board.log);
    assert!(board.flash[..at].iter().chain(&board.flash[at + 256..]).all(|&byte| byte == 0xFF), "nothing else changed");
    assert_eq!(board.ram.get(&BOOTLOCK_FLASH_OP), Some(&0), "the boot ROM's flash lock is released");
    assert_eq!(board.log.last().map(String::as_str), Some("reset_and_run"), "{:?}", board.log);
}

/// **A WRITE WHOSE RESET CAUGHT THE CHIP BEFORE ITS LAST BOOT LOADED THE PARTITION TABLE LOADS THE
/// TABLE ITSELF, AND WRITES.** The boot ROM permits no flash operation while its resident partition
/// table is not loaded, a boot loads it only partway through, and the route catches its reset at the
/// reset vector, before the boot ROM's first instruction. So a write made a moment after a reset
/// would otherwise be refused at its first erase.
#[test]
fn an_rp2350_write_whose_reset_caught_the_chip_before_its_boot_loaded_the_partition_table_writes() {
    let bytes = rp2350_image(3 * 4096);
    let mut board = FakeRp2350::new();
    board.partition_table_loaded = false;
    let (outcome, board, lines) = rp2350_write(board, &bytes, Erase::Sectors);
    let report = match outcome {
        Ok(report) => report,
        Err(error) => panic!("{error}\n{:?}\n{lines:?}", board.log),
    };
    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(&board.flash[..bytes.len()], &bytes[..]);
    assert_eq!(board.partition_table_loads, 1, "the table is loaded once, before the first flash_op");
}

/// **A NETWORK STORED THROUGH A PROBE A MOMENT AFTER A RESET LANDS TOO**: the session loads the boot
/// ROM's partition table before its first flash operation, as a whole-image write does.
#[test]
fn a_network_stored_through_the_rp2350_route_on_a_chip_caught_before_its_boot_loaded_the_partition_table_lands() {
    let mut board = settings_board();
    board.partition_table_loaded = false;
    let written = through_the_route(&mut board, |store| {
        lamella_stored_settings::store(store, &stored_network(b"Home Net", b"hunter2hunter2"))
    });
    assert_eq!(written, RecordWrite::Written);
    let at = SETTINGS_AT as usize;
    assert_eq!(&board.flash[at..at + 4], b"LWFR", "format 1's magic at the first slot");
    assert_eq!(board.partition_table_loads, 1, "the table is loaded once, before the first flash_op");
}

/// **A FLASH OPERATION THE BOOT ROM REFUSES IS NAMED BY WHAT THE BOOT ROM SAID**, not reported as
/// something that timed out. The write stops there, and like every write that stops it leaves the
/// chip halted rather than starting what may be a partly erased image. The next write does not need
/// the chip started: it catches it again and loads the boot ROM's partition table itself.
#[test]
fn an_rp2350_write_the_boot_rom_refuses_names_the_boot_roms_status() {
    let bytes = rp2350_image(4096);
    let mut board = FakeRp2350::new();
    board.refuse_flash_op = Some((-4_i32).cast_unsigned());
    let (outcome, board, lines) = rp2350_write(board, &bytes, Erase::Sectors);
    let error = outcome.expect_err("the boot ROM refused every flash operation").to_string();
    assert!(error.contains("did not permit the flash operation"), "{error}");
    assert!(!error.contains("timed out"), "{error}");
    assert!(!board.log.iter().any(|line| line == "reset_and_run"), "{:?}\n{lines:?}", board.log);
}

/// **A WRITE WHOSE PARTITION TABLE THE BOOT ROM WILL NOT LOAD STOPS BEFORE ANY ERASE, AND SAYS WHY**:
/// the boot ROM's status goes to the write's lines by number, the refusal says the table could not be
/// loaded, nothing is erased or programmed, and the chip is left halted, like every write that stops.
#[test]
fn an_rp2350_write_whose_partition_table_the_boot_rom_will_not_load_stops_before_any_erase() {
    let bytes = rp2350_image(4096);
    let mut board = FakeRp2350::new();
    board.refuse_partition_table = Some((-13_i32).cast_unsigned());
    let (outcome, board, lines) = rp2350_write(board, &bytes, Erase::Sectors);
    let error = outcome.expect_err("the boot ROM refused to load its partition table").to_string();
    assert!(error.contains("could not load its partition table"), "{error}");
    assert!(lines.iter().any(|line| line.contains("load_partition_table returned status -13")), "{lines:?}");
    assert!(board.flash_ops.is_empty(), "nothing erased or programmed: {:?}", board.flash_ops);
    assert!(!board.log.iter().any(|line| line == "reset_and_run"), "{:?}\n{lines:?}", board.log);
}

/// **THE NEW SLOT IS READ BACK BEFORE THE OLD ONE IS ERASED**, over the route as over memory: the
/// second network is programmed into the other slot, read back through the XIP window, which shows
/// the new page only because the session flushes the cache after its program, and only then is the
/// first slot erased.
#[test]
fn a_second_network_is_read_back_through_the_route_before_the_first_slot_is_erased() {
    let mut board = settings_board();
    through_the_route(&mut board, |store| lamella_stored_settings::store(store, &stored_network(b"Home Net", b"hunter2hunter2")));
    let written = through_the_route(&mut board, |store| {
        lamella_stored_settings::store(store, &stored_network(b"Cafe", b"espresso-please"))
    });
    assert_eq!(written, RecordWrite::Written);
    let second = XIP_BASE + SETTINGS_AT + SETTINGS_UNIT;
    assert_eq!(
        board.flash_ops[1..],
        [(1, second, 256), (0, XIP_BASE + SETTINGS_AT, 4096)],
        "the new slot programmed, then the old one erased: {:?}",
        board.log
    );
    let shown = through_the_route(&mut board, |store| lamella_stored_settings::peek(store)).expect("a network");
    assert_eq!(shown.ssid(), b"Cafe");
}

/// **SHOWING WRITES NOTHING**: the stored network is read through the route, and the flash takes no
/// erase and no program.
#[test]
fn reading_the_stored_network_through_the_route_erases_and_programs_nothing() {
    let mut board = settings_board();
    through_the_route(&mut board, |store| lamella_stored_settings::store(store, &stored_network(b"Home Net", b"hunter2hunter2")));
    let before = board.flash_ops.len();
    let shown = through_the_route(&mut board, |store| lamella_stored_settings::peek(store));
    assert_eq!(shown.expect("a network").ssid(), b"Home Net");
    assert_eq!(board.flash_ops.len(), before, "no flash_op: {:?}", &board.flash_ops[before..]);
    assert_eq!(board.log.last().map(String::as_str), Some("reset_and_run"));
}

/// **AN ERASE OR PROGRAM THE BOOT ROM WOULD REFUSE IS REFUSED BEFORE IT IS CALLED**: an erase that
/// is not whole sectors from a sector's start, a program that does not start a page, and a span
/// past the end of the first chip select's 16 MiB (datasheet 5.4.8.9).
#[test]
fn an_erase_or_program_the_boot_rom_would_refuse_is_refused_before_the_call() {
    let mut board = settings_board();
    {
        let mut session = FlashSession::open(&mut board).expect("the session opens");
        assert!(session.erase(SETTINGS_AT + 0x100, 0x1000).is_err(), "not a sector's start");
        assert!(session.erase(SETTINGS_AT, 0x800).is_err(), "not whole sectors");
        assert!(session.erase(SETTINGS_AT, 0).is_err(), "nothing to erase");
        assert!(session.erase(0xFF_F000, 0x2000).is_err(), "past the chip select");
        assert!(session.program(SETTINGS_AT + 0x10, &[0x5A; 256]).is_err(), "not a page's start");
        assert!(session.program(0x100_0000, &[0x5A; 256]).is_err(), "past the chip select");
        assert!(session.read(0xFF_FFFF, 2).is_err(), "a read past the chip select");
        session.close().expect("closes");
    }
    assert!(board.flash_ops.is_empty(), "no flash_op was called: {:?}", board.flash_ops);
}

/// **A PROBE WIRED TO ANOTHER PART IS REFUSED WITH THAT PART UNTOUCHED**: the boot ROM's magic is
/// read before anything is reset, and an RP2040's (its version byte 1) is not an RP2350's.
#[test]
fn a_probe_wired_to_another_part_is_refused_before_anything_is_reset() {
    let mut board = settings_board();
    board.rom[0x10..0x14].copy_from_slice(&0x0001_754d_u32.to_le_bytes());
    let why = FlashSession::open(&mut board).err().expect("refused").to_string();
    assert!(why.contains("not an RP2350"), "{why}");
    assert!(!board.dhcsr.halted, "the part was not reset into a halt");
    assert!(!board.ram.contains_key(&0xe000_edfc), "DEMCR was not written");
    assert!(board.log.is_empty() && board.flash_ops.is_empty(), "{:?}", board.log);
}

/// **A SESSION LEFT WITHOUT CLOSING STILL STARTS THE BOARD AGAIN**, so a command that stops part way
/// never leaves the board halted.
#[test]
fn a_session_dropped_without_closing_starts_the_board_again() {
    let mut board = settings_board();
    drop(FlashSession::open(&mut board).expect("the session opens"));
    assert_eq!(board.log.last().map(String::as_str), Some("reset_and_run"), "{:?}", board.log);
    assert_eq!(board.ram.get(&BOOTLOCK_FLASH_OP), Some(&0), "the boot ROM's flash lock is released");
}

/// **A SESSION HOLDS CORE 1 IN RESET UNTIL IT STARTS THE BOARD AGAIN**, as a write does: closed, or
/// dropped without closing. The network it stored reads back whole, although the board runs a
/// program on core 1.
#[test]
fn a_session_holds_core_1_until_it_starts_the_board_again() {
    let mut board = settings_board();
    board.core1 = Core1::Running;
    let written = through_the_route(&mut board, |store| {
        lamella_stored_settings::store(store, &stored_network(b"Home Net", b"hunter2hunter2"))
    });
    assert_eq!(written, RecordWrite::Written);
    let let_go = first_at(&board.log, |entry| entry == "core 1 out of reset");
    let started = first_at(&board.log, |entry| entry == "reset_and_run");
    assert!(let_go < started, "{:?}", board.log);
    assert_eq!(board.core1, Core1::Waiting);

    board.core1 = Core1::Running;
    drop(FlashSession::open(&mut board).expect("the session opens"));
    assert_eq!(board.core1, Core1::Waiting, "dropped without closing: {:?}", board.log);
}

/// A session starts the board's program once, as a write does, so a program that uses core 1 gets it.
#[test]
fn a_session_starts_the_program_once() {
    let mut board = settings_board();
    board.core1 = Core1::Running;
    board.program_uses_core1 = true;
    FlashSession::open(&mut board).expect("the session opens").close().expect("the board starts again");
    started_once_with_core_1(&board);
}

/// A session that cannot hold core 1 does not open, and the board starts again.
#[test]
fn a_session_does_not_open_when_core_1_is_not_held() {
    let mut board = settings_board();
    board.core1 = Core1::Running;
    board.core1_cannot_be_held = true;
    let why = FlashSession::open(&mut board).err().expect("core 1 still runs").to_string();
    assert!(why.contains("core 1 did not go into reset"), "{why}");
    assert!(board.flash_ops.is_empty(), "{:?}", board.flash_ops);
    assert_eq!(board.log.last().map(String::as_str), Some("reset_and_run"), "{:?}", board.log);
}

/// **AN ERASE THAT DOES NOT COMPLETE STOPS THE STORE AT ITS ERROR**, which names the place, and the
/// board still starts again: clearing a stored network whose slot never finishes erasing.
#[test]
fn an_erase_that_does_not_complete_is_named_and_the_board_starts_again() {
    let mut board = settings_board();
    through_the_route(&mut board, |store| lamella_stored_settings::store(store, &stored_network(b"Home Net", b"hunter2hunter2")));
    board.erase_hangs_at = Some(XIP_BASE + SETTINGS_AT);
    let mut flash = SettingsFlash::Rp2350(FlashSession::open(&mut board).expect("the session opens"));
    let mut store = RegionStore::open(&mut flash, SETTINGS_AT, SETTINGS_UNIT).expect("both slots read");
    assert!(!lamella_stored_settings::clear(&mut store), "the clear did not complete");
    let error = store.error().expect("the flash's error is kept").to_owned();
    assert!(error.contains("erasing 4096 bytes of the flash at 0x3fe000"), "{error}");
    drop(store);
    flash.close().expect("the board starts again");
    assert_eq!(board.log.last().map(String::as_str), Some("reset_and_run"), "{:?}", board.log);
}

/// An RP2040 as its bootrom flash API shows itself to a probe: the function table its part routine
/// reads and checks, `_flash_range_erase` and `flash_range_program` working on a byte array by
/// offset from the start of the flash device, and the execute-in-place window the routine reads the
/// image back through.
///
/// **THE BOOTROM's NUMBERS ARE WRITTEN OUT HERE**, from RP2040 datasheet 2.8.3, as on the RP2350's
/// fake: the magic `'M','u',0x01` at 0x10, the function table's address at 0x14, and the table's
/// (code, address) entries, among them `_debug_trampoline` and its end, which points at a `BKPT #0`.
struct FakeRp2040 {
    log: Vec<String>,
    /// The flash device, from its start.
    flash: Vec<u8>,
    /// Every word written outside the flash: the staged image, the debug and power registers.
    ram: std::collections::HashMap<u32, u32>,
    /// The ROM from address 0.
    rom: Vec<u8>,
    /// The halt polls one 64 KiB block erase costs the probe waiting on it, or 0 for an erase that
    /// returns at once.
    erase_polls_per_block: u32,
    dhcsr: Dhcsr,
}

/// Where the fake's function table starts, and its entries: the six functions the routine calls, at
/// odd addresses because the table holds Thumb function pointers, and the trampoline pair it checks.
const RP2040_TABLE: usize = 0x3000;
const RP2040_FUNCTIONS: [([u8; 2], u16); 8] = [
    (*b"IF", 0x2001),
    (*b"EX", 0x2003),
    (*b"RE", 0x2005),
    (*b"RP", 0x2007),
    (*b"FC", 0x2009),
    (*b"CX", 0x200b),
    (*b"DT", 0x01a9),
    (*b"DE", 0x01af),
];

impl FakeRp2040 {
    /// A board whose flash holds `bytes` bytes, all of them erased.
    fn with_flash(bytes: usize) -> Self {
        let mut rom = vec![0u8; 0x4000];
        rom[0x10..0x14].copy_from_slice(&0x0001_754d_u32.to_le_bytes());
        rom[0x14..0x16].copy_from_slice(&(RP2040_TABLE as u16).to_le_bytes());
        for (index, (code, address)) in RP2040_FUNCTIONS.iter().enumerate() {
            let at = RP2040_TABLE + index * 4;
            rom[at..at + 2].copy_from_slice(code);
            rom[at + 2..at + 4].copy_from_slice(&address.to_le_bytes());
        }
        rom[0x01ae..0x01b0].copy_from_slice(&0xbe00_u16.to_le_bytes());
        FakeRp2040 {
            dhcsr: Dhcsr::default(),
            log: Vec::new(),
            flash: vec![0xFF; bytes],
            ram: std::collections::HashMap::new(),
            rom,
            erase_polls_per_block: 0,
        }
    }

    /// The table's address for the function with `code`.
    fn function(code: &[u8; 2]) -> u32 {
        RP2040_FUNCTIONS
            .iter()
            .find(|(named, _)| named == code)
            .map(|(_, address)| u32::from(*address))
            .expect("a function the fake's table holds")
    }
}

impl TargetAccess for FakeRp2040 {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x0bc1_2477)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        let (bytes, at) = match address.checked_sub(lamella_cmsis_dap_rp2040::XIP_BASE) {
            Some(offset) if (offset as usize) < self.flash.len() => (&self.flash, offset as usize),
            _ if (address as usize) < self.rom.len() => (&self.rom, address as usize),
            _ => return Ok(self.ram.get(&address).copied().unwrap_or(0)),
        };
        Ok(u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]))
    }
    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        if address == DHCSR {
            self.dhcsr.write(value);
            if !self.dhcsr.debugen {
                self.log.push("halting_debug_off".into());
            }
            return Ok(());
        }
        if address == 0xe000_ed0c {
            self.dhcsr.halted = true;
        }
        self.ram.insert(address, value);
        Ok(())
    }
    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + (index * 4) as u32)?;
        }
        Ok(())
    }
    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + (index * 4) as u32, *word)?;
        }
        Ok(())
    }
    /// The hand-back that ends a write reads the halt state, so the fake reports it.
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.dhcsr.halted)
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.reset_and_run();
        self.log.push("reset_and_run".to_owned());
        Ok(())
    }
    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        assert!(addresses.is_empty(), "a flash arms no breakpoint: {addresses:?}");
        Ok(())
    }
    fn call_target(
        &mut self,
        address: u32,
        args: &[u32],
        frame: &lamella_probe_core::CallFrame,
    ) -> Result<u32, ProbeError> {
        if address == FakeRp2040::function(b"RE") {
            let (offset, count) = (args[0] as usize, args[1] as usize);
            let blocks = count.div_ceil(64 * 1024);
            let afforded =
                frame.poll_tries.checked_div(self.erase_polls_per_block).map_or(blocks, |n| n as usize);
            let erased = (afforded * 64 * 1024).min(count);
            self.flash[offset..offset + erased].fill(0xFF);
            if erased < count {
                self.log.push(format!("erase {count} given up after {erased}"));
                return Err(ProbeError::Timeout("call_target: the callee did not return"));
            }
            self.log.push(format!("erase {count}"));
        } else if address == FakeRp2040::function(b"RP") {
            let (offset, from, count) = (args[0] as usize, args[1], args[2] as usize);
            for index in 0..count / 4 {
                let word = self.ram.get(&(from + (index * 4) as u32)).copied().unwrap_or(0);
                self.flash[offset + index * 4..offset + index * 4 + 4]
                    .copy_from_slice(&word.to_le_bytes());
            }
            self.log.push(format!("program {count}"));
        } else if ![b"IF", b"EX", b"FC", b"CX"].iter().any(|code| address == FakeRp2040::function(code))
        {
            return Err(ProbeError::Device("a call to an address this fake does not model"));
        }
        Ok(0)
    }

    fn read_byte(&mut self, _address: u32) -> Result<u8, ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn write_byte(&mut self, _address: u32, _value: u8) -> Result<(), ProbeError> {
        unreachable!("byte access is not part of the flashing path")
    }
    fn read_halfword(&mut self, _address: u32) -> Result<u16, ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn write_halfword(&mut self, _address: u32, _value: u16) -> Result<(), ProbeError> {
        unreachable!("halfword access is not part of the flashing path")
    }
    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dhcsr.halt();
        unreachable!("the routine halts by its reset catch, not by this seam")
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        unreachable!("a flashing backend leaves the part through reset_and_run, not resume")
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        unreachable!("run control is not the flashing path")
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        unreachable!("the routine resets by SYSRESETREQ, not by this seam")
    }
    fn set_reset(&mut self, _assert: bool) -> Result<u8, ProbeError> {
        unreachable!("a flashing backend does not drive the reset line directly")
    }
    fn read_core_reg(&mut self, _selector: u8) -> Result<u32, ProbeError> {
        unreachable!("core registers are the call seam's business, and it is modelled whole")
    }
    fn write_core_reg(&mut self, _selector: u8, _value: u32) -> Result<(), ProbeError> {
        unreachable!("core registers are the call seam's business, and it is modelled whole")
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("the routine catches the reset through DEMCR, written as memory")
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        unreachable!("the routine catches the reset through DEMCR, written as memory")
    }
    fn set_breakpoint(&mut self, _address: u32) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        unreachable!("breakpoints are not the flashing path")
    }
}

/// **AN RP2040's EIGHT-MEGABYTE IMAGE IS ERASED IN CALLS ITS POLL BUDGET COVERS, EVEN AT THE SLOWEST
/// BLOCK ERASE ITS FLASH IS SPECIFIED FOR.** The bootrom erases 64 KiB blocks here, faster than the
/// RP2350's sectors, but each block may take up to two seconds; so this route too erases in calls of
/// one block each, and the whole flash of the catalog's largest RP2040 board is written and read back.
#[test]
fn an_rp2040s_eight_megabyte_image_is_erased_in_calls_its_poll_budget_covers() {
    let bytes = rp2350_image(8 * 1024 * 1024 - 1000);
    let mut board = FakeRp2040::with_flash(8 * 1024 * 1024);
    board.erase_polls_per_block = 5_000;
    let mut backend = Rp2040Probe::new(board, 0x0bc1_2477, "an RP2040");
    let written = flash(
        &mut backend,
        &Image {
            bytes: &bytes,
            base: lamella_cmsis_dap_rp2040::XIP_BASE,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    );

    let erases: Vec<&str> = backend
        .target
        .log
        .iter()
        .map(String::as_str)
        .filter(|step| step.starts_with("erase"))
        .collect();
    let report = written.unwrap_or_else(|why| panic!("{why}, after {erases:?}"));
    assert_eq!(report.verification, Verification::ReadBack);
    assert!(backend.target.flash[..bytes.len()] == bytes[..], "the image, whole");
    assert_eq!(erases.len(), 128, "{erases:?}");
    assert!(erases.iter().all(|step| *step == "erase 65536"), "{erases:?}");
}

/// **THE RP2040 ROUTE HANDS THE CONTRACT ITS ROUTINE's READ, NOT A SECOND ONE**: what `program` kept
/// is what `read_back` gives, cut to the image, with nothing read from the part; driven without its
/// `program`, it reads the part itself, once. Its part routine is the RP2350's in shape but not in
/// its bootrom, so this drives the backend's half alone.
#[test]
fn the_rp2040_route_gives_its_routines_read_rather_than_reading_again() {
    let bytes = rp2350_image(10);
    let image = Image {
        bytes: &bytes,
        base: lamella_cmsis_dap_rp2040::XIP_BASE,
    };
    let mut backend = Rp2040Probe::new(FakeRp2350::new(), 0x0bc1_2477, "an RP2040");
    backend.read = Some(vec![0x0302_0100, 0x0706_0504, 0x0b0a_0908, 0xffff_ffff]);
    let read = backend.read_back(&image).expect("a probe route reads back").expect("the kept read");
    assert_eq!(read, vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9], "cut to the image");
    assert!(backend.target.xip_reads.is_empty(), "nothing was read from the part");

    let read = backend.read_back(&image).expect("a probe route reads back").expect("a read");
    assert_eq!(read.len(), bytes.len());
    assert_eq!(backend.target.xip_reads, vec![3], "with nothing kept, one read of the part");
}

/// **THE ST ROUTE SAYS ITS THREE STEPS, AND READS THE IMAGE BACK ONCE**: the erase, the program and
/// the read-back, each as it starts, so a write of half a minute on a board is not a silent one; and
/// its part's controller programs without reading anything back, so the route's own read-back is the
/// one verify.
#[test]
fn the_st_route_says_its_three_steps_and_reads_the_image_back_once() {
    let bytes = f7_pattern(32 * 1024 + 1);
    let align = crate::StFamily::F7.plan().program_align as usize;
    let lines = std::cell::RefCell::new(Vec::<String>::new());
    let mut backend = StProbe::new(FakeF7::f769(), crate::StFamily::F7.plan())
        .saying(|line: &str| lines.borrow_mut().push(line.to_owned()));
    let report = flash(
        &mut backend,
        &Image {
            bytes: &bytes,
            base: STM32F7_FLASH_BASE,
        },
        VerifyPolicy::ReadBack,
        &Allow::Any,
    )
    .expect("the F7 sequence");

    assert_eq!(report.verification, Verification::ReadBack);
    assert_eq!(
        *lines.borrow(),
        [
            "  erasing 65536 bytes from 0x08000000...".to_owned(),
            format!("  programming {} bytes from 0x08000000...", bytes.len().div_ceil(align) * align),
            "  verifying (full read-back over SWD)...".to_owned(),
        ]
    );
    let reads = &backend.target.array_reads;
    assert_eq!(*reads, vec![bytes.len().div_ceil(4)], "{:?}", backend.target.log);
}

/// **EVERY PROBE ROUTE HANDS THE PART BACK AFTER ITS WRITE**: the core running the new image, with
/// halting debug off. The reset that starts the image leaves `DHCSR.C_DEBUGEN` set, and with it set
/// a `BKPT` the program meets later -- a semihosting call among them -- halts the core and waits
/// for a debugger that is not there.
#[test]
fn every_probe_route_hands_the_part_back_running_with_halting_debug_off() {
    let check = |route: &str, dhcsr: &Dhcsr| {
        assert!(
            dhcsr.handed_back(),
            "{route}: C_DEBUGEN {} and S_HALT {} after the write",
            dhcsr.debugen,
            dhcsr.halted
        );
    };
    fn write(backend: &mut impl FlashBackend, bytes: &[u8], base: u32) -> Result<(), String> {
        flash(
            backend,
            &Image { bytes, base },
            VerifyPolicy::ReadBack,
            &Allow::Any,
        )
        .map(|_| ())
        .map_err(|why| why.to_string())
    }

    let mut microbit = MicrobitDaplink::new(FakeTarget::new(NRF51), NRF51, "the part family");
    write(&mut microbit, &PROGRAM, 0).expect("the micro:bit");
    check("the micro:bit", &microbit.target.dhcsr);

    let mut l0 = StProbe::new(FakeL0::new(), crate::StFamily::L0.plan());
    write(&mut l0, &L0_PROGRAM, L0_FLASH).expect("the STM32L0");
    check("the STM32L0", &l0.target.dhcsr);

    let c0_bytes: Vec<u8> = (0..20u8).map(|i| i.wrapping_mul(7)).collect();
    let mut c0 = StProbe::new(FakeC0::new(), crate::StFamily::C0.plan());
    write(&mut c0, &c0_bytes, C0_FLASH).expect("the STM32C0");
    check("the STM32C0", &c0.target.dhcsr);

    let mut f7 = StProbe::new(FakeF7::f769(), crate::StFamily::F7.plan());
    f7_flash(&mut f7, &f7_pattern(32 * 1024 + 1)).expect("the STM32F769");
    check("the STM32F769", &f7.target.dhcsr);

    let mut sam4l = SamProbe::new(
        FakeSam4l::new(),
        crate::SamFamily::Sam4l,
        SAM_TEST_MECHANISM,
    );
    write(&mut sam4l, &sam4l_image(), 0).expect("the SAM4L");
    check("the SAM4L", &sam4l.target.dhcsr);

    let mut sam3x = sam3x_backend();
    write(&mut sam3x, &vec![0x5au8; SAM3X_PAGE * 2], SAM3X_FLASH0_BASE).expect("the SAM3X");
    check("the SAM3X", &sam3x.target.dhcsr);

    let mut sam4s = sam4s_dual_backend(L4S_PLANE);
    write(&mut sam4s, &vec![0x5au8; SAM4S_PAGE * 2], SAM4S_FLASH0_BASE).expect("the SAM4S");
    check("the SAM4S", &sam4s.target.dhcsr);

    let placement = zero_placement(BootloaderChoice::Keep);
    let part = FakeSamd21::zero(Some(D21_BOOTLOADER_TABLE), 7);
    let mut samd21 = samd21_backend(part, &placement);
    write(&mut samd21, &d21_image(1000), placement.base()).expect("the SAM D21");
    check("the SAM D21", &samd21.target.dhcsr);

    let rp_bytes = rp2350_image(1000);
    let mut rp2350 = Rp2350Probe::new(FakeRp2350::new(), 0x4c01_3477, "an RP2350");
    write(&mut rp2350, &rp_bytes, lamella_cmsis_dap_rp2350::XIP_BASE).expect("the RP2350");
    check("the RP2350", &rp2350.target.dhcsr);

    let board = FakeRp2040::with_flash(1024 * 1024);
    let mut rp2040 = Rp2040Probe::new(board, 0x0bc1_2477, "an RP2040");
    write(&mut rp2040, &rp_bytes, lamella_cmsis_dap_rp2040::XIP_BASE).expect("the RP2040");
    check("the RP2040", &rp2040.target.dhcsr);
}

/// **A DRIVE `--volume` NAMES MUST BE A UF2 BOOTLOADER's**, by the `INFO_UF2.TXT` a bootloader puts
/// on its drive, the file [`crate::bootsel::waiting`] finds one by. A folder that is not one, and a
/// drive that is not mounted, are refused by the name given, saying that nothing was written: a
/// folder would take the file, and the write would be reported as a board running the program. A
/// drive that is one is the one settled.
#[test]
fn a_named_volume_that_is_no_bootloaders_drive_is_refused_by_its_name() {
    let folder = std::env::temp_dir().join(format!("lamella-named-volume-{}", std::process::id()));
    let not_a_drive = folder.join("not-a-drive");
    let a_drive = folder.join("a-drive");
    std::fs::create_dir_all(&not_a_drive).expect("a scratch folder");
    std::fs::create_dir_all(&a_drive).expect("a scratch folder");
    std::fs::write(a_drive.join("INFO_UF2.TXT"), "UF2 Bootloader v1.0\nModel: Raspberry Pi RP2350\n")
        .expect("the file a bootloader puts there");
    for refused in [not_a_drive.clone(), folder.join("not-mounted")] {
        let named = refused.to_str().expect("a scratch path in UTF-8");
        let mut volume = Uf2Volume::new(Some(named), crate::RP2_XIP_BASE, crate::RP2350_UF2_FAMILY);
        let Err(FlashError::Refused(why)) = volume.identify() else {
            panic!("{named} is no bootloader's drive, and was settled");
        };
        assert!(why.starts_with(&format!("{named} is not a board's bootloader drive")), "{why}");
        assert!(why.ends_with("Nothing was written."), "{why}");
    }
    let named = a_drive.to_str().expect("a scratch path in UTF-8");
    Uf2Volume::new(Some(named), crate::RP2_XIP_BASE, crate::RP2350_UF2_FAMILY)
        .identify()
        .expect("a bootloader's drive is settled");
    let _ = std::fs::remove_dir_all(&folder);
}
