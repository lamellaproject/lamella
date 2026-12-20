//! The TAP driver and the chain measurements, run against the clock-by-clock model in [`crate::sim`].

use crate::chain::{ChainEntry, check_ir_lengths, measure_ir_length, read_idcodes};
use crate::sim::{IdcodeDevice, SimChain, SimDevice};
use crate::{Bits, ChainPosition, Idcode, JtagError, Tap, TapState};
use std::cell::RefCell;
use std::rc::Rc;

/// A TAP with an IDCODE and one 7-bit read/write register, selected by instruction `0x10`.
struct ScratchDevice {
    ir_len: usize,
    idcode: u32,
    value: Rc<RefCell<u64>>,
}

const SCRATCH: u64 = 0x10;

impl SimDevice for ScratchDevice {
    fn ir_len(&self) -> usize {
        self.ir_len
    }

    fn reset_instruction(&self) -> u64 {
        1
    }

    fn capture_dr(&mut self, instruction: u64) -> Bits {
        match instruction {
            1 => Bits::from_value(u64::from(self.idcode), 32),
            SCRATCH => Bits::from_value(*self.value.borrow(), 7),
            _ => Bits::from_value(0, 1),
        }
    }

    fn update_dr(&mut self, instruction: u64, value: &Bits) {
        if instruction == SCRATCH {
            *self.value.borrow_mut() = value.value(0, 7);
        }
    }
}

fn scratch(ir_len: usize, idcode: u32) -> (ScratchDevice, Rc<RefCell<u64>>) {
    let value = Rc::new(RefCell::new(0));
    (ScratchDevice { ir_len, idcode, value: value.clone() }, value)
}

#[test]
fn a_reset_tap_shifts_out_its_idcode() {
    let (device, _) = scratch(5, 0x1000_563F);
    let mut tap = Tap::new(SimChain::single(device));
    tap.reset();
    let id = tap.scan_dr(&Bits::repeat(false, 32), true).unwrap().unwrap();
    let captured = tap.execute().unwrap();
    assert_eq!(captured[id.index()].value(0, 32), 0x1000_563F);
    assert_eq!(tap.state(), Some(TapState::RunTestIdle));
    assert_eq!(tap.adapter_mut().state(), TapState::RunTestIdle);
}

#[test]
fn an_instruction_scan_captures_the_low_bit_set_and_selects_the_register() {
    let (device, value) = scratch(5, 0x1000_563F);
    let mut tap = Tap::new(SimChain::single(device));
    tap.reset();
    let ir = tap.scan_ir(&Bits::from_value(SCRATCH, 5), true).unwrap().unwrap();
    tap.scan_dr(&Bits::from_value(0x55, 7), false).unwrap();
    let back = tap.scan_dr(&Bits::from_value(0x2A, 7), true).unwrap().unwrap();
    let captured = tap.execute().unwrap();
    assert_eq!(captured[ir.index()].value(0, 5), 0b00001);
    assert_eq!(captured[back.index()].value(0, 7), 0x55);
    assert_eq!(*value.borrow(), 0x2A);
    assert_eq!(tap.adapter_mut().instructions(), [SCRATCH]);
}

#[test]
fn a_scan_before_any_reset_is_refused() {
    let (device, _) = scratch(5, 0x1000_563F);
    let mut tap = Tap::new(SimChain::single(device));
    assert_eq!(tap.scan_dr(&Bits::repeat(false, 32), true), Err(JtagError::StateUnknown));
    assert_eq!(tap.idle(4), Err(JtagError::StateUnknown));
}

#[test]
fn an_empty_scan_still_updates_and_returns_to_idle() {
    let (device, _) = scratch(5, 0x1000_563F);
    let mut tap = Tap::new(SimChain::single(device));
    tap.reset();
    assert_eq!(tap.scan_dr(&Bits::new(), true), Ok(None));
    tap.idle(3).unwrap();
    assert!(tap.execute().unwrap().is_empty());
    assert_eq!(tap.adapter_mut().state(), TapState::RunTestIdle);
}

/// Three TAPs, listed from the TDI end: a scratch TAP, a TAP with no IDCODE, and an IDCODE-only TAP.
fn three_tap_chain() -> (SimChain, Rc<RefCell<u64>>) {
    let (first, value) = scratch(5, 0x1000_563F);
    let middle = IdcodeDevice { ir_len: 4, idcode_instruction: 0b1110, idcode: None };
    let last = IdcodeDevice { ir_len: 8, idcode_instruction: 0xFE, idcode: Some(0x4BA0_0477) };
    (SimChain::new(vec![Box::new(first), Box::new(middle), Box::new(last)]), value)
}

