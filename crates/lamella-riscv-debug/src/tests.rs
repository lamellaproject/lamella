//! The JTAG DTM against a model of one (section 6.1) on lamella-jtag's modelled chain, with a Debug
//! Module register file behind it.

use crate::jtag_dtm::{IR_DMI, IR_DTMCS, IR_IDCODE};
use crate::{AccessSize, Dm, DmError, Dmi, DtmError, JtagDtm, reg};
use lamella_jtag::sim::{SimChain, SimDevice};
use lamella_jtag::{Bits, ChainPosition, JtagAdapter, JtagError, Tap};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

/// An operation in flight in the modelled DTM.
#[derive(Clone, Copy, Debug)]
struct InFlight {
    remaining: u32,
    op: u64,
    address: u8,
    data: u32,
}

/// What a test reads back from the model after the DTM has used it.
#[derive(Default)]
struct Observed {
    /// Every DM access that completed: (op, address, data).
    accesses: Vec<(u64, u8, u32)>,
    /// How many `dmi` captures reported busy.
    busy_captures: u32,
    /// How many times `dtmcs.dmireset` was written.
    dmi_resets: u32,
}

/// A JTAG DTM, version 1, whose DMI operations take `latency` Run-Test/Idle cycles to complete.
struct DtmModel {
    version: u32,
    abits: u8,
    idle_hint: u8,
    latency: u32,
    in_flight: Option<InFlight>,
    status: u64,
    result: u32,
    registers: BTreeMap<u8, u32>,
    /// A register whose every access fails.
    failing: Option<u8>,
    /// A register whose accesses take this many Run-Test/Idle cycles instead of `latency`.
    slow: Option<(u8, u32)>,
    /// A Debug Module behind the DTM in place of `registers`.
    bus: Option<BusDm>,
    observed: Rc<RefCell<Observed>>,
}

impl DtmModel {
    fn new(latency: u32) -> (Self, Rc<RefCell<Observed>>) {
        let observed = Rc::new(RefCell::new(Observed::default()));
        let model = Self {
            version: 1,
            abits: 7,
            idle_hint: 1,
            latency,
            in_flight: None,
            status: 0,
            result: 0,
            registers: BTreeMap::from([(reg::DMSTATUS, 0x0000_0C82)]),
            failing: None,
            slow: None,
            bus: None,
            observed: observed.clone(),
        };
        (model, observed)
    }

    fn complete(&mut self, op: InFlight) {
        if Some(op.address) == self.failing {
            self.status = 2;
            return;
        }
        match (op.op, self.bus.as_mut()) {
            (1, Some(bus)) => self.result = bus.dmi_read(op.address).unwrap_or(0),
            (_, Some(bus)) => {
                let _ = bus.dmi_write(op.address, op.data);
            }
            (1, None) => self.result = self.registers.get(&op.address).copied().unwrap_or(0),
            (_, None) => {
                self.registers.insert(op.address, op.data);
            }
        }
        self.observed.borrow_mut().accesses.push((op.op, op.address, op.data));
    }
}

impl SimDevice for DtmModel {
    fn ir_len(&self) -> usize {
        5
    }

    fn reset_instruction(&self) -> u64 {
        IR_IDCODE
    }

    fn capture_dr(&mut self, instruction: u64) -> Bits {
        match instruction {
            IR_IDCODE => Bits::from_value(0x0000_DC25, 32),
            IR_DTMCS => {
                let value = self.version
                    | (u32::from(self.abits) << 4)
                    | ((self.status as u32) << 10)
                    | (u32::from(self.idle_hint) << 12);
                Bits::from_value(u64::from(value), 32)
            }
            IR_DMI => {
                if self.in_flight.is_some() && self.status == 0 {
                    self.status = 3;
                    self.observed.borrow_mut().busy_captures += 1;
                }
                let value = self.status | (u64::from(self.result) << 2);
                Bits::from_value(value, 34 + usize::from(self.abits))
            }
            _ => Bits::from_value(0, 1),
        }
    }

