//! The hold against the model Debug Module, on a chip laid out as the ESP32-S31 is: each timer
//! group's three bits in one control word (the registers' clock in bit 0, the reset in bit 1, the
//! watchdog's clock in bit 11), and each group's registers behind a clock gate on bit 0 that returns
//! the last word the group gave while it was clocked.

use super::*;
use lamella_probe_core::TargetAccess;
use lamella_riscv_debug::RiscvTarget;
use lamella_riscv_debug::sim::{ClockGate, Config, Model, RAM_BASE};

/// The timer groups' blocks, the RTC watchdog's, and each group's control word, in the model's RAM.
const GROUPS: [u32; 2] = [RAM_BASE + 0x1000, RAM_BASE + 0x2000];
const GROUP_LEN: u32 = 0x100;
const RTC: u32 = RAM_BASE + 0x3000;
const CONTROLS: [u32; 2] = [RAM_BASE + 0x3800, RAM_BASE + 0x3804];
/// The control word's bits.
const REGISTERS_CLOCK: u32 = 1;
const RESET: u32 = 1 << 1;
const WATCHDOG_CLOCK: u32 = 1 << 11;
/// What a gated group reads before it has given a word with its clock on.
const GATED_READ: u32 = 0x8400_8000;
const KEY: u32 = 0x50D8_3AA1;
/// A group's watchdog as a firmware that never configured it leaves it, unlocked: its reset value,
/// with flash boot protection on.
const RESET_CONFIG: u32 = 0x0004_C000;
/// The RTC watchdog as a bootloader leaves it, enabled and locked, and the super watchdog feeding
/// itself, locked.
const RTC_CONFIG: u32 = 0xC007_EE00;
const SWD_CONFIG: u32 = 0x12C4_0000;

const fn group(index: usize) -> TimerGroup {
    let control = CONTROLS[index];
    TimerGroup {
        base: GROUPS[index],
        registers_clock: RegisterBit { register: control, bit: 0 },
        reset: RegisterBit { register: control, bit: 1 },
        watchdog_clock: RegisterBit { register: control, bit: 11 },
    }
}

const WATCHDOGS: Watchdogs = Watchdogs { timer_groups: [group(0), group(1)], rtc: RTC };

/// The model chip, its hart halted, each group's watchdog at [`RESET_CONFIG`] and unlocked, and each
/// group's control word `controls`; every write from here on is logged.
fn chip(controls: [u32; 2]) -> RiscvTarget<Model> {
    let mut config = Config::new();
    config.ram_len = 0x4000;
    config.gates =
        (0..2).map(|index| ClockGate { control: CONTROLS[index], bit: REGISTERS_CLOCK, block: GROUPS[index], len: GROUP_LEN, reads: GATED_READ }).collect();
    let mut target = RiscvTarget::new(Model::new(config));
    target.connect().unwrap();
    let model = target.dm().dmi_mut();
    for (index, base) in GROUPS.into_iter().enumerate() {
        assert!(model.store(CONTROLS[index], REGISTERS_CLOCK, 4));
        assert!(model.store(base + 0x48, RESET_CONFIG, 4));
        assert!(model.store(base + 0x64, KEY, 4));
        assert!(model.store(CONTROLS[index], controls[index], 4));
    }
    for (offset, value) in [(0x00, RTC_CONFIG), (0x18, 0), (0x1C, SWD_CONFIG), (0x20, 0)] {
        assert!(model.store(RTC + offset, value, 4));
    }
    model.stores = Some(Vec::new());
    target
}

/// The writes the hold made, as (address, value) in order.
fn stores(target: &mut RiscvTarget<Model>) -> Vec<(u32, u32)> {
    target.dm().dmi_mut().stores.clone().unwrap()
}

/// Whether `address` is in group `index`'s block or is its control word.
fn touches(index: usize, address: u32) -> bool {
    address.wrapping_sub(GROUPS[index]) < GROUP_LEN || address == CONTROLS[index]
}

/// A word of the model's RAM as it stands, whatever gate is over it.
fn ram(target: &mut RiscvTarget<Model>, address: u32) -> u32 {
    target.dm().dmi_mut().load_ram(address, 4).unwrap()
}

