//! The adapter end to end, against a model of the JTAG command processor and response capture unit
//! (sections 32.3.3 to 32.3.5) driving a modelled scan chain.

use crate::control::{CAPABILITIES_DESCRIPTOR, VEND_JTAG_GETTDO, VEND_JTAG_SETDIV};
use crate::{EspUsbJtag, Link, LinkError};
use lamella_jtag::chain::{ChainEntry, measure_ir_length, read_idcodes};
use lamella_jtag::sim::{IdcodeDevice, SimChain, SimDevice};
use lamella_jtag::{Bits, Idcode, JtagAdapter, Tap};
use std::collections::VecDeque;

/// The command processor, as the manual describes it, over a modelled chain.
struct ProcessorModel {
    chain: SimChain,
    /// The last command that was not a `CMD_REP`.
    last: Option<u8>,
    /// How many `CMD_REP`s came directly before the next one.
    repeats: u32,
    /// Captured bits not yet sent.
    captured: Bits,
    /// Packets ready for the host, oldest first.
    packets: VecDeque<Vec<u8>>,
    srst: bool,
    divider: Option<u16>,
    /// Every OUT transfer's length, for a test that checks how the stream was split.
    writes: Vec<usize>,
}

impl ProcessorModel {
    fn new(chain: SimChain) -> Self {
        Self {
            chain,
            last: None,
            repeats: 0,
            captured: Bits::new(),
            packets: VecDeque::new(),
            srst: false,
            divider: None,
            writes: Vec::new(),
        }
    }

    fn run(&mut self, nibble: u8) {
        match nibble {
            0x0..=0x7 => {
                self.clock(nibble);
                self.last = Some(nibble);
                self.repeats = 0;
            }
            0x8 | 0x9 => {
                self.srst = nibble & 1 == 1;
                self.last = Some(nibble);
                self.repeats = 0;
            }
            0xA => {
                self.flush();
                self.last = Some(nibble);
                self.repeats = 0;
            }
            0xB => {}
            _ => {
                let last = self.last.expect("a CMD_REP with nothing before it");
                assert!(last < 0x8, "a CMD_REP after {last:#x}, which only a clock command may have");
                let times = u32::from(nibble & 0x3) * 4u32.pow(self.repeats);
                for _ in 0..times {
                    self.clock(last);
                }
                self.repeats += 1;
            }
        }
    }