    fn update_dr(&mut self, instruction: u64, value: &Bits) {
        match instruction {
            IR_DTMCS => {
                if value.value(16, 1) == 1 {
                    self.status = 0;
                    self.observed.borrow_mut().dmi_resets += 1;
                }
                if value.value(17, 1) == 1 {
                    self.status = 0;
                    self.in_flight = None;
                }
            }
            IR_DMI => {
                let op = value.value(0, 2);
                if self.status != 0 || op == 0 {
                    return;
                }
                let address = value.value(34, usize::from(self.abits)) as u8;
                let operation = InFlight {
                    remaining: self.slow.filter(|(slow, _)| *slow == address).map_or(self.latency, |(_, cycles)| cycles),
                    op,
                    data: value.value(2, 32) as u32,
                    address,
                };
                if operation.remaining == 0 {
                    self.complete(operation);
                } else {
                    self.in_flight = Some(operation);
                }
            }
            _ => {}
        }
    }

    fn idle(&mut self) {
        if let Some(mut operation) = self.in_flight.take() {
            operation.remaining -= 1;
            if operation.remaining == 0 {
                self.complete(operation);
            } else {
                self.in_flight = Some(operation);
            }
        }
    }
}

fn dtm_over(model: DtmModel) -> JtagDtm<SimChain> {
    JtagDtm::new(Tap::new(SimChain::single(model)), 5)
}

#[test]
fn connect_reads_dtmcs_and_the_idcode_reads_after_a_reset() {
    let (model, _) = DtmModel::new(0);
    let mut dtm = dtm_over(model);
    let dtmcs = dtm.connect().unwrap();
    assert_eq!((dtmcs.version(), dtmcs.abits(), dtmcs.idle(), dtmcs.dmistat()), (1, 7, 1, 0));
    assert_eq!(dtm.read_idcode().unwrap().0, 0x0000_DC25);
}

/// A chain of two Debug Transport Modules, as an ESP32-S31's controller reaches two: each is reached
/// past the other, which the instruction scans leave in BYPASS, and the other sees no access.
#[test]
fn each_dtm_of_a_two_tap_chain_is_reached_past_the_other() {
    for index in 0..2 {
        let (tdo_end, tdo_seen) = DtmModel::new(0);
        let (tdi_end, tdi_seen) = DtmModel::new(0);
        let chain = SimChain::new(vec![Box::new(tdi_end), Box::new(tdo_end)]);
        let position = ChainPosition::in_chain(index, &[5, 5]).unwrap();
        let mut dtm = JtagDtm::new(Tap::with_position(chain, position), 5);
        let dtmcs = dtm.connect().unwrap();
        assert_eq!((dtmcs.version(), dtmcs.abits()), (1, 7));
        let value = 0xC0DE_0000 | index as u32;
        dtm.dmi_write(reg::DATA0, value).unwrap();
        assert_eq!(dtm.dmi_read(reg::DATA0).unwrap(), value);
        let (reached, other) = if index == 0 { (&tdo_seen, &tdi_seen) } else { (&tdi_seen, &tdo_seen) };
        assert_eq!(reached.borrow().accesses[0], (2, reg::DATA0, value), "TAP {index}");
        assert!(other.borrow().accesses.is_empty(), "TAP {index}: the other saw {:?}", other.borrow().accesses);
    }
}

#[test]
fn a_write_and_a_read_go_through_the_dmi_with_their_address_and_data() {
    let (model, observed) = DtmModel::new(0);
    let mut dtm = dtm_over(model);
    dtm.connect().unwrap();
    dtm.dmi_write(reg::DATA0, 0xDEAD_BEEF).unwrap();
    assert_eq!(dtm.dmi_read(reg::DATA0).unwrap(), 0xDEAD_BEEF);
    assert_eq!(dtm.dmi_read(reg::DMSTATUS).unwrap(), 0x0000_0C82);
    let accesses = &observed.borrow().accesses;
    assert_eq!(accesses[0], (2, reg::DATA0, 0xDEAD_BEEF));
    assert_eq!((accesses[1].0, accesses[1].1), (1, reg::DATA0));
}