/// **THE MODEL CHIP IS LAID OUT AS THE ESP32-S31's ROW SAYS**: each of its timer groups' three bits in
/// one control word, in the bits this file names; only the words' and the blocks' addresses are the
/// model's.
#[test]
fn the_model_chip_is_laid_out_as_the_s31_row_says() {
    for row in ESP32_S31_WATCHDOGS.timer_groups {
        let control = row.registers_clock.register;
        assert_eq!([row.reset.register, row.watchdog_clock.register], [control, control], "one word for the group at {:#010x}", row.base);
        assert_eq!([row.registers_clock.mask(), row.reset.mask(), row.watchdog_clock.mask()], [REGISTERS_CLOCK, RESET, WATCHDOG_CLOCK]);
    }
}

/// **A GROUP WHOSE CONTROL WORD READS 0 IS LEFT ALONE**, as both of the ESP32-S31's read on its
/// factory firmware: its watchdog's clock is off, so the watchdog cannot count. Nothing is written to
/// the group or its control word; the RTC and super watchdogs are held and put back as before.
#[test]
fn a_group_whose_control_word_reads_0_is_left_alone() {
    let mut target = chip([0, 0]);
    let mut held = Held::new(WATCHDOGS);
    held.hold(&mut target).unwrap();
    let saved = *held.saved().unwrap();
    for (state, group) in saved.groups.iter().zip(&WATCHDOGS.timer_groups) {
        assert_eq!((state.reset_word, state.watchdog_clock_word, state.registers_clock_word, state.main), (0, 0, 0, None));
        assert!(!state.can_count(group));
        assert!(!state.clocked_by_the_hold(group), "a group left alone was not clocked by the hold");
    }
    assert_eq!(ram(&mut target, RTC) & ((1 << 31) | (1 << 12)), 0, "the RTC watchdog is stopped");
    assert_eq!(held.let_go(&mut target).unwrap(), None);
    let written = stores(&mut target);
    assert!(!written.iter().any(|(address, _)| touches(0, *address) || touches(1, *address)), "{written:#x?}");
    assert_eq!(ram(&mut target, RTC), RTC_CONFIG, "and put back");
    assert_eq!(ram(&mut target, CONTROLS[0]), 0);
}

/// **A GROUP WHOSE WATCHDOG IS CLOCKED WHILE ITS REGISTERS ARE NOT IS CLOCKED, HELD, AND PUT BACK
/// WITH THE CLOCK LAST**: the control word is written with the registers' clock set before anything
/// is written to the group, and only that bit is added; the watchdog is stopped; the put-back writes
/// the watchdog's registers and reads them back while the group is still clocked, and then the
/// control word as found. Read once the clock is off, the group would give the last word it gave, and
/// the read-back would not see the registers.
#[test]
fn a_group_clocked_for_its_watchdog_alone_is_clocked_held_and_put_back_with_the_clock_last() {
    let mut target = chip([0, WATCHDOG_CLOCK]);
    let mut held = Held::new(WATCHDOGS);
    held.hold(&mut target).unwrap();
    let state = held.saved().unwrap().groups[1];
    assert_eq!(state.main, Some((RESET_CONFIG, KEY)), "read once its registers were clocked");
    assert!(state.clocked_by_the_hold(&WATCHDOGS.timer_groups[1]));
    let config = ram(&mut target, GROUPS[1] + 0x48);
    assert_eq!(config & ((1 << 31) | (1 << 14)), 0, "its watchdog is stopped, flash boot protection too: {config:#010x}");
    let during = stores(&mut target);
    let first_to_group = during.iter().position(|(address, _)| address.wrapping_sub(GROUPS[1]) < GROUP_LEN).unwrap();
    assert_eq!(during[..first_to_group].last(), Some(&(CONTROLS[1], WATCHDOG_CLOCK | REGISTERS_CLOCK)));
    assert_eq!(held.let_go(&mut target).unwrap(), None, "every register read back as found");
    let written = stores(&mut target);
    let last_to_group = written.iter().rposition(|(address, _)| address.wrapping_sub(GROUPS[1]) < GROUP_LEN).unwrap();
    let controls: Vec<(u32, u32)> = written.iter().filter(|(address, _)| *address == CONTROLS[1]).copied().collect();
    assert_eq!(controls, [(CONTROLS[1], WATCHDOG_CLOCK | REGISTERS_CLOCK), (CONTROLS[1], WATCHDOG_CLOCK)]);
    let control_back = written.iter().rposition(|(address, _)| *address == CONTROLS[1]).unwrap();
    assert!(control_back > last_to_group, "the control word goes back last: {written:#x?}");
    assert!(!written.iter().any(|(address, _)| touches(0, *address)), "group 0 cannot count, and is left alone");
    assert_eq!(ram(&mut target, GROUPS[1] + 0x48) & !(1 << 22), RESET_CONFIG);
    assert_eq!(ram(&mut target, GROUPS[1] + 0x64), KEY);
    assert_eq!(ram(&mut target, CONTROLS[1]), WATCHDOG_CLOCK, "its registers' clock off again");
}