#[test]
fn the_chain_reads_nearest_tdo_first_with_bypass_taps_as_single_zeros() {
    let (chain, _) = three_tap_chain();
    let mut tap = Tap::new(chain);
    let entries = read_idcodes(&mut tap).unwrap();
    assert_eq!(
        entries,
        [
            ChainEntry::Idcode(Idcode(0x4BA0_0477)),
            ChainEntry::Bypass,
            ChainEntry::Idcode(Idcode(0x1000_563F)),
        ]
    );
}

#[test]
fn the_total_instruction_length_is_measured_and_every_tap_left_in_reset() {
    let (chain, _) = three_tap_chain();
    let mut tap = Tap::new(chain);
    assert_eq!(measure_ir_length(&mut tap).unwrap(), 5 + 4 + 8);
    assert_eq!(tap.adapter_mut().instructions(), [1, 0b1111, 0xFE]);
}

#[test]
fn a_tap_deep_in_the_chain_is_reached_past_the_others() {
    let (chain, value) = three_tap_chain();
    let position = ChainPosition { ir_tdo_side: 4 + 8, ir_tdi_side: 0, dr_tdo_side: 2, dr_tdi_side: 0 };
    let mut tap = Tap::with_position(chain, position);
    tap.reset();
    tap.scan_ir(&Bits::from_value(SCRATCH, 5), false).unwrap();
    tap.scan_dr(&Bits::from_value(0x31, 7), false).unwrap();
    let back = tap.scan_dr(&Bits::from_value(0x0F, 7), true).unwrap().unwrap();
    let captured = tap.execute().unwrap();
    assert_eq!(captured[back.index()].value(0, 7), 0x31);
    assert_eq!(*value.borrow(), 0x0F);
    assert_eq!(tap.adapter_mut().instructions(), [SCRATCH, 0b1111, 0xFF]);
}

#[test]
fn a_tap_s_position_comes_from_the_chain_s_instruction_lengths_nearest_tdo_first() {
    let lengths = [8, 4, 5];
    assert_eq!(
        ChainPosition::in_chain(0, &lengths),
        Some(ChainPosition { ir_tdo_side: 0, ir_tdi_side: 4 + 5, dr_tdo_side: 0, dr_tdi_side: 2 })
    );
    assert_eq!(
        ChainPosition::in_chain(1, &lengths),
        Some(ChainPosition { ir_tdo_side: 8, ir_tdi_side: 5, dr_tdo_side: 1, dr_tdi_side: 1 })
    );
    assert_eq!(
        ChainPosition::in_chain(2, &lengths),
        Some(ChainPosition { ir_tdo_side: 8 + 4, ir_tdi_side: 0, dr_tdo_side: 2, dr_tdi_side: 0 })
    );
    assert_eq!(ChainPosition::in_chain(3, &lengths), None);
    assert_eq!(ChainPosition::in_chain(0, &[5]), Some(ChainPosition::default()));

    let (chain, value) = three_tap_chain();
    let mut tap = Tap::with_position(chain, ChainPosition::in_chain(2, &lengths).unwrap());
    tap.reset();
    tap.scan_ir(&Bits::from_value(SCRATCH, 5), false).unwrap();
    tap.scan_dr(&Bits::from_value(0x2A, 7), false).unwrap();
    let back = tap.scan_dr(&Bits::from_value(0x55, 7), true).unwrap().unwrap();
    let captured = tap.execute().unwrap();
    assert_eq!(captured[back.index()].value(0, 7), 0x2A);
    assert_eq!(*value.borrow(), 0x55);
}