#[test]
fn a_slow_dmi_is_retried_after_dmireset_and_the_wait_grows_until_it_is_not_busy() {
    let (model, observed) = DtmModel::new(6);
    let mut dtm = dtm_over(model);
    dtm.connect().unwrap();
    assert_eq!(dtm.idle_cycles(), 0);
    dtm.dmi_write(reg::DATA0, 0x1234_5678).unwrap();
    assert_eq!(dtm.dmi_read(reg::DATA0).unwrap(), 0x1234_5678);
    let (busy, resets) = (observed.borrow().busy_captures, observed.borrow().dmi_resets);
    assert!(busy > 0 && resets >= busy, "busy {busy}, resets {resets}");
    assert!(dtm.idle_cycles() >= 5, "{}", dtm.idle_cycles());
    let busy_before = observed.borrow().busy_captures;
    for value in 0..8 {
        dtm.dmi_write(reg::DATA0, value).unwrap();
        assert_eq!(dtm.dmi_read(reg::DATA0).unwrap(), value);
    }
    assert_eq!(observed.borrow().busy_captures, busy_before);
}

#[test]
fn a_failed_operation_is_reported_and_the_next_access_succeeds() {
    let (mut model, _) = DtmModel::new(0);
    model.failing = Some(0x2f);
    let mut dtm = dtm_over(model);
    dtm.connect().unwrap();
    let error = dtm.dmi_read(0x2f).unwrap_err();
    assert_eq!(error, DmError::Dmi(String::from("the DMI operation at 0x2f failed")));
    dtm.dmi_write(reg::DATA0, 7).unwrap();
    assert_eq!(dtm.dmi_read(reg::DATA0).unwrap(), 7);
}

#[test]
fn a_dtm_of_another_version_is_refused() {
    let (mut model, _) = DtmModel::new(0);
    model.version = 0;
    let mut dtm = dtm_over(model);
    assert!(matches!(dtm.connect(), Err(DtmError::UnsupportedVersion(dtmcs)) if dtmcs.version() == 0));
    assert!(dtm.dmi_read(reg::DMSTATUS).is_err(), "no access before a connect succeeds");
}

#[test]
fn the_debug_module_core_runs_over_the_jtag_dtm() {
    let (model, observed) = DtmModel::new(2);
    let mut dtm = dtm_over(model);
    dtm.connect().unwrap();
    assert_eq!(Dm::new(&mut dtm).enable().unwrap(), 2);
    assert_eq!(observed.borrow().accesses[0], (2, reg::DMCONTROL, 1));
}

/// A Debug Module with two harts and a system bus over a small RAM, modelled at the register level
/// (sections 3.3, 3.14.1, 3.14.2, 3.14.6 and 3.14.22 to 3.14.27).
struct BusDm {
    dmcontrol: u32,
    harts: u32,
    hartsel_bits: u32,
    sbcs: u32,
    sbaddress: u32,
    sbdata: u32,
    /// How many `sbcs` reads an access keeps the bus manager busy for.
    latency: u32,
    busy: u32,
    access8: bool,
    ram: Vec<u8>,
}

const RAM_BASE: u32 = 0x4080_0000;

impl BusDm {
    fn new(latency: u32) -> Self {
        Self {
            dmcontrol: 0,
            harts: 2,
            hartsel_bits: 1,
            sbcs: 0,
            sbaddress: 0,
            sbdata: 0,
            latency,
            busy: 0,
            access8: true,
            ram: vec![0; 0x1000],
        }
    }

    fn hartsel(&self) -> u32 {
        ((self.dmcontrol >> 16) & 0x3ff) | (((self.dmcontrol >> 6) & 0x3ff) << 10)
    }

    fn size(&self) -> u32 {
        1 << ((self.sbcs >> 17) & 0x7)
    }

    fn bus_access(&mut self, write: bool) {
        if self.sbcs & (0x7 << 12) != 0 || self.sbcs & (1 << 22) != 0 {
            return;
        }
        if self.busy > 0 {
            self.sbcs |= 1 << 22;
            return;
        }
        let size = self.size();
        let offset = self.sbaddress.wrapping_sub(RAM_BASE) as usize;
        if !self.sbaddress.is_multiple_of(size) {
            self.sbcs |= 3 << 12;
            return;
        }
        if self.sbaddress < RAM_BASE || offset + size as usize > self.ram.len() {
            self.sbcs |= 2 << 12;
            return;
        }
        if write {
            for byte in 0..size as usize {
                self.ram[offset + byte] = (self.sbdata >> (8 * byte)) as u8;
            }
        } else {
            self.sbdata = (0..size as usize).map(|byte| u32::from(self.ram[offset + byte]) << (8 * byte)).sum();
        }
        if self.sbcs & (1 << 16) != 0 {
            self.sbaddress = self.sbaddress.wrapping_add(size);
        }
        self.busy = self.latency;
    }
}