/// **A GROUP WHOSE REGISTERS ARE CLOCKED IS HELD AS BEFORE**, its control word only read.
#[test]
fn a_group_whose_registers_are_clocked_is_held_with_its_control_word_only_read() {
    let mut target = chip([REGISTERS_CLOCK | WATCHDOG_CLOCK, 0]);
    let mut held = Held::new(WATCHDOGS);
    held.hold(&mut target).unwrap();
    assert!(!held.saved().unwrap().groups[0].clocked_by_the_hold(&WATCHDOGS.timer_groups[0]));
    assert_eq!(ram(&mut target, GROUPS[0] + 0x48) & ((1 << 31) | (1 << 14)), 0);
    assert_eq!(held.let_go(&mut target).unwrap(), None);
    let written = stores(&mut target);
    assert!(written.iter().any(|(address, _)| address.wrapping_sub(GROUPS[0]) < GROUP_LEN));
    assert!(!written.iter().any(|(address, _)| *address == CONTROLS[0]), "{written:#x?}");
    assert_eq!(ram(&mut target, GROUPS[0] + 0x48) & !(1 << 22), RESET_CONFIG);
}

/// **A GROUP HELD IN RESET IS LEFT ALONE**, though its registers and its watchdog are clocked: its
/// watchdog cannot count, and the group is never let out of reset.
#[test]
fn a_group_held_in_reset_is_left_alone() {
    let mut target = chip([REGISTERS_CLOCK | RESET | WATCHDOG_CLOCK, 0]);
    let mut held = Held::new(WATCHDOGS);
    held.hold(&mut target).unwrap();
    assert_eq!(held.saved().unwrap().groups[0].main, None);
    assert_eq!(held.let_go(&mut target).unwrap(), None);
    let written = stores(&mut target);
    assert!(!written.iter().any(|(address, _)| touches(0, *address)), "{written:#x?}");
}

/// **A READ WRITES NOTHING**, and reads a group's watchdog only where its registers answer: a gated
/// group's words would be the last word it gave, not its registers.
#[test]
fn a_read_writes_nothing_and_reads_a_watchdog_only_where_its_registers_answer() {
    let mut target = chip([REGISTERS_CLOCK | WATCHDOG_CLOCK, WATCHDOG_CLOCK]);
    let state = read(&mut target, &WATCHDOGS).unwrap();
    assert_eq!(state.groups[0].main, Some((RESET_CONFIG, KEY)));
    assert_eq!(state.groups[1].main, None);
    assert_eq!((state.groups[1].watchdog_clock_word, state.groups[1].registers_clock_word), (WATCHDOG_CLOCK, WATCHDOG_CLOCK));
    assert_eq!(state.rtc, (RTC_CONFIG, 0));
    assert_eq!(stores(&mut target), []);
}

/// The clock and reset words of a chip laid out as the ESP32-P4 is, in the model's RAM: one word clocks
/// both groups' registers, one holds both resets, and each group's watchdog clock is in a word of its own.
const SHARED_CLOCKS: u32 = RAM_BASE + 0x3810;
const SHARED_RESETS: u32 = RAM_BASE + 0x3814;
const WATCHDOG_CLOCKS: [u32; 2] = [RAM_BASE + 0x3818, RAM_BASE + 0x381C];
/// Each group's bit of the word that clocks both groups' registers.
const SHARED_CLOCK_BITS: [u8; 2] = [21, 22];
/// Each group's watchdog clock bit, in its own word.
const WATCHDOG_CLOCK_BITS: [u8; 2] = [30, 28];
/// Other bits of the word that clocks the groups' registers: other peripherals' clocks.
const OTHER_CLOCKS: u32 = 0x2098_0FDE;

