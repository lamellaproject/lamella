//! A clock-by-clock model of a scan chain, for testing code that drives a TAP without hardware.
//!
//! Each modelled TAP follows the controller of IHI 0031G (ADIv5.2), B3.2.3: on a rising edge of TCK in
//! Capture-IR or Capture-DR the shift section loads, in Shift-IR or Shift-DR it shifts one bit, least
//! significant bit out on TDO and TDI in at the most significant end, and the Update states transfer
//! what was shifted. The value of TDO a clock samples is the one present before that clock's edge.

use crate::{Bits, JtagAdapter, JtagError, TapState};
use std::collections::VecDeque;

/// The behaviour of one modelled TAP's registers, beneath the shared controller.
pub trait SimDevice {
    /// The length of the instruction register.
    fn ir_len(&self) -> usize;

    /// The instruction the register holds after Test-Logic-Reset.
    fn reset_instruction(&self) -> u64;

    /// What the instruction register's shift section loads at Capture-IR: `0b...01` unless the device
    /// says otherwise, as IHI 0031G B3.3 gives it. Only the two least significant bits, `01`, are
    /// fixed for every TAP, so a device may load other bits above them.
    fn ir_capture(&self) -> u64 {
        1
    }

    /// At Capture-DR, with `instruction` current: the value the selected data register loads, its
    /// length the register's length.
    fn capture_dr(&mut self, instruction: u64) -> Bits;

    /// At Update-DR, with `instruction` current: the value shifted into the selected data register.
    fn update_dr(&mut self, instruction: u64, value: &Bits);

    /// One TCK cycle spent in Run-Test/Idle.
    fn idle(&mut self) {}
}

/// A TAP with an IDCODE register and nothing else: every other instruction selects BYPASS.
#[derive(Clone, Debug)]
pub struct IdcodeDevice {
    /// The length of the instruction register.
    pub ir_len: usize,
    /// The instruction that selects IDCODE.
    pub idcode_instruction: u64,
    /// The IDCODE value, or `None` for a TAP whose reset instruction selects BYPASS.
    pub idcode: Option<u32>,
}

impl SimDevice for IdcodeDevice {
    fn ir_len(&self) -> usize {
        self.ir_len
    }

    fn reset_instruction(&self) -> u64 {
        match self.idcode {
            Some(_) => self.idcode_instruction,
            None => (1 << self.ir_len) - 1,
        }
    }

    fn capture_dr(&mut self, instruction: u64) -> Bits {
        match self.idcode {
            Some(value) if instruction == self.idcode_instruction => Bits::from_value(u64::from(value), 32),
            _ => Bits::from_value(0, 1),
        }
    }

    fn update_dr(&mut self, _instruction: u64, _value: &Bits) {}
}

/// One modelled TAP: its registers' behaviour and its shift sections.
struct Node {
    device: Box<dyn SimDevice>,
    instruction: u64,
    ir_shift: VecDeque<bool>,
    dr_shift: VecDeque<bool>,
}

/// A modelled scan chain, driven as a [`JtagAdapter`]. It powers up in Test-Logic-Reset.
pub struct SimChain {
    /// The TAPs from the TDI end to the TDO end.
    nodes: Vec<Node>,
    state: TapState,
    queue: Vec<(bool, bool, bool, u32)>,
    /// Every TCK cycle run, for a test that counts them.
    pub clocks: u64,
}

impl SimChain {
    /// A chain of `devices`, listed from the TDI end to the TDO end.
    pub fn new(devices: Vec<Box<dyn SimDevice>>) -> Self {
        let nodes = devices
            .into_iter()
            .map(|device| Node {
                instruction: device.reset_instruction(),
                device,
                ir_shift: VecDeque::new(),
                dr_shift: VecDeque::new(),
            })
            .collect();
        Self { nodes, state: TapState::TestLogicReset, queue: Vec::new(), clocks: 0 }
    }

    /// A chain of one TAP.
    pub fn single(device: impl SimDevice + 'static) -> Self {
        Self::new(vec![Box::new(device)])
    }

    /// The controller's current state.
    pub const fn state(&self) -> TapState {
        self.state
    }

    /// The instruction each TAP holds, from the TDI end.
    pub fn instructions(&self) -> Vec<u64> {
        self.nodes.iter().map(|node| node.instruction).collect()
    }

    /// One rising edge of TCK, then the falling edge's Update; returns the TDO value sampled.
    fn tick(&mut self, tms: bool, tdi: bool) -> bool {
        self.clocks += 1;
        let state = self.state;
        let mut carry = tdi;
        let mut tdo = false;
        for node in &mut self.nodes {
            match state {
                TapState::CaptureIr => {
                    let capture = node.device.ir_capture();
                    node.ir_shift = (0..node.device.ir_len()).map(|bit| (capture >> bit) & 1 == 1).collect();
                }
                TapState::CaptureDr => {
                    node.dr_shift = node.device.capture_dr(node.instruction).iter().collect();
                }
                TapState::ShiftIr => {
                    let out = node.ir_shift.pop_front().unwrap_or(carry);
                    node.ir_shift.push_back(carry);
                    carry = out;
                }
                TapState::ShiftDr => {
                    let out = node.dr_shift.pop_front().unwrap_or(carry);
                    node.dr_shift.push_back(carry);
                    carry = out;
                }
                TapState::RunTestIdle => node.device.idle(),
                _ => {}
            }
            tdo = carry;
        }
        if !matches!(state, TapState::ShiftIr | TapState::ShiftDr) {
            tdo = false;
        }
        self.state = state.next(tms);
        match self.state {
            TapState::TestLogicReset => {
                for node in &mut self.nodes {
                    node.instruction = node.device.reset_instruction();
                }
            }
            TapState::UpdateIr => {
                for node in &mut self.nodes {
                    let bits: Bits = node.ir_shift.iter().copied().collect();
                    node.instruction = bits.value(0, bits.len().min(64));
                }
            }
            TapState::UpdateDr => {
                for node in &mut self.nodes {
                    let bits: Bits = node.dr_shift.iter().copied().collect();
                    node.device.update_dr(node.instruction, &bits);
                }
            }
            _ => {}
        }
        tdo
    }
}

impl JtagAdapter for SimChain {
    fn clock(&mut self, tms: bool, tdi: bool, capture: bool, count: u32) {
        self.queue.push((tms, tdi, capture, count));
    }

    fn execute(&mut self, tdo: &mut Bits) -> Result<(), JtagError> {
        for (tms, tdi, capture, count) in std::mem::take(&mut self.queue) {
            for _ in 0..count {
                let out = self.tick(tms, tdi);
                if capture {
                    tdo.push(out);
                }
            }
        }
        Ok(())
    }
}