impl Dmi for BusDm {
    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmError> {
        Ok(match addr {
            reg::DMCONTROL => self.dmcontrol,
            reg::DMSTATUS => {
                let mut status = 2 | (1 << 7) | (1 << 22);
                if self.hartsel() >= self.harts {
                    status |= 1 << 14;
                } else {
                    status |= 1 << 10 | 1 << 11;
                }
                status
            }
            reg::ABSTRACTCS => (16 << 24) | 1,
            reg::SBCS => {
                let busy = if self.busy > 0 {
                    self.busy -= 1;
                    1 << 21
                } else {
                    0
                };
                (1 << 29) | (32 << 5) | 0b100 | (u32::from(self.access8)) | self.sbcs | busy
            }
            reg::SBADDRESS0 => self.sbaddress,
            reg::SBDATA0 => {
                if self.busy > 0 {
                    self.sbcs |= 1 << 22;
                    return Ok(self.sbdata);
                }
                let value = self.sbdata;
                if self.sbcs & (1 << 15) != 0 {
                    self.bus_access(false);
                }
                value
            }
            _ => 0,
        })
    }

    fn dmi_write(&mut self, addr: u8, data: u32) -> Result<(), DmError> {
        match addr {
            reg::DMCONTROL => {
                let mask = (1u32 << self.hartsel_bits) - 1;
                let hartsel = (((data >> 16) & 0x3ff) | (((data >> 6) & 0x3ff) << 10)) & mask;
                self.dmcontrol = (data & 0x3) | ((hartsel & 0x3ff) << 16) | (((hartsel >> 10) & 0x3ff) << 6);
            }
            reg::SBCS => {
                let cleared = self.sbcs & !(data & ((0x7 << 12) | (1 << 22)));
                self.sbcs = (cleared & ((0x7 << 12) | (1 << 22))) | (data & ((0x7 << 17) | (1 << 20) | (1 << 16) | (1 << 15)));
            }
            reg::SBADDRESS0 => {
                self.sbaddress = data;
                if self.sbcs & (1 << 20) != 0 {
                    self.bus_access(false);
                }
            }
            reg::SBDATA0 => {
                self.sbdata = data;
                self.bus_access(true);
            }
            _ => {}
        }
        Ok(())
    }
}

#[test]
fn examine_finds_the_harts_the_program_buffer_and_the_system_bus() {
    let mut dm = Dm::new(BusDm::new(0));
    assert_eq!(dm.activate().unwrap(), 2);
    let info = dm.examine().unwrap();
    assert_eq!((info.hartsel_bits, info.harts), (1, 2));
    assert_eq!((info.progbuf_words, info.data_count, info.implicit_ebreak), (16, 1, true));
    let bus = info.system_bus.unwrap();
    assert_eq!((bus.version, bus.address_bits, bus.access8, bus.access16, bus.access32), (1, 32, true, false, true));
    assert_eq!(dm.hart(), 0, "hart 0 is selected after");
}

#[test]
fn single_values_round_trip_over_the_system_bus() {
    let mut dm = Dm::new(BusDm::new(1));
    dm.write_bus(RAM_BASE + 8, 0xCAFE_F00D, AccessSize::Word).unwrap();
    assert_eq!(dm.read_bus(RAM_BASE + 8, AccessSize::Word).unwrap(), 0xCAFE_F00D);
    dm.write_bus(RAM_BASE + 9, 0x5A, AccessSize::Byte).unwrap();
    assert_eq!(dm.read_bus(RAM_BASE + 8, AccessSize::Word).unwrap(), 0xCAFE_5A0D);
    assert_eq!(dm.read_bus(RAM_BASE + 11, AccessSize::Byte).unwrap(), 0xCA);
    assert_eq!(dm.read_bus(RAM_BASE, AccessSize::Halfword), Err(DmError::NoSystemBus));
}