const fn group_with_a_shared_clock_word(index: usize) -> TimerGroup {
    TimerGroup {
        base: GROUPS[index],
        registers_clock: RegisterBit { register: SHARED_CLOCKS, bit: SHARED_CLOCK_BITS[index] },
        reset: RegisterBit { register: SHARED_RESETS, bit: 6 + index as u8 },
        watchdog_clock: RegisterBit { register: WATCHDOG_CLOCKS[index], bit: WATCHDOG_CLOCK_BITS[index] },
    }
}

const SHARED: Watchdogs =
    Watchdogs { timer_groups: [group_with_a_shared_clock_word(0), group_with_a_shared_clock_word(1)], rtc: RTC };

/// The model chip with one word clocking both groups' registers, which reads `clocks`; both groups are out
/// of reset with their watchdogs' clocks on, and each watchdog is at [`RESET_CONFIG`] and unlocked. Every
/// write from here on is logged.
fn chip_with_a_shared_clock_word(clocks: u32) -> RiscvTarget<Model> {
    let mut config = Config::new();
    config.ram_len = 0x4000;
    config.gates = (0..2)
        .map(|index| ClockGate {
            control: SHARED_CLOCKS,
            bit: 1 << SHARED_CLOCK_BITS[index],
            block: GROUPS[index],
            len: GROUP_LEN,
            reads: GATED_READ,
        })
        .collect();
    let mut target = RiscvTarget::new(Model::new(config));
    target.connect().unwrap();
    let model = target.dm().dmi_mut();
    assert!(model.store(SHARED_CLOCKS, u32::MAX, 4));
    for (index, base) in GROUPS.into_iter().enumerate() {
        assert!(model.store(base + 0x48, RESET_CONFIG, 4));
        assert!(model.store(base + 0x64, KEY, 4));
        assert!(model.store(WATCHDOG_CLOCKS[index], 1 << WATCHDOG_CLOCK_BITS[index], 4));
    }
    assert!(model.store(SHARED_CLOCKS, clocks, 4));
    for (offset, value) in [(0x00, RTC_CONFIG), (0x18, 0), (0x1C, SWD_CONFIG), (0x20, 0)] {
        assert!(model.store(RTC + offset, value, 4));
    }
    model.stores = Some(Vec::new());
    target
}

/// **TWO GROUPS WHOSE REGISTERS ONE WORD CLOCKS ARE BOTH HELD AND BOTH PUT BACK**, whichever of the two
/// were clocked before: each group's watchdog is stopped, then written back and read back while the group
/// is still clocked, and the word they share ends as it was found, its other bits never changed.
#[test]
fn two_groups_whose_registers_one_word_clocks_are_both_held_and_both_put_back() {
    let clocked = |groups: &[usize]| groups.iter().fold(OTHER_CLOCKS, |word, index| word | (1 << SHARED_CLOCK_BITS[*index]));
    for found in [clocked(&[]), clocked(&[0]), clocked(&[1]), clocked(&[0, 1])] {
        let mut target = chip_with_a_shared_clock_word(found);
        let mut held = Held::new(SHARED);
        held.hold(&mut target).unwrap();
        for (index, base) in GROUPS.into_iter().enumerate() {
            let config = ram(&mut target, base + 0x48);
            assert_eq!(config & ((1 << 31) | (1 << 14)), 0, "group {index} is stopped, found {found:#010x}: {config:#010x}");
        }
        assert_eq!(held.let_go(&mut target).unwrap(), None, "every register read back as found, found {found:#010x}");
        assert_eq!(ram(&mut target, SHARED_CLOCKS), found, "the shared word is as it was found");
        for (index, base) in GROUPS.into_iter().enumerate() {
            assert_eq!(ram(&mut target, base + 0x48) & !(1 << 22), RESET_CONFIG, "group {index}, found {found:#010x}");
            assert_eq!(ram(&mut target, base + 0x64), KEY, "group {index}, found {found:#010x}");
        }
        let written = stores(&mut target);
        assert!(
            written.iter().filter(|(address, _)| *address == SHARED_CLOCKS).all(|(_, word)| word & OTHER_CLOCKS == OTHER_CLOCKS),
            "no other peripheral lost its clock: {written:#x?}"
        );
    }
}