#[test]
fn each_tap_s_instruction_length_is_checked_against_what_the_chain_captures() {
    let (chain, _) = three_tap_chain();
    let mut tap = Tap::new(chain);
    assert_eq!(check_ir_lengths(&mut tap, &[8, 4, 5]), Ok(()));
    assert_eq!(tap.adapter_mut().instructions(), [1, 0b1111, 0xFE]);
    for split in [[4, 8, 5], [9, 3, 5], [8, 5, 4], [8, 3, 6]] {
        let refused = check_ir_lengths(&mut tap, &split);
        assert!(matches!(refused, Err(JtagError::Chain(_))), "{split:?} gave {refused:?}");
    }
    for split in [&[8, 4, 4][..], &[8, 4, 6], &[8, 0, 4, 5], &[8, 0, 9], &[12, 5], &[]] {
        let refused = check_ir_lengths(&mut tap, split);
        assert!(matches!(refused, Err(JtagError::Chain(_))), "{split:?} gave {refused:?}");
    }
    assert_eq!(tap.adapter_mut().instructions(), [1, 0b1111, 0xFE]);
}

/// A TAP whose instruction register captures more than the `01` every TAP captures in its two least
/// significant bits: `0b01101`.
struct WideCapture;

impl SimDevice for WideCapture {
    fn ir_len(&self) -> usize {
        5
    }

    fn reset_instruction(&self) -> u64 {
        1
    }

    fn ir_capture(&self) -> u64 {
        0b01101
    }

    fn capture_dr(&mut self, instruction: u64) -> Bits {
        if instruction == 1 { Bits::from_value(0x2000_0C25, 32) } else { Bits::from_value(0, 1) }
    }

    fn update_dr(&mut self, _instruction: u64, _value: &Bits) {}
}

#[test]
fn a_tap_boundary_must_fall_where_a_capture_s_two_low_bits_read_01() {
    let plain = IdcodeDevice { ir_len: 5, idcode_instruction: 1, idcode: Some(0x0000_3C25) };
    let mut tap = Tap::new(SimChain::new(vec![Box::new(plain), Box::new(WideCapture)]));
    assert_eq!(check_ir_lengths(&mut tap, &[5, 5]), Ok(()));
    let refused = check_ir_lengths(&mut tap, &[2, 8]);
    assert!(matches!(refused, Err(JtagError::Chain(_))), "[2, 8] gave {refused:?}");
}

/// An adapter whose TDO never moves: every captured bit reads `level`.
struct StuckTdo {
    level: bool,
    captures: usize,
}

impl crate::JtagAdapter for StuckTdo {
    fn clock(&mut self, _tms: bool, _tdi: bool, capture: bool, count: u32) {
        if capture {
            self.captures += count as usize;
        }
    }

    fn execute(&mut self, tdo: &mut Bits) -> Result<(), JtagError> {
        for _ in 0..std::mem::take(&mut self.captures) {
            tdo.push(self.level);
        }
        Ok(())
    }
}

#[test]
fn a_tdo_stuck_high_reads_as_no_tap_answering() {
    let mut tap = Tap::new(StuckTdo { level: true, captures: 0 });
    let read = read_idcodes(&mut tap);
    assert!(matches!(&read, Err(JtagError::Chain(why)) if why.contains("stuck high")), "{read:?}");
    let measured = measure_ir_length(&mut tap);
    assert!(matches!(&measured, Err(JtagError::Chain(why)) if why.contains("stuck high")), "{measured:?}");
}

#[test]
fn a_tdo_stuck_low_reads_as_no_end_of_the_chain() {
    let mut tap = Tap::new(StuckTdo { level: false, captures: 0 });
    let read = read_idcodes(&mut tap);
    assert!(matches!(&read, Err(JtagError::Chain(why)) if why.contains("no end")), "{read:?}");
    let measured = measure_ir_length(&mut tap);
    assert!(matches!(&measured, Err(JtagError::Chain(why)) if why.contains("stuck low")), "{measured:?}");
}

#[test]
fn an_adapter_returning_the_wrong_number_of_bits_is_caught() {
    /// Captures one bit fewer than asked.
    struct Short(usize);
    impl crate::JtagAdapter for Short {
        fn clock(&mut self, _tms: bool, _tdi: bool, capture: bool, count: u32) {
            if capture {
                self.0 += count as usize;
            }
        }
        fn execute(&mut self, tdo: &mut Bits) -> Result<(), JtagError> {
            for _ in 1..std::mem::take(&mut self.0) {
                tdo.push(false);
            }
            Ok(())
        }
    }
    let mut tap = Tap::new(Short(0));
    tap.reset();
    tap.scan_dr(&Bits::repeat(false, 32), true).unwrap();
    assert_eq!(tap.execute(), Err(JtagError::CaptureLength { expected: 32, got: 31 }));
    assert_eq!(tap.state(), None, "a failed batch leaves the state unknown");
}