#[test]
fn blocks_stream_with_autoincrement_and_fall_back_when_reads_come_too_early() {
    let words: Vec<u32> = (0..100u32).map(|index| index.wrapping_mul(0x0101_0101) ^ 0xA5A5_0000).collect();
    for latency in [0, 2] {
        let mut dm = Dm::new(BusDm::new(latency));
        dm.write_bus_block(RAM_BASE + 0x100, &words).unwrap();
        let mut back = vec![0u32; words.len()];
        dm.read_bus_block(RAM_BASE + 0x100, &mut back).unwrap();
        assert_eq!(back, words, "latency {latency}");
        let ram = &dm.dmi_mut().ram;
        assert_eq!(&ram[0x100..0x104], &words[0].to_le_bytes());
        assert_eq!(ram[0x100 + 400], 0, "nothing written past the block");
    }
}

/// The modelled chain, counting its executes: each is one exchange with an adapter, which over USB
/// is one round trip or more.
struct Counted {
    chain: SimChain,
    executes: Rc<Cell<u32>>,
}

impl JtagAdapter for Counted {
    fn clock(&mut self, tms: bool, tdi: bool, capture: bool, count: u32) {
        self.chain.clock(tms, tdi, capture, count);
    }

    fn execute(&mut self, tdo: &mut Bits) -> Result<(), JtagError> {
        self.executes.set(self.executes.get() + 1);
        self.chain.execute(tdo)
    }
}

/// A connected DTM fronting a system bus over a RAM whose bytes are a known pattern, and the
/// counter of its exchanges. `bus_latency` is the bus manager's, in `sbcs` reads.
fn bus_dtm(slow: Option<(u8, u32)>, failing: Option<u8>, bus_latency: u32) -> (JtagDtm<Counted>, Rc<RefCell<Observed>>, Rc<Cell<u32>>) {
    let (mut model, observed) = DtmModel::new(0);
    let mut bus = BusDm::new(bus_latency);
    for (index, byte) in bus.ram.iter_mut().enumerate() {
        *byte = pattern_byte(index);
    }
    model.bus = Some(bus);
    model.slow = slow;
    model.failing = failing;
    let executes = Rc::new(Cell::new(0));
    let chain = Counted { chain: SimChain::single(model), executes: executes.clone() };
    let mut dtm = JtagDtm::new(Tap::new(chain), 5);
    dtm.connect().unwrap();
    (dtm, observed, executes)
}

fn pattern_byte(index: usize) -> u8 {
    (index as u8).wrapping_mul(7) ^ 0x5a
}

/// The pattern's words from byte `offset` on.
fn pattern_words(offset: usize, count: usize) -> Vec<u32> {
    (0..count).map(|word| (0..4).map(|byte| u32::from(pattern_byte(offset + 4 * word + byte)) << (8 * byte)).sum()).collect()
}

#[test]
fn a_block_read_over_the_jtag_dtm_goes_one_batch_to_a_run() {
    let (mut dtm, _, executes) = bus_dtm(None, None, 0);
    let mut dm = Dm::new(&mut dtm);
    dm.system_bus().unwrap();
    for (words, runs) in [(64, 1), (crate::BATCH_WORDS + 88, 2)] {
        let before = executes.get();
        let mut back = vec![0u32; words];
        dm.read_bus_block(RAM_BASE, &mut back).unwrap();
        assert_eq!(back, pattern_words(0, words), "{words} words");
        assert_eq!(executes.get() - before, 7 * runs, "{words} words in {runs} run(s)");
    }
}

#[test]
fn a_batch_a_busy_status_stops_is_read_again_access_by_access() {
    let (mut dtm, observed, _) = bus_dtm(Some((reg::SBDATA0, 4)), None, 0);
    let mut back = vec![0u32; 16];
    Dm::new(&mut dtm).read_bus_block(RAM_BASE + 0x40, &mut back).unwrap();
    assert_eq!(back, pattern_words(0x40, 16));
    let busy = observed.borrow().busy_captures;
    assert!(busy > 0, "the batch met a busy status");
    let mut again = vec![0u32; 16];
    Dm::new(&mut dtm).read_bus_block(RAM_BASE + 0x80, &mut again).unwrap();
    assert_eq!(again, pattern_words(0x80, 16));
    assert_eq!(observed.borrow().busy_captures, busy, "no busy status the second time");
}