    fn clock(&mut self, nibble: u8) {
        let (capture, tms, tdi) = ((nibble & 0x4) != 0, (nibble & 0x2) != 0, (nibble & 0x1) != 0);
        self.chain.clock(tms, tdi, capture, 1);
        let mut out = Bits::new();
        self.chain.execute(&mut out).unwrap();
        if capture {
            self.captured.push(out.get(0).unwrap());
            if self.captured.len() == 512 {
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        if self.captured.is_empty() {
            return;
        }
        let bits = std::mem::take(&mut self.captured);
        let bytes = (0..bits.len().div_ceil(8))
            .map(|byte| {
                let count = (bits.len() - byte * 8).min(8);
                bits.value(byte * 8, count) as u8
            })
            .collect();
        self.packets.push_back(bytes);
    }
}

impl Link for ProcessorModel {
    fn write_commands(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        self.writes.push(bytes.len());
        for byte in bytes {
            self.run(byte >> 4);
            self.run(byte & 0xf);
        }
        Ok(())
    }

    fn read_captures(&mut self, buffer: &mut [u8]) -> Result<usize, LinkError> {
        match self.packets.pop_front() {
            Some(packet) => {
                buffer[..packet.len()].copy_from_slice(&packet);
                Ok(packet.len())
            }
            None => Ok(0),
        }
    }

    fn vendor_out(&mut self, request: u8, value: u16) -> Result<(), LinkError> {
        if request == VEND_JTAG_SETDIV {
            self.divider = Some(value);
        }
        Ok(())
    }

    fn vendor_in(&mut self, request: u8, _value: u16, buffer: &mut [u8]) -> Result<usize, LinkError> {
        assert_eq!(request, VEND_JTAG_GETTDO);
        buffer[0] = 1;
        Ok(1)
    }

    fn get_descriptor(&mut self, value: u16, buffer: &mut [u8]) -> Result<usize, LinkError> {
        assert_eq!(value, CAPABILITIES_DESCRIPTOR);
        let descriptor = [1, 10, 1, 8, 0xC0, 0x12, 1, 0, 255, 0];
        buffer[..descriptor.len()].copy_from_slice(&descriptor);
        Ok(descriptor.len())
    }
}

/// A TAP with an IDCODE and a read/write register, instruction `0x10`, as long as its value.
struct LongRegister {
    value: Bits,
}

impl SimDevice for LongRegister {
    fn ir_len(&self) -> usize {
        5
    }

    fn reset_instruction(&self) -> u64 {
        1
    }

    fn capture_dr(&mut self, instruction: u64) -> Bits {
        match instruction {
            1 => Bits::from_value(0x0000_DC25, 32),
            0x10 => self.value.clone(),
            _ => Bits::from_value(0, 1),
        }
    }

    fn update_dr(&mut self, instruction: u64, value: &Bits) {
        if instruction == 0x10 {
            self.value = value.clone();
        }
    }
}

fn adapter_over(device: impl SimDevice + 'static) -> EspUsbJtag<ProcessorModel> {
    EspUsbJtag::new(ProcessorModel::new(SimChain::single(device)))
}

#[test]
fn the_chain_reads_through_the_command_processor() {
    let device = IdcodeDevice { ir_len: 5, idcode_instruction: 1, idcode: Some(0x0000_DC25) };
    let mut tap = Tap::new(adapter_over(device));
    assert_eq!(read_idcodes(&mut tap).unwrap(), [ChainEntry::Idcode(Idcode(0x0000_DC25))]);
    assert_eq!(measure_ir_length(&mut tap).unwrap(), 5);
}

#[test]
fn a_register_longer_than_the_capture_buffer_round_trips_across_transfers() {
    let len = 1500;
    let pattern: Bits = (0..len).map(|index| index % 7 == 0 || index % 11 == 3).collect();
    let device = LongRegister { value: Bits::repeat(false, len) };
    let mut tap = Tap::new(adapter_over(device));
    tap.reset();
    tap.scan_ir(&Bits::from_value(0x10, 5), false).unwrap();
    tap.scan_dr(&pattern, false).unwrap();
    let back = tap.scan_dr(&Bits::repeat(true, len), true).unwrap().unwrap();
    let captured = tap.execute().unwrap();
    assert_eq!(captured[back.index()], pattern);
    let mut adapter = tap.into_adapter();
    let writes = &adapter.link_mut().writes;
    assert!(writes.len() >= 3, "{writes:?}");
}

#[test]
fn long_idle_runs_are_compressed_and_still_exact() {
    let device = LongRegister { value: Bits::from_value(0xA5, 8) };
    let mut adapter = adapter_over(device);
    adapter.clock(true, false, false, 5);
    adapter.clock(false, false, false, 10_000);
    let mut out = Bits::new();
    adapter.execute(&mut out).unwrap();
    let model = adapter.link_mut();
    assert_eq!(model.chain.clocks, 10_005);
    assert!(model.writes.iter().sum::<usize>() < 110, "{:?}", model.writes);
}

#[test]
fn the_control_requests_reach_the_link() {
    let device = LongRegister { value: Bits::new() };
    let mut adapter = adapter_over(device);
    let speed = adapter.capabilities().unwrap().speed.unwrap();
    assert_eq!(speed.base_clock_hz, 48_000_000);
    adapter.set_divider(4).unwrap();
    assert_eq!(adapter.link_mut().divider, Some(4));
    assert!(adapter.read_tdo().unwrap());
}

#[test]
fn the_system_reset_line_follows_the_queued_commands() {
    let device = LongRegister { value: Bits::new() };
    let mut adapter = adapter_over(device);
    adapter.system_reset(true);
    let mut out = Bits::new();
    adapter.execute(&mut out).unwrap();
    assert!(adapter.link_mut().srst);
    adapter.system_reset(false);
    adapter.execute(&mut out).unwrap();
    assert!(!adapter.link_mut().srst);
}

#[test]
fn a_device_that_stops_sending_is_reported() {
    /// Accepts commands and never answers.
    struct Silent;
    impl Link for Silent {
        fn write_commands(&mut self, _bytes: &[u8]) -> Result<(), LinkError> {
            Ok(())
        }
        fn read_captures(&mut self, _buffer: &mut [u8]) -> Result<usize, LinkError> {
            Ok(0)
        }
        fn vendor_out(&mut self, _request: u8, _value: u16) -> Result<(), LinkError> {
            Ok(())
        }
        fn vendor_in(&mut self, _request: u8, _value: u16, _buffer: &mut [u8]) -> Result<usize, LinkError> {
            Ok(0)
        }
        fn get_descriptor(&mut self, _value: u16, _buffer: &mut [u8]) -> Result<usize, LinkError> {
            Ok(0)
        }
    }
    let mut adapter = EspUsbJtag::new(Silent);
    adapter.clock(false, false, true, 8);
    let mut out = Bits::new();
    let error = adapter.execute(&mut out).unwrap_err();
    assert!(error.to_string().contains("0 of 1 captured bytes"), "{error}");
    assert!(adapter.read_tdo().is_err());
}

/// A TAP over a modelled chain of `devices`, nearest TDO first, as the controller's command processor
/// drives it.
#[cfg(feature = "usbbulk")]
fn chain_of(devices: Vec<IdcodeDevice>) -> Tap<EspUsbJtag<ProcessorModel>> {
    // The model lists a chain from its TDI end.
    let devices = devices.into_iter().rev().map(|device| Box::new(device) as Box<dyn SimDevice>).collect();
    Tap::new(EspUsbJtag::new(ProcessorModel::new(SimChain::new(devices))))
}

/// A TAP reading `idcode`, or none, with an instruction register of `ir_len` bits.
#[cfg(feature = "usbbulk")]
fn tap_reading(idcode: Option<u32>, ir_len: usize) -> IdcodeDevice {
    IdcodeDevice { ir_len, idcode_instruction: 1, idcode }
}

/// **A CHIP IS PLACED BY ITS WHOLE CHAIN**: the C6's one TAP, and the S31's and the P4's Debug Module
/// behind the second of two, past the first in BYPASS; neither a chain's TAPs reversed nor the C6's TAP
/// read twice names a row, and the refusal names every TAP the chain reads, in order.
#[cfg(feature = "usbbulk")]
#[test]
fn a_chip_is_placed_by_its_whole_chain_and_an_unknown_chain_is_refused_naming_every_tap() {
    use crate::chip::CHIPS;
    use crate::usb::{ReachError, place_chip};
    use lamella_jtag::ChainPosition;
    let place = |devices: Vec<IdcodeDevice>| place_chip(&mut chain_of(devices), CHIPS).map(|(chip, at)| (chip.name, at));
    assert_eq!(
        place(vec![tap_reading(Some(0x0000_DC25), 5)]).unwrap(),
        ("ESP32-C6", ChainPosition { ir_tdo_side: 0, ir_tdi_side: 0, dr_tdo_side: 0, dr_tdi_side: 0 })
    );
    assert_eq!(
        place(vec![tap_reading(Some(0x0000_3C25), 5), tap_reading(Some(0x0002_0C25), 5)]).unwrap(),
        ("ESP32-S31", ChainPosition { ir_tdo_side: 5, ir_tdi_side: 0, dr_tdo_side: 1, dr_tdi_side: 0 })
    );
    assert_eq!(
        place(vec![tap_reading(Some(0x0001_2C25), 5), tap_reading(Some(0x0001_2C25), 5)]).unwrap(),
        ("ESP32-P4", ChainPosition { ir_tdo_side: 5, ir_tdi_side: 0, dr_tdo_side: 1, dr_tdi_side: 0 })
    );
    for (devices, read) in [
        (vec![tap_reading(Some(0x0002_0C25), 5), tap_reading(Some(0x0000_3C25), 5)], "IDCODE 0x00020c25, IDCODE 0x00003c25"),
        (vec![tap_reading(Some(0x0000_DC25), 5), tap_reading(Some(0x0000_DC25), 5)], "IDCODE 0x0000dc25, IDCODE 0x0000dc25"),
        (vec![tap_reading(None, 5), tap_reading(Some(0x0000_DC25), 5)], "a TAP with no IDCODE, IDCODE 0x0000dc25"),
    ] {
        let error = place(devices).unwrap_err();
        assert!(matches!(error, ReachError::UnknownChain(_)), "{error}");
        assert!(error.to_string().ends_with(read), "{error}");
    }
}

/// **A CHIP IS USED ONLY WHERE ITS MAC ADDRESS IS THE CONTROLLER's SERIAL NUMBER AND ITS ROW DESCRIBES
/// ITS REVISION**: an ESP32-P4 of revision v3.2 is, and one of revision v1.3 is refused, naming its
/// revision and the ones described, though the JTAG chain and the places of its identity eFuses are the
/// same. A chip with another MAC address is refused first.
#[cfg(feature = "usbbulk")]
#[test]
fn a_chip_is_used_only_where_its_mac_is_the_controllers_and_its_row_describes_its_revision() {
    use crate::chip::{ChipIdentity, ESP32_P4};
    use crate::usb::{ReachError, check_identity};
    let identity = |revision| ChipIdentity { chip: ESP32_P4, mac: [0x00, 0x00, 0x5E, 0x00, 0x53, 0x04], revision };
    assert!(check_identity(&identity((3, 2)), "00:00:5E:00:53:04").is_ok());
    let older = check_identity(&identity((1, 3)), "00:00:5E:00:53:04").unwrap_err();
    assert!(matches!(older, ReachError::Revision(_)), "{older}");
    assert_eq!(
        older.to_string(),
        "the chip is an ESP32-P4 of revision v1.3, and the chip table describes only its revisions v3.0 to v3.99"
    );
    let another = check_identity(&identity((1, 3)), "00:00:5E:00:53:31").unwrap_err();
    assert!(matches!(another, ReachError::NotTheController { .. }), "{another}");
}

/// **A CHAIN WHOSE INSTRUCTION REGISTERS DO NOT FIT ITS ROW IS REFUSED**, though its IDCODEs are the
/// row's: the S31's two IDCODEs with registers of 4 and 6 bits, which a scan measures as the same 10.
#[cfg(feature = "usbbulk")]
#[test]
fn a_chain_whose_instruction_registers_do_not_fit_its_row_is_refused() {
    use crate::chip::CHIPS;
    use crate::usb::{ReachError, place_chip};
    let mut tap = chain_of(vec![tap_reading(Some(0x0000_3C25), 4), tap_reading(Some(0x0002_0C25), 6)]);
    let error = place_chip(&mut tap, CHIPS).unwrap_err();
    assert!(matches!(error, ReachError::ChainMismatch { chip: "ESP32-S31", .. }), "{error}");
}