/// Words unlike the RAM's pattern and unlike each other.
fn block_words(count: usize) -> Vec<u32> {
    (0..count as u32).map(|index| index.wrapping_mul(0x0101_0101) ^ 0xC0DE_0000).collect()
}

#[test]
fn a_block_write_over_the_jtag_dtm_goes_one_batch_to_a_run() {
    let (mut dtm, _, executes) = bus_dtm(None, None, 0);
    let mut dm = Dm::new(&mut dtm);
    dm.system_bus().unwrap();
    for (words, runs) in [(64, 1), (crate::BATCH_WORDS + 88, 2)] {
        let block = block_words(words);
        let before = executes.get();
        dm.write_bus_block(RAM_BASE + 0x40, &block).unwrap();
        assert_eq!(executes.get() - before, 9 * runs, "{words} words in {runs} run(s)");
        let mut back = vec![0u32; words];
        dm.read_bus_block(RAM_BASE + 0x40, &mut back).unwrap();
        assert_eq!(back, block, "{words} words");
    }
}

#[test]
fn a_write_batch_a_busy_status_stops_is_written_again_access_by_access() {
    let (mut dtm, observed, _) = bus_dtm(Some((reg::SBDATA0, 4)), None, 0);
    let block = block_words(16);
    Dm::new(&mut dtm).write_bus_block(RAM_BASE + 0x40, &block).unwrap();
    assert!(observed.borrow().busy_captures > 0, "the batch met a busy status");
    let mut back = vec![0u32; 16];
    Dm::new(&mut dtm).read_bus_block(RAM_BASE + 0x40, &mut back).unwrap();
    assert_eq!(back, block);
}

#[test]
fn a_write_batch_that_outruns_the_bus_manager_is_written_again_word_by_word() {
    let (mut dtm, _, _) = bus_dtm(None, None, 2);
    let block = block_words(16);
    let mut dm = Dm::new(&mut dtm);
    dm.write_bus_block(RAM_BASE + 0x40, &block).unwrap();
    let back: Vec<u32> = (0..16).map(|index| dm.read_bus(RAM_BASE + 0x40 + 4 * index, AccessSize::Word).unwrap()).collect();
    assert_eq!(back, block, "every word written, though the bus manager lost all but the first of the batch");
}

#[test]
fn a_read_batch_that_outruns_the_bus_manager_is_read_again_word_by_word() {
    let (mut dtm, _, _) = bus_dtm(None, None, 2);
    let mut back = vec![0u32; 16];
    Dm::new(&mut dtm).read_bus_block(RAM_BASE + 0x40, &mut back).unwrap();
    assert_eq!(back, pattern_words(0x40, 16));
}

#[test]
fn a_failed_operation_in_a_batch_is_reported_and_the_next_access_succeeds() {
    let (mut dtm, _, _) = bus_dtm(None, Some(reg::SBDATA0), 0);
    let mut back = vec![0u32; 4];
    let error = Dm::new(&mut dtm).read_bus_block(RAM_BASE, &mut back).unwrap_err();
    assert_eq!(error, DmError::Dmi(String::from("the DMI operation at 0x3c failed")));
    assert!(dtm.dmi_read(reg::SBCS).is_ok());
}

#[test]
fn a_bus_error_is_reported_cleared_and_the_next_access_succeeds() {
    let mut dm = Dm::new(BusDm::new(0));
    assert_eq!(dm.read_bus(0x2000_0000, AccessSize::Word), Err(DmError::SystemBus(2)));
    assert_eq!(dm.read_bus(RAM_BASE + 2, AccessSize::Word), Err(DmError::SystemBus(3)));
    dm.write_bus(RAM_BASE, 7, AccessSize::Word).unwrap();
    assert_eq!(dm.read_bus(RAM_BASE, AccessSize::Word).unwrap(), 7);
}
