//! The flash session end to end, against a model of an ESP32-C6 or an ESP32-S31: a hart that
//! executes the RV32I base set from its RAM, the IO MUX and the GPIO matrix at the register level,
//! and an SPI flash in mode 0 on the pads they drive. The routine the session stages is the one the
//! model runs.

use super::model::*;
use super::*;
use crate::chip::{ESP32_C6, ESP32_S31};
use lamella_riscv_debug::BackgroundCall;

fn window() -> RamWindow {
    RamWindow { base: RAM_BASE, len: RAM_LEN }
}

/// The ESP32-C6's flash pins with its routines in `window`, as a session takes them.
fn c6_flash(window: RamWindow) -> JtagFlash {
    JtagFlash { pins: ESP32_C6_FLASH_PINS, routine_ram: lamella_esp_chip::Span { base: window.base, len: window.len } }
}

#[test]
fn a_session_reads_the_flash_identification_through_the_pins_and_puts_them_back() {
    let mut chip = C6::new();
    let before = chip.pin_registers();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    let switched = flash.pin_state().unwrap();
    assert_eq!(switched.io_mux.map(|register| (register >> 12) & 0x7), [1; 6], "every flash pin is in its GPIO function");
    assert_eq!(flash.read_identification().unwrap(), ID);
    assert_eq!(flash.read_identification().unwrap(), ID, "and again");
    flash.finish().unwrap();

    assert_eq!(chip.pin_registers(), before, "every register is put back");
    assert_eq!(chip.flash.commands.len(), 2, "the flash is selected once a command and never while the pins switch");
    assert!(chip.flash.commands.iter().all(|bytes| bytes.first() == Some(&READ_IDENTIFICATION)));
    assert_eq!(chip.resets, 1, "the session resets the chip once, to halt it before boot");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// **A C6 SESSION WRITES ITS PIN REGISTERS WHERE ITS MANUAL PLACES THEM, WITH THE SAME VALUES, IN
/// THE SAME ORDER.** The addresses are written out here from the manual's chapter 7, not read from
/// the chip table: `IO_MUX_GPIOn_REG` at `0x6009_0004 + 4n` (Register 7.20),
/// `GPIO_FUNCn_OUT_SEL_CFG_REG` at `0x6009_1554 + 4n` (Register 7.16), and the output and output
/// enable set and clear registers at `0x6009_1008`, `0x6009_100C`, `0x6009_1024` and `0x6009_1028`
/// (Registers 7.2, 7.3, 7.5 and 7.6). The session switches the pins: chip select, write protect and
/// hold set high, the clock and data in set low, the outputs' selection to the simple GPIO output
/// with its enable from `GPIO_ENABLE_REG`, data out's selection, its enable cleared, the outputs'
/// enables set, then each pin's IO MUX function. The routine clocks Read Identification out and
/// three bytes in. The session then puts back the IO MUX, the output selection, the enables and the
/// outputs, as it found them.
#[test]
fn a_c6_session_writes_its_pin_registers_where_its_manual_places_them_in_the_same_order() {
    let mut chip = chip_with_firmware_pins();
    let (io_mux, out_sel, out, enable) = chip.pin_registers();
    chip.recording = true;
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.read_identification().unwrap(), ID);
    flash.finish().unwrap();

    let io_mux_register = |pin: u8| 0x6009_0004 + 4 * u32::from(pin);
    let out_sel_register = |pin: u8| 0x6009_1554 + 4 * u32::from(pin);
    let (out_set, out_clear, enable_set, enable_clear) = (0x6009_1008, 0x6009_100C, 0x6009_1024, 0x6009_1028);
    let bit = |pin: u8| 1u32 << pin;
    let (cs, q, wp, hd, clk, d) = (24, 25, 26, 28, 29, 30);
    let all = [cs, q, wp, hd, clk, d];
    let ours = all.iter().fold(0, |mask, pin| mask | bit(*pin));

    let mut expected = vec![(out_set, bit(cs) | bit(wp) | bit(hd)), (out_clear, bit(clk) | bit(d))];
    for pin in [cs, wp, hd, clk, d] {
        expected.push((out_sel_register(pin), 128 | (1 << 9)));
    }
    expected.push((out_sel_register(q), 128));
    expected.push((enable_clear, bit(q)));
    expected.push((enable_set, bit(cs) | bit(wp) | bit(hd) | bit(clk) | bit(d)));
    for pin in all {
        let input = if pin == q { 1 << 9 } else { 0 };
        expected.push((io_mux_register(pin), (io_mux[usize::from(pin)] & !(0x7 << 12)) | (1 << 12) | input));
    }
    expected.push((out_clear, bit(cs)));
    for index in (0..8).rev() {
        let one = READ_IDENTIFICATION >> index & 1 == 1;
        expected.push((if one { out_set } else { out_clear }, bit(d)));
        expected.push((out_set, bit(clk)));
        expected.push((out_clear, bit(clk)));
    }
    for _ in 0..24 {
        expected.push((out_set, bit(clk)));
        expected.push((out_clear, bit(clk)));
    }
    expected.push((out_set, bit(cs)));
    for pin in all {
        expected.push((io_mux_register(pin), io_mux[usize::from(pin)]));
    }
    for pin in all {
        expected.push((out_sel_register(pin), out_sel[usize::from(pin)]));
    }
    expected.push((enable_set, enable as u32 & ours));
    expected.push((enable_clear, !(enable as u32) & ours));
    expected.push((out_set, out as u32 & ours));
    expected.push((out_clear, !(out as u32) & ours));

    for (index, (written, wanted)) in chip.pin_writes.iter().zip(&expected).enumerate() {
        assert_eq!(written, wanted, "write {index}: {written:#010x?}, where the manual's order has {wanted:#010x?}");
    }
    assert_eq!(chip.pin_writes.len(), expected.len(), "every write and no other: {:#010x?}", chip.pin_writes);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// The model's S31 RAM window.
fn s31_window() -> RamWindow {
    RamWindow { base: S31_RAM_BASE, len: RAM_LEN }
}

/// The ESP32-S31's flash pins with its routines in `window`, as a session takes them.
fn s31_flash(window: RamWindow) -> JtagFlash {
    JtagFlash { pins: S31_FLASH_PINS, routine_ram: lamella_esp_chip::Span { base: window.base, len: window.len } }
}

/// **AN S31 SESSION READS THE FLASH's IDENTIFICATION THROUGH PINS IN TWO GROUPS, AND PUTS THEM
/// BACK.** Data in is GPIO32, the first pin of the GPIO matrix's second group, and each pin's IO MUX
/// register lies at the base + 4n.
#[test]
fn an_s31_session_reads_the_flash_identification_through_pins_in_two_groups_and_puts_them_back() {
    let mut chip = Model::s31();
    let before = chip.pin_registers();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_S31, &s31_flash(s31_window())).unwrap();
    let switched = flash.pin_state().unwrap();
    assert_eq!(switched.io_mux.map(|register| (register >> 12) & 0x7), [1; 6], "every flash pin is in its GPIO function");
    assert_eq!(flash.read_identification().unwrap(), ID);
    flash.finish().unwrap();

    assert_eq!(chip.pin_registers(), before, "every register is put back");
    assert_eq!(chip.flash.commands.len(), 1, "the flash is selected once, never while the pins switch");
    assert_eq!(chip.resets, 1);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// **AN S31 SESSION DRIVES EACH PIN THROUGH ITS OWN GROUP's REGISTERS, AND NEVER TOUCHES THE PAD
/// THAT POWERS THE FLASH.** Chip select (GPIO26) and the clock (GPIO31) go through the first group's
/// set and clear registers, data in (GPIO32) through the second's, bit 0; the outputs' selection is
/// 256 with its enable from the enable register (bit 10), data out's 256; and nothing is written to
/// GPIO29, between the flash's pads, in the IO MUX, in its output selection, or in a group register.
#[test]
fn an_s31_session_drives_each_pin_through_its_groups_registers_and_never_the_pad_that_powers_the_flash() {
    let mut chip = Model::s31();
    chip.recording = true;
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_S31, &s31_flash(s31_window())).unwrap();
    assert_eq!(flash.read_identification().unwrap(), ID);
    flash.finish().unwrap();
    let writes = chip.pin_writes.clone();

    let (out_set, out_clear, out1_set, out1_clear) = (S31_GPIO + 0x08, S31_GPIO + 0x0C, S31_GPIO + 0x14, S31_GPIO + 0x18);
    let (enable_set, enable_clear, enable1_set) = (S31_GPIO + 0x38, S31_GPIO + 0x3C, S31_GPIO + 0x44);
    let out_sel_register = |pin: u32| S31_GPIO + 0x0AF4 + 4 * pin;
    let selected = writes.iter().position(|write| *write == (out_clear, 1 << 26)).expect("chip select falls");
    let deselected = selected + writes[selected..].iter().position(|write| *write == (out_set, 1 << 26)).expect("and rises");
    let data_in: Vec<(u32, u32)> =
        writes[selected..deselected].iter().filter(|(address, _)| [out1_set, out1_clear].contains(address)).copied().collect();
    let command: Vec<(u32, u32)> =
        (0..8).rev().map(|index| (if READ_IDENTIFICATION >> index & 1 == 1 { out1_set } else { out1_clear }, 1)).collect();
    assert_eq!(data_in, command, "Read Identification goes out on data in, the second group's bit 0");
    assert!(writes[selected..deselected].contains(&(out_set, 1 << 31)), "the clock rises in the first group");
    assert!(writes[selected..deselected].contains(&(out_clear, 1 << 31)), "and falls");
    for pin in [26, 28, 30, 31, 32] {
        assert!(writes.contains(&(out_sel_register(pin), 0x100 | (1 << 10))), "GPIO{pin}'s output selection");
    }
    assert!(writes.contains(&(out_sel_register(27), 0x100)), "data out's");
    assert!(writes.contains(&(enable_clear, 1 << 27)), "data out's enable cleared");
    assert!(writes.contains(&(enable_set, (1 << 26) | (1 << 28) | (1 << 30) | (1 << 31))), "the first group's outputs enabled");
    assert!(writes.contains(&(enable1_set, 1)), "data in enabled in the second group");
    for pin in [26, 27, 28, 30, 31, 32] {
        assert!(writes.iter().any(|(address, _)| *address == S31_IO_MUX + 4 * pin), "GPIO{pin}'s IO MUX register at the base + 4n");
    }
    let power = u32::from(S31_VDD_SPI);
    let first_group = [S31_GPIO + 0x04, out_set, out_clear, S31_GPIO + 0x34, enable_set, enable_clear];
    let touched: Vec<&(u32, u32)> = writes
        .iter()
        .filter(|(address, value)| {
            *address == S31_IO_MUX + 4 * power
                || *address == out_sel_register(power)
                || (first_group.contains(address) && value >> power & 1 == 1)
        })
        .collect();
    assert!(touched.is_empty(), "GPIO{power} written: {touched:#010x?}");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// **AN S31 SESSION PUTS BACK WHAT THE FIRMWARE LEFT IN BOTH GROUPS, AND CHANGES NO OTHER PAD.** The
/// firmware left data in's output and enable set in the second group and the clock's output set in
/// the first, a pad's output and enable set in each group that is not the flash's, one pin's output
/// selection and another's IO MUX register changed. Each group's put-back writes only its own pins'
/// bits.
#[test]
fn an_s31_session_puts_back_what_the_firmware_left_in_both_groups_and_changes_no_other_pad() {
    let mut chip = Model::s31();
    chip.reset_clears_pins = false;
    chip.out = (1 << 32) | (1 << 31) | (1 << 5) | (1 << 40);
    chip.enable = (1 << 32) | (1 << 5) | (1 << 40);
    chip.out_sel[28] = 0x0045;
    chip.io_mux[30] = 0x1B00;
    let before = chip.pin_registers();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_S31, &s31_flash(s31_window())).unwrap();
    assert_eq!(flash.read_identification().unwrap(), ID);
    flash.finish().unwrap();

    assert_eq!(chip.pin_registers(), before, "every register is put back");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// **AN OUTPUT THAT DOES NOT GO BACK IS REPORTED**: the session reads its group's output register
/// back after it puts the outputs back, and names the register with the bits saved and the bits
/// read. The switch sets write protect's output high, and the model's clear register does not clear
/// it.
#[test]
fn an_output_that_does_not_go_back_is_reported() {
    let mut chip = C6::new();
    chip.out_sticks = Some(26);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.read_identification().unwrap(), ID);
    assert_eq!(flash.finish(), Err(FlashError::NotRestored { address: GPIO + 0x0004, saved: 0, read: 1 << 26 }));
}

/// **A FLASH PIN PAST THE LAYOUT's GROUPS IS REFUSED BY NAME BEFORE THE RESET**: no register the
/// chip table gives reaches it, so nothing is reset, read or written.
#[test]
fn a_flash_pin_past_the_layouts_groups_is_refused_before_the_reset() {
    let mut chip = Model::s31();
    chip.recording = true;
    let pins = FlashPins { d: 64, ..S31_FLASH_PINS };
    let flash = JtagFlash { pins, routine_ram: lamella_esp_chip::Span { base: S31_RAM_BASE, len: RAM_LEN } };
    assert_eq!(SpiFlash::attach(&mut chip, &ESP32_S31, &flash).err(), Some(FlashError::PinPastGroups(64)));
    assert_eq!(transfer_routine(&pins), Err(FlashError::PinPastGroups(64)));
    assert_eq!(PinState::read(&mut chip, &pins), Err(FlashError::PinPastGroups(64)));
    assert_eq!(chip.resets, 0);
    assert!(chip.pin_writes.is_empty());
    assert!(FlashError::PinPastGroups(64).to_string().contains("GPIO64"));
}

#[test]
fn the_routines_fit_between_their_neighbours() {
    let transfer = transfer_routine(&ESP32_C6_FLASH_PINS).unwrap();
    let program = page_program_routine().unwrap();
    assert!(transfer.len() * 4 <= (PROGRAM_ROUTINE - ROUTINE) as usize, "{} words", transfer.len());
    assert!(program.len() * 4 <= (TRAP - PROGRAM_ROUTINE) as usize, "{} words", program.len());
}

#[test]
fn a_read_crosses_its_chunks_and_matches_the_flash() {
    let mut chip = C6::new();
    let small = RamWindow { base: RAM_BASE, len: MIN_WINDOW };
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(small)).unwrap();
    let chunk = flash.read_chunk();
    let mut bytes = vec![0u8; 2 * chunk + 3];
    flash.read(0x01_2345, &mut bytes).unwrap();
    flash.finish().unwrap();

    assert_eq!(bytes, chip.flash.memory[0x01_2345..0x01_2345 + bytes.len()]);
    let starts: Vec<&[u8]> = chip.flash.commands.iter().map(|bytes| &bytes[..4]).collect();
    let second = 0x01_2345 + chunk as u32;
    let third = second + chunk as u32;
    assert_eq!(
        starts,
        [
            &[READ_DATA, 0x01, 0x23, 0x45][..],
            &[READ_DATA, (second >> 16) as u8, (second >> 8) as u8, second as u8],
            &[READ_DATA, (third >> 16) as u8, (third >> 8) as u8, third as u8]
        ],
        "one command a chunk, each from where the last ended"
    );
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn the_discoverable_parameters_follow_their_dummy_byte() {
    let mut chip = C6::new();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    let mut whole = [0u8; 256];
    flash.read_sfdp(0, &mut whole).unwrap();
    let mut tail = [0u8; 16];
    flash.read_sfdp(0x7C, &mut tail).unwrap();
    flash.finish().unwrap();
    assert_eq!(whole, chip.flash.sfdp);
    assert_eq!(tail[..4], chip.flash.sfdp[0x7C..0x80]);
    assert_eq!(tail[4..], [0xFF; 12]);
    assert_eq!(chip.flash.commands[1][..5], [READ_SFDP, 0, 0, 0x7C, 0]);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_read_past_a_three_byte_address_is_refused_before_it_starts() {
    let mut chip = C6::new();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    let mut bytes = [0u8; 2];
    assert_eq!(flash.read(0xFF_FFFF, &mut bytes), Err(FlashError::PastAddressRange));
    flash.finish().unwrap();
    assert!(chip.flash.commands.is_empty());
}

#[test]
fn a_chip_whose_flash_pins_do_not_switch_is_refused_and_left_as_it_was() {
    let mut chip = C6::new();
    chip.in_package = true;
    let before = chip.pin_registers();
    let refused = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).err();
    assert_eq!(refused, Some(FlashError::PinRefused { pin: 24, read: 0x0B00 }));
    assert_eq!(chip.pin_registers(), before);
    assert!(chip.flash.commands.is_empty(), "nothing was clocked");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// A chip whose reset leaves the pins as the firmware set them, some of them far from their reset
/// values: no pull-up on chip select, the data output's input disabled, a peripheral on write
/// protect, and pins of other use beside them.
fn chip_with_firmware_pins() -> C6 {
    let mut chip = C6::new();
    chip.reset_clears_pins = false;
    chip.io_mux[24] = 0x0A00;
    chip.io_mux[25] = 0x0800;
    chip.io_mux[29] = 0x0B00 | (1 << 15);
    chip.out_sel[26] = 0x0045;
    chip.out = (1 << 30) | (1 << 5);
    chip.enable = (1 << 28) | (1 << 5);
    chip
}

#[test]
fn the_session_puts_back_what_the_firmware_left() {
    let mut chip = chip_with_firmware_pins();
    let before = chip.pin_registers();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.read_identification().unwrap(), ID);
    flash.finish().unwrap();
    assert_eq!(chip.pin_registers(), before);
    assert_eq!(chip.flash.commands.len(), 1);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_register_that_does_not_go_back_is_reported() {
    let mut chip = C6::new();
    chip.io_mux_sticks = Some(29);
    let flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(
        flash.finish(),
        Err(FlashError::NotRestored { address: IO_MUX + 4 + 4 * 29, saved: 0x0B00, read: 0x1B00 })
    );
}

#[test]
fn a_session_dropped_without_finishing_still_puts_the_pins_back() {
    let mut chip = chip_with_firmware_pins();
    let before = chip.pin_registers();
    {
        let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
        assert_eq!(flash.read_identification().unwrap(), ID);
    }
    assert_eq!(chip.pin_registers(), before);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_reset_that_leaves_the_hart_elsewhere_is_refused_before_a_pin_changes() {
    let mut chip = C6::new();
    chip.reset_pc = 0x4200_0000;
    let before = chip.pin_registers();
    let refused = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).err();
    assert_eq!(refused, Some(FlashError::NotAtResetVector(0x4200_0000)));
    assert_eq!(chip.pin_registers(), before);
}

#[test]
fn a_ram_window_that_cannot_hold_the_session_is_refused_before_the_reset() {
    let mut chip = C6::new();
    for (window, why) in [
        (RamWindow { base: RAM_BASE + 2, len: RAM_LEN }, "the RAM window must be word-aligned"),
        (RamWindow { base: RAM_BASE, len: MIN_WINDOW - 4 }, "the RAM window is too small for the routine and its buffers"),
        (RamWindow { base: 0xFFFF_FC00, len: MIN_WINDOW }, "the RAM window runs past the end of the address space"),
    ] {
        assert_eq!(SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window)).err(), Some(FlashError::RamWindow(why)));
    }
    assert_eq!(chip.resets, 0);
}

#[test]
fn a_command_longer_than_its_buffers_is_refused_without_selecting_the_flash() {
    let mut chip = C6::new();
    let small = RamWindow { base: RAM_BASE, len: MIN_WINDOW };
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(small)).unwrap();
    let capacity = flash.rx_capacity();
    assert_eq!(
        flash.transfer(&[0; TX_CAPACITY + 1], &mut []),
        Err(FlashError::TooLong { asked: TX_CAPACITY + 1, capacity: TX_CAPACITY })
    );
    assert_eq!(flash.transfer(&[], &mut vec![0; capacity + 1]), Err(FlashError::TooLong { asked: capacity + 1, capacity }));
    flash.finish().unwrap();
    assert!(chip.flash.commands.is_empty());
}

/// A chip whose firmware left its watchdogs counting and locked, as a CPU reset leaves them: both
/// main ones and the RTC one enabled, the super one not feeding itself.
fn chip_with_watchdogs_running() -> C6 {
    let mut chip = C6::new();
    chip.timg = [(0xB81F_8000, 0xB81F_8000, 0); 2];
    chip.rtc_wdt = [0xC007_EA00, 0, 0x12C0_0000, 0];
    chip
}

#[test]
fn a_long_session_stops_the_watchdogs_and_starts_them_again_as_found() {
    let mut chip = chip_with_watchdogs_running();
    let before = chip.watchdog_registers();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.watchdogs_saved().groups.map(|group| group.main), [Some((0xB81F_8000, 0)); 2]);
    let mut bytes = vec![0u8; 0x2000];
    flash.read(0, &mut bytes).unwrap();
    flash.finish().unwrap();
    assert!(!chip.watchdog_fired, "no watchdog ran out during the session");
    assert_eq!(bytes, chip.flash.memory[..0x2000]);
    assert_eq!(chip.watchdog_registers(), before, "every watchdog register is put back, its lock too");
    assert_eq!(chip.running(), [true; 4], "and every watchdog counts again");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn the_model_watchdog_resets_a_session_that_leaves_it_counting() {
    let mut chip = chip_with_watchdogs_running();
    chip.reset_and_halt().unwrap();
    for _ in 0..=WATCHDOG_TICKS {
        chip.read_word(GPIO + 0x0004).unwrap();
    }
    assert!(chip.watchdog_fired);
}

/// `len` bytes of the model flash from `offset`, as the words RAM holds them.
fn flash_words(chip: &C6, offset: usize, len: usize) -> Vec<u32> {
    chip.flash.memory[offset..offset + len].chunks(4).map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]])).collect()
}

#[test]
fn a_host_reading_the_buffer_the_model_routine_fills_sees_new_bytes_if_slower_and_old_bytes_if_faster() {
    for steps in [FAST, SLOW] {
        let mut chip = C6::new();
        chip.steps_per_access = steps;
        let len = 0x2000;
        let old: Vec<u32> = (0..len as u32 / 4).map(|index| index ^ 0xDEAD_0000).collect();
        let flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
        flash.target.write_words(RAM_BASE + RX, &old).unwrap();
        flash.target.write_word(RAM_BASE + TX, u32::from(READ_DATA)).unwrap();
        let frame = CallFrame::new(RAM_BASE + STACK_TOP, RAM_BASE + TRAP);
        let arguments = [RAM_BASE + TX, 4, RAM_BASE + RX, len as u32];
        flash.target.start_call(RAM_BASE + ROUTINE, &arguments, &frame).unwrap();
        let mut seen = vec![0u32; len / 4];
        flash.target.read_words_into(RAM_BASE + RX, &mut seen).unwrap();
        assert_eq!(flash.target.finish_call().unwrap(), 4 + len as u32);
        let mut filled = vec![0u32; len / 4];
        flash.target.read_words_into(RAM_BASE + RX, &mut filled).unwrap();
        flash.finish().unwrap();

        let new = flash_words(&chip, 0, len);
        assert_eq!(filled, new, "once the call returned, the buffer holds what the flash sent");
        if steps == FAST {
            assert_ne!(seen, old, "the routine overtook the host: what it read was no longer the buffer as it was");
        } else {
            assert_ne!(seen, new, "the host outran the routine: what it read was not yet what the flash sent");
        }
        assert!(chip.accesses_in_flight >= (len / 4) as u64);
        assert!(chip.violations.is_empty(), "{steps} steps an access: {:?}", chip.violations);
    }
}

#[test]
fn a_command_sends_every_byte_it_is_given_most_significant_bit_first() {
    let mut chip = C6::new();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    let sent: Vec<u8> = (0..=255).chain([0x80, 0x01, 0x5A]).collect();
    flash.transfer(&sent, &mut []).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.commands, [sent]);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// The first byte of each command the flash received, in order.
fn opcodes(chip: &C6) -> Vec<u8> {
    chip.flash.commands.iter().map(|bytes| bytes[0]).collect()
}

/// Bytes unlike erased flash and unlike each other from page to page, 00h and FFh among them.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index.wrapping_mul(7) + (index >> 8)) as u8 ^ 0xA5).collect()
}

#[test]
fn the_status_registers_read_as_the_flash_holds_them_and_show_write_enable() {
    let mut chip = C6::new();
    chip.flash.status = [0x1C, 0x02, 0x60];
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    let status = flash.read_status().unwrap();
    flash.write_enable().unwrap();
    let enabled = flash.read_status().unwrap();
    flash.finish().unwrap();
    assert_eq!(status, [0x1C, 0x02, 0x60]);
    assert_eq!(enabled, [0x1C | STATUS_WEL, 0x02, 0x60], "the Write Enable Latch shows in Status Register-1");
    assert_eq!(
        opcodes(&chip),
        [READ_STATUS_1, READ_STATUS_2, READ_STATUS_3, WRITE_ENABLE, READ_STATUS_1, READ_STATUS_1, READ_STATUS_2, READ_STATUS_3]
    );
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_sector_erase_is_enabled_first_then_waited_for_and_erases_its_sector_alone() {
    let mut chip = C6::new();
    let before = chip.flash.memory.clone();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase_sector(0x3000).unwrap();
    flash.finish().unwrap();
    assert!(chip.flash.memory[0x3000..0x4000].iter().all(|byte| *byte == 0xFF), "the sector is erased");
    assert_eq!(chip.flash.memory[..0x3000], before[..0x3000], "and nothing before it");
    assert_eq!(chip.flash.memory[0x4000..], before[0x4000..], "nor after it");
    let opcodes = opcodes(&chip);
    assert_eq!(opcodes[..2], [READ_STATUS_1, READ_SFDP], "the session's limits, read first");
    assert_eq!(opcodes[2..5], [WRITE_ENABLE, READ_STATUS_1, SECTOR_ERASE]);
    assert_eq!(chip.flash.commands[4], [SECTOR_ERASE, 0x00, 0x30, 0x00]);
    assert!(opcodes.len() > 6, "the flash was polled more than once while it erased");
    assert!(opcodes[5..].iter().all(|opcode| *opcode == READ_STATUS_1), "and given nothing but status reads");
    assert!(!chip.flash.wel);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_program_runs_whole_pages_in_one_call_with_ffh_where_its_data_does_not_reach() {
    let mut chip = C6::new();
    let before = chip.flash.memory.clone();
    let data = pattern(0x220);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase(0x1000, 0x1000).unwrap();
    flash.program(0x10F0, &data).unwrap();
    let mut back = vec![0u8; data.len()];
    flash.read(0x10F0, &mut back).unwrap();
    flash.finish().unwrap();

    assert_eq!(back, data, "the read-back");
    assert_eq!(chip.flash.memory[0x10F0..0x1310], data[..], "the flash itself");
    let erased = chip.flash.memory[0x1000..0x10F0].iter().chain(&chip.flash.memory[0x1310..0x2000]);
    assert!(erased.into_iter().all(|byte| *byte == 0xFF), "the rest of the sector stays erased");
    assert_eq!(chip.flash.memory[..0x1000], before[..0x1000]);
    assert_eq!(chip.flash.memory[0x2000..], before[0x2000..]);
    let expected: Vec<Vec<u8>> = [0x1000u32, 0x1100, 0x1200, 0x1300]
        .into_iter()
        .map(|page| {
            let mut command = vec![PAGE_PROGRAM, (page >> 16) as u8, (page >> 8) as u8, page as u8];
            command.extend(
                (page..page + 0x100).map(|at| if (0x10F0..0x1310).contains(&at) { data[(at - 0x10F0) as usize] } else { 0xFF }),
            );
            command
        })
        .collect();
    let programs: Vec<&Vec<u8>> = chip.flash.commands.iter().filter(|bytes| bytes[0] == PAGE_PROGRAM).collect();
    assert_eq!(programs, expected.iter().collect::<Vec<_>>(), "each page whole from its first byte, FFh where the data does not reach");
    let opcodes = opcodes(&chip);
    for (index, _) in opcodes.iter().enumerate().filter(|(_, opcode)| **opcode == PAGE_PROGRAM) {
        assert_eq!(opcodes[index - 2..index], [WRITE_ENABLE, READ_STATUS_1], "Write Enable and its check before each page");
        assert_eq!(opcodes[index + 1], READ_STATUS_1, "and status reads after it");
    }
    assert_eq!(runs(&chip), 1, "the four pages go in one run");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// How many runs of page programs the session called.
fn runs(chip: &C6) -> usize {
    chip.calls.iter().filter(|address| **address == RAM_BASE + PROGRAM_ROUTINE).count()
}

#[test]
fn a_page_that_would_be_all_ffh_is_left_out_of_a_program() {
    let mut chip = C6::new();
    let mut data = pattern(0x300);
    data[0x100..0x200].fill(0xFF);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase(0x1000, 0x1000).unwrap();
    flash.program(0x1000, &data).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory[0x1000..0x1300], data[..]);
    let pages: Vec<&[u8]> = chip.flash.commands.iter().filter(|bytes| bytes[0] == PAGE_PROGRAM).map(|bytes| &bytes[..4]).collect();
    assert_eq!(pages, [&[PAGE_PROGRAM, 0x00, 0x10, 0x00][..], &[PAGE_PROGRAM, 0x00, 0x12, 0x00]]);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_write_erases_the_sectors_its_bytes_reach_programs_them_and_reads_them_back() {
    let mut chip = C6::new();
    let before = chip.flash.memory.clone();
    let data = pattern(0x1800);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.write(0x2000, &data).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory[0x2000..0x3800], data[..], "the bytes written");
    assert!(chip.flash.memory[0x3800..0x4000].iter().all(|byte| *byte == 0xFF), "the rest of the last sector erased");
    assert_eq!(chip.flash.memory[..0x2000], before[..0x2000], "nothing before the first sector");
    assert_eq!(chip.flash.memory[0x4000..], before[0x4000..], "nor after the last");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_write_names_the_first_byte_that_does_not_read_back_as_written_up_to_its_last() {
    let mut chip = C6::new();
    let data = pattern(0x1800);
    let last = data.len() - 1;
    let stuck = !data[last];
    chip.flash.stuck = Some((0x2000 + last, stuck));
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    let refused = flash.write(0x2000, &data);
    flash.finish().unwrap();
    assert_eq!(refused, Err(FlashError::ReadBack { offset: 0x2000 + last as u32, written: data[last], read: stuck }));
}

#[test]
fn a_write_from_inside_a_sector_is_refused_and_an_empty_one_sends_nothing() {
    let mut chip = C6::new();
    let before = chip.flash.memory.clone();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.write(0x2100, &pattern(0x100)), Err(FlashError::Unaligned { value: 0x2100, boundary: SECTOR_SIZE }));
    assert_eq!(flash.write(0x2000, &[]), Ok(()));
    flash.finish().unwrap();
    assert!(chip.flash.commands.is_empty(), "nothing was sent to the flash");
    assert_eq!(chip.flash.memory, before);
}

/// A RAM window whose runs of page programs hold three pages each.
fn three_page_runs() -> RamWindow {
    RamWindow { base: RAM_BASE, len: RX + RUN_PAGES + 6 * PAGE_COMMAND as u32 }
}

#[test]
fn a_program_longer_than_a_run_holds_goes_in_several_runs() {
    let mut chip = C6::new();
    let data = pattern(0x800);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(three_page_runs())).unwrap();
    assert_eq!(flash.pages_per_run(), 3);
    flash.erase(0x1000, 0x1000).unwrap();
    flash.program(0x1000, &data).unwrap();
    let mut back = vec![0u8; data.len()];
    flash.read(0x1000, &mut back).unwrap();
    flash.finish().unwrap();
    assert_eq!(back, data);
    assert_eq!(runs(&chip), 3, "eight pages in runs of three, three and two");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_page_the_routine_polls_for_as_long_as_it_may_is_waited_for_by_the_host_and_the_run_goes_on() {
    let mut chip = C6::new();
    chip.flash.program_reads = Some(PAGE_POLLS + 3);
    let data = pattern(0x200);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase(0x1000, 0x1000).unwrap();
    flash.program(0x1000, &data).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory[0x1000..0x1200], data[..]);
    assert_eq!(runs(&chip), 2, "each page handed to the host, and the run called again for the next");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_page_handed_to_the_host_leaves_the_runs_after_it_their_write_enable() {
    let mut chip = C6::new();
    chip.flash.program_reads = Some(PAGE_POLLS + 3);
    let data = pattern(0x800);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(three_page_runs())).unwrap();
    flash.erase(0x1000, 0x1000).unwrap();
    flash.program(0x1000, &data).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory[0x1000..0x1800], data[..]);
    assert_eq!(runs(&chip), 8, "each page handed to the host, and its run called again for the next, in this run or the next");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_read_fetches_each_half_of_its_buffer_while_the_routine_fills_the_other_and_matches_the_flash() {
    for steps in [FAST, SLOW] {
        let mut chip = C6::new();
        chip.steps_per_access = steps;
        let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(RamWindow { base: RAM_BASE, len: RX + 0x1000 })).unwrap();
        let chunk = flash.read_chunk();
        let mut bytes = vec![0u8; 5 * chunk + 3];
        flash.read(0x01_2345, &mut bytes).unwrap();
        flash.finish().unwrap();
        assert_eq!(bytes, chip.flash.memory[0x01_2345..0x01_2345 + bytes.len()], "{steps} steps an access");
        assert_eq!(chip.background_calls, 6, "one Read Data a chunk, each left to run while the host works");
        assert!(
            chip.accesses_in_flight >= (5 * chunk / 4) as u64,
            "every chunk but the last fetched while the routine filled the next: {} accesses",
            chip.accesses_in_flight
        );
        assert_eq!(chunk, 0x800, "a chunk is half the buffer");
        assert!(chip.violations.is_empty(), "{:?}", chip.violations);
    }
}

#[test]
fn a_program_stages_each_run_while_the_routine_programs_the_run_before() {
    for steps in [FAST, SLOW] {
        let mut chip = C6::new();
        chip.steps_per_access = steps;
        let data = pattern(0x800);
        let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(three_page_runs())).unwrap();
        flash.erase(0x1000, 0x1000).unwrap();
        let before = flash.target.accesses_in_flight;
        flash.program(0x1000, &data).unwrap();
        let staged = flash.target.accesses_in_flight - before;
        let mut back = vec![0u8; data.len()];
        flash.read(0x1000, &mut back).unwrap();
        flash.finish().unwrap();
        assert_eq!(back, data, "{steps} steps an access");
        assert!(
            staged >= 5 * PAGE_COMMAND as u64 / 4,
            "runs two and three, five pages, staged while the run before each was programmed: {staged} accesses"
        );
        assert_eq!(runs(&chip), 3, "eight pages in runs of three, three and two");
        assert!(chip.violations.is_empty(), "{:?}", chip.violations);
    }
}

#[test]
fn a_target_that_reaches_memory_only_with_the_hart_halted_reads_and_programs_one_step_after_another() {
    let mut chip = C6::new();
    chip.memory_while_running = false;
    let data = pattern(0x800);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(three_page_runs())).unwrap();
    flash.erase(0x1000, 0x1000).unwrap();
    flash.program(0x1000, &data).unwrap();
    let mut back = vec![0u8; data.len()];
    flash.read(0x1000, &mut back).unwrap();
    flash.finish().unwrap();
    assert_eq!(back, data);
    assert_eq!(runs(&chip), 3, "the same runs");
    assert_eq!((chip.background_calls, chip.accesses_in_flight), (0, 0), "every call waited for, and nothing done beside one");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_read_that_fails_beside_the_running_routine_waits_for_the_routine_before_it_reports() {
    let mut chip = C6::new();
    chip.fail_read_in_flight = true;
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(RamWindow { base: RAM_BASE, len: RX + 0x1000 })).unwrap();
    let mut bytes = vec![0u8; 0x1800];
    let result = flash.read(0, &mut bytes);
    assert!(matches!(result, Err(FlashError::Probe(ProbeError::Transport(_)))), "{result:?}");
    assert!(flash.target.in_flight.is_none(), "the call was finished, so the hart is halted again");
    flash.finish().unwrap();
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_page_the_flash_never_finishes_is_reported_still_busy() {
    let mut chip = C6::new();
    chip.flash.program_reads = Some(u32::MAX);
    chip.flash.finishes = false;
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(
        flash.program(0x1000, &pattern(0x100)),
        Err(FlashError::StillBusy { status: STATUS_BUSY | STATUS_WEL, limit: PAGE_PROGRAM_TIME })
    );
    flash.finish().unwrap();
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_page_the_flash_does_not_carry_out_stops_the_run_there() {
    let mut chip = C6::new();
    chip.flash.protected = Some(0x1100..0x1200);
    let before = chip.flash.memory.clone();
    let data = pattern(0x300);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.program(0x1000, &data), Err(FlashError::Ignored { command: PAGE_PROGRAM, status: STATUS_WEL }));
    flash.finish().unwrap();
    let anded: Vec<u8> = before[0x1000..0x1100].iter().zip(&data).map(|(old, new)| old & new).collect();
    assert_eq!(chip.flash.memory[0x1000..0x1100], anded[..], "the page before it is programmed");
    assert_eq!(chip.flash.memory[0x1100..], before[0x1100..], "it and the pages after it are untouched");
    assert_eq!(opcodes(&chip).iter().filter(|opcode| **opcode == PAGE_PROGRAM).count(), 2, "no page program after it");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_write_enable_the_flash_does_not_take_stops_a_run_before_its_first_page() {
    let mut chip = C6::new();
    chip.flash.ignores_write_enable = true;
    let before = chip.flash.memory.clone();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.program(0x1000, &pattern(0x200)), Err(FlashError::WriteNotEnabled { status: 0 }));
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory, before);
    assert!(!opcodes(&chip).contains(&PAGE_PROGRAM));
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_flash_that_shows_busy_only_some_status_reads_after_it_begins_is_still_waited_for() {
    let mut chip = C6::new();
    chip.flash.busy_shows_after = 3;
    let data = pattern(0x300);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase(0x1_0000, 0x1_0000).unwrap();
    flash.erase_sector(0x1000).unwrap();
    flash.program(0x1000, &data).unwrap();
    flash.program_page(0x1400, &data[..0x40]).unwrap();
    let mut back = vec![0u8; data.len()];
    flash.read(0x1000, &mut back).unwrap();
    flash.finish().unwrap();
    assert_eq!(back, data, "the run of page programs");
    assert_eq!(chip.flash.memory[0x1400..0x1440], data[..0x40], "the single page program");
    assert!(chip.flash.memory[0x1_0000..].iter().all(|byte| *byte == 0xFF), "the block erase");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// A host whose thread is away past a page program's maximum time, between two of its status
/// reads, finds the page done when it comes back, as it would find a real flash's: the page the
/// routine handed it is waited for, not reported still busy.
#[test]
fn a_host_away_past_a_page_program_s_time_finds_the_page_it_was_handed_done() {
    let mut chip = C6::new();
    chip.flash.program_reads = Some(PAGE_POLLS + 3);
    chip.flash.pause_after_read = Some((PAGE_POLLS + 1, PAGE_PROGRAM_TIME * 2));
    let data = pattern(0x200);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase(0x1000, 0x1000).unwrap();
    flash.program(0x1000, &data).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory[0x1000..0x1200], data[..]);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// What a routine sees does not depend on how fast the model runs it: a routine slowed past a page
/// program's maximum time within its own polls still polls for as long as it may, and hands each
/// page to the host.
#[test]
fn a_routine_slowed_within_its_own_polls_still_hands_each_page_to_the_host() {
    let mut chip = C6::new();
    chip.flash.program_reads = Some(PAGE_POLLS + 3);
    chip.flash.pause_after_read = Some((PAGE_POLLS / 2, PAGE_PROGRAM_TIME * 2));
    let data = pattern(0x200);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase(0x1000, 0x1000).unwrap();
    flash.program(0x1000, &data).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory[0x1000..0x1200], data[..]);
    assert_eq!(runs(&chip), 2, "each page handed to the host, and the run called again for the next");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// The same while a flash that shows BUSY only some status reads after a page program begins
/// still shows its latch alone: the host, away past the page program's maximum time, finds the
/// page done, not ignored.
#[test]
fn a_host_away_while_the_flash_shows_its_latch_alone_finds_the_page_done() {
    let mut chip = C6::new();
    chip.flash.busy_shows_after = 3;
    chip.flash.pause_after_read = Some((1, PAGE_PROGRAM_TIME * 2));
    let data = pattern(0x40);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase_sector(0x1000).unwrap();
    flash.program_page(0x1400, &data).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory[0x1400..0x1440], data[..]);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn an_erase_takes_each_whole_block_by_one_block_erase_and_the_rest_by_sector_erases() {
    let mut chip = C6::new();
    let before = chip.flash.memory.clone();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase(0xE000, 0x1_2000).unwrap();
    flash.finish().unwrap();
    assert!(chip.flash.memory[0xE000..0x2_0000].iter().all(|byte| *byte == 0xFF));
    assert_eq!(chip.flash.memory[..0xE000], before[..0xE000]);
    let erases: Vec<&Vec<u8>> = chip.flash.commands.iter().filter(|bytes| matches!(bytes[0], SECTOR_ERASE | BLOCK_ERASE)).collect();
    assert_eq!(
        erases,
        [&vec![SECTOR_ERASE, 0x00, 0xE0, 0x00], &vec![SECTOR_ERASE, 0x00, 0xF0, 0x00], &vec![BLOCK_ERASE, 0x01, 0x00, 0x00]]
    );
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_write_off_its_boundaries_is_refused_before_anything_is_sent() {
    let mut chip = C6::new();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.program_page(0x10F0, &[0; 0x11]), Err(FlashError::PageBounds { offset: 0x10F0, len: 0x11 }));
    assert_eq!(flash.program_page(0x1000, &[0; 0x101]), Err(FlashError::PageBounds { offset: 0x1000, len: 0x101 }));
    assert_eq!(flash.program_page(0x1000, &[]), Err(FlashError::PageBounds { offset: 0x1000, len: 0 }));
    assert_eq!(flash.erase_sector(0x1800), Err(FlashError::Unaligned { value: 0x1800, boundary: SECTOR_SIZE }));
    assert_eq!(flash.erase(0x1800, 0x1000), Err(FlashError::Unaligned { value: 0x1800, boundary: SECTOR_SIZE }));
    assert_eq!(flash.erase(0x1000, 0x800), Err(FlashError::Unaligned { value: 0x800, boundary: SECTOR_SIZE }));
    assert_eq!(flash.erase_sector(0x100_0000), Err(FlashError::PastAddressRange));
    assert_eq!(flash.erase(0xFF_F000, 0x2000), Err(FlashError::PastAddressRange));
    assert_eq!(flash.program(0xFF_FFFF, &[0; 2]), Err(FlashError::PastAddressRange));
    assert_eq!(flash.erase_block(0x1000), Err(FlashError::Unaligned { value: 0x1000, boundary: BLOCK_SIZE }));
    assert_eq!(flash.erase_block(0x100_0000), Err(FlashError::PastAddressRange));
    flash.finish().unwrap();
    assert!(chip.flash.commands.is_empty(), "nothing was sent");
}

#[test]
fn an_erase_or_a_program_the_flash_does_not_carry_out_is_reported() {
    let mut chip = C6::new();
    chip.flash.protected = Some(0x1_0000..0x2_0000);
    let before = chip.flash.memory.clone();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.erase_sector(0x1_F000), Err(FlashError::Ignored { command: SECTOR_ERASE, status: STATUS_WEL }));
    assert_eq!(flash.program_page(0x1_F000, &[0; 4]), Err(FlashError::Ignored { command: PAGE_PROGRAM, status: STATUS_WEL }));
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory, before);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_write_enable_the_flash_does_not_take_is_reported_and_nothing_is_erased() {
    let mut chip = C6::new();
    chip.flash.ignores_write_enable = true;
    let before = chip.flash.memory.clone();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.erase_sector(0x3000), Err(FlashError::WriteNotEnabled { status: 0 }));
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory, before);
    assert_eq!(opcodes(&chip), [READ_STATUS_1, READ_SFDP, WRITE_ENABLE, READ_STATUS_1], "no erase was sent");
}

#[test]
fn a_flash_busy_from_before_the_session_is_waited_for_and_given_up_on_with_nothing_sent_but_status_reads() {
    let mut chip = C6::new();
    chip.flash.busy = u64::MAX;
    let before = chip.flash.memory.clone();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    assert_eq!(flash.erase_sector(0x3000), Err(FlashError::StillBusy { status: STATUS_BUSY, limit: SECTOR_ERASE_TIME }));
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory, before);
    let opcodes = opcodes(&chip);
    assert!(opcodes.iter().all(|opcode| *opcode == READ_STATUS_1), "no SFDP read, Write Enable or erase: {opcodes:02x?}");
}

#[test]
fn waiting_on_a_flash_that_stays_busy_ends_once_a_read_begun_past_the_limit_finds_it_busy() {
    let mut chip = C6::new();
    chip.flash.busy = u64::MAX;
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    let limit = Duration::from_millis(5);
    let started = Instant::now();
    assert_eq!(flash.wait_ready(limit), Err(FlashError::StillBusy { status: STATUS_BUSY, limit }));
    assert!(started.elapsed() > limit);
    flash.finish().unwrap();
    let opcodes = opcodes(&chip);
    assert!(opcodes.len() > 1 && opcodes.iter().all(|opcode| *opcode == READ_STATUS_1), "{opcodes:02x?}");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn the_model_flash_takes_nothing_but_status_reads_while_busy() {
    let mut chip = C6::new();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.write_enable().unwrap();
    flash.transfer(&[SECTOR_ERASE, 0x00, 0x30, 0x00], &mut []).unwrap();
    let mut id = [0u8; 3];
    flash.transfer(&[READ_IDENTIFICATION], &mut id).unwrap();
    flash.finish().unwrap();
    assert_eq!(id, [0xFF; 3], "a busy flash does not answer");
    assert_eq!(chip.violations, ["command 0x9f sent while the flash is busy"]);
}

#[test]
fn the_model_flash_wraps_a_page_program_within_its_page() {
    let mut chip = C6::new();
    let data = pattern(0x10);
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase(0x1000, 0x1000).unwrap();
    flash.write_enable().unwrap();
    let mut sent = vec![PAGE_PROGRAM, 0x00, 0x10, 0xF8];
    sent.extend_from_slice(&data);
    flash.transfer(&sent, &mut []).unwrap();
    flash.wait_ready(Duration::from_secs(1)).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory[0x10F8..0x1100], data[..8]);
    assert_eq!(chip.flash.memory[0x1000..0x1008], data[8..], "the page's start takes the bytes past its end");
    assert!(chip.flash.memory[0x1100..0x2000].iter().all(|byte| *byte == 0xFF), "the next page is untouched");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// A chip a core reset has just reset: each timer group's watchdog configuration at its reset value,
/// with flash boot protection on, and its write protection at its reset value, the key, so unlocked
/// (Registers 14.10 and 14.17). The RTC watchdog and the super watchdog are as before, since a core
/// reset does not reach them.
fn chip_after_a_core_reset() -> C6 {
    let mut chip = C6::new();
    chip.timg = [(0x0004_C000, 0x0004_C000, KEY); 2];
    chip
}

#[test]
fn the_flash_boot_protection_a_core_reset_turns_on_is_stopped_with_the_watchdogs_and_put_back_as_found() {
    let mut chip = chip_after_a_core_reset();
    assert_eq!(chip.running(), [true, true, false, false], "the model counts a watchdog with the protection on");
    let found = chip.watchdog_registers();
    let mut held = watchdog::Held::new(crate::watchdog::ESP32_C6_WATCHDOGS);
    held.hold(&mut chip).unwrap();
    assert_eq!(chip.running(), [false; 4], "stopped, the protection with them");
    assert!(chip.timg.iter().all(|(_, in_effect, _)| in_effect & (1 << 14) == 0), "FLASHBOOT_MOD_EN cleared in effect");
    assert_eq!(held.let_go(&mut chip).unwrap(), None, "every register reads back as saved");
    assert_eq!(chip.watchdog_registers(), found, "put back as found: the protection on, the registers unlocked");
    assert!(!chip.watchdog_fired);
}

#[test]
fn held_watchdogs_are_stopped_once_for_a_halt_and_put_back_as_they_were_found() {
    let mut chip = chip_with_watchdogs_running();
    let found = chip.watchdog_registers();
    assert_ne!(chip.running(), [false; 4]);
    let mut held = watchdog::Held::new(crate::watchdog::ESP32_C6_WATCHDOGS);
    held.hold(&mut chip).unwrap();
    assert_eq!(chip.running(), [false; 4], "every watchdog stopped, the super watchdog feeding itself");
    let saved = *held.saved().unwrap();
    held.hold(&mut chip).unwrap();
    assert_eq!(*held.saved().unwrap(), saved);
    assert_eq!(held.let_go(&mut chip).unwrap(), None, "every register reads back as saved");
    assert_eq!(chip.watchdog_registers(), found);
    assert!(held.saved().is_none());
    assert_eq!(held.let_go(&mut chip).unwrap(), None, "nothing held, nothing written");
    assert_eq!(chip.watchdog_registers(), found);
    assert!(!chip.watchdog_fired);
}

/// Writes as (address, value), in order.
type Writes = Vec<(u32, u32)>;

/// The writes a hold of [`chip_with_watchdogs_running`]'s watchdogs makes, and then the writes that
/// put them back, each as (address, value) in order: each timer group unlocked, its watchdog stopped
/// with its flash boot protection, fed and locked again; the RTC watchdog the same; the super watchdog
/// set to feed itself; then the super watchdog, the RTC watchdog and each group written back as found.
fn c6_hold_writes() -> (Writes, Writes) {
    let (config, lock) = (0xB81F_8000_u32, 0);
    let (rtc_config, swd_config) = (0xC007_EA00_u32, 0x12C0_0000_u32);
    let kept = !((1 << 31) | (1 << 19) | 1);
    let mut stop = Vec::new();
    for base in TIMG {
        let stopped = config & !((1 << 31) | (1 << 14) | (1 << 22));
        stop.extend([(base + 0x64, KEY), (base + 0x48, stopped | (1 << 22)), (base + 0x60, 1), (base + 0x64, lock)]);
    }
    stop.extend([
        (RTC_WDT + 0x18, KEY),
        (RTC_WDT, rtc_config & !((1 << 31) | (1 << 12))),
        (RTC_WDT + 0x14, 1 << 31),
        (RTC_WDT + 0x18, 0),
        (RTC_WDT + 0x20, KEY),
        (RTC_WDT + 0x1C, (swd_config & kept) | (1 << 18)),
        (RTC_WDT + 0x20, 0),
    ]);
    let mut put_back = vec![
        (RTC_WDT + 0x20, KEY),
        (RTC_WDT + 0x1C, swd_config & kept),
        (RTC_WDT + 0x20, 0),
        (RTC_WDT + 0x18, KEY),
        (RTC_WDT, rtc_config),
        (RTC_WDT + 0x18, 0),
    ];
    for base in TIMG {
        put_back.extend([(base + 0x64, KEY), (base + 0x48, config | (1 << 22)), (base + 0x64, lock)]);
    }
    (stop, put_back)
}

/// **A HOLD OF THE ESP32-C6's WATCHDOGS WRITES WHAT IT WROTE BEFORE IT READ THE TIMER GROUPS' CLOCK AND
/// RESET BITS, IN THE SAME ORDER**: on a C6 whose groups are clocked and out of reset, as they are
/// from reset, those bits only add reads, and no PCR word is written.
#[test]
fn a_c6_hold_makes_the_same_writes_in_the_same_order_with_its_groups_clocked() {
    let mut chip = chip_with_watchdogs_running();
    let found = chip.watchdog_registers();
    let (stop, put_back) = c6_hold_writes();
    let mut held = watchdog::Held::new(crate::watchdog::ESP32_C6_WATCHDOGS);
    held.hold(&mut chip).unwrap();
    assert_eq!(chip.watchdog_writes, stop);
    assert_eq!(chip.running(), [false; 4]);
    chip.watchdog_writes.clear();
    assert_eq!(held.let_go(&mut chip).unwrap(), None);
    assert_eq!(chip.watchdog_writes, put_back);
    assert_eq!(chip.watchdog_registers(), found);
    assert_eq!(chip.pcr, PCR_RESET, "no clock or reset bit changed");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

/// Whether `address` is one of timer group `index`'s registers.
fn in_group(index: usize, address: u32) -> bool {
    address.wrapping_sub(TIMG[index]) < 0x1000
}

/// **A TIMER GROUP WHOSE WATCHDOG's CLOCK IS OFF IS LEFT ALONE**: its watchdog cannot count, so the
/// hold writes nothing to the group and never turns that clock on; the other watchdogs are held and
/// put back as before.
#[test]
fn a_timer_group_whose_watchdog_clock_is_off_is_left_alone() {
    let mut chip = chip_with_watchdogs_running();
    chip.pcr[3] &= !(1 << 22);
    let (found, pcr) = (chip.watchdog_registers(), chip.pcr);
    assert_eq!(chip.running(), [true, false, true, true], "the model counts no watchdog whose clock is off");
    let mut held = watchdog::Held::new(crate::watchdog::ESP32_C6_WATCHDOGS);
    held.hold(&mut chip).unwrap();
    assert_eq!(chip.running(), [false; 4]);
    assert_eq!(held.let_go(&mut chip).unwrap(), None);
    let written: Vec<u32> = chip.watchdog_writes.iter().map(|(address, _)| *address).collect();
    assert!(!written.iter().any(|address| in_group(1, *address)), "nothing written to timer group 1: {written:#x?}");
    assert!(!written.iter().any(|address| PCR_WORDS.contains(address)), "no clock or reset bit written: {written:#x?}");
    assert!(written.iter().any(|address| in_group(0, *address)), "timer group 0 is held as before");
    assert_eq!((chip.watchdog_registers(), chip.pcr), (found, pcr));
    assert!(!chip.watchdog_fired);
}

/// **A TIMER GROUP HELD IN RESET IS LEFT ALONE, AND NEVER LET OUT OF IT**: its watchdog cannot count,
/// and a group let out of reset starts with its flash boot protection on, which counts.
#[test]
fn a_timer_group_held_in_reset_is_left_alone_and_never_let_out_of_it() {
    let mut chip = chip_with_watchdogs_running();
    chip.pcr[0] |= 1 << 1;
    let (found, pcr) = (chip.watchdog_registers(), chip.pcr);
    assert_eq!(chip.running(), [false, true, true, true], "the model counts no watchdog in reset");
    let mut held = watchdog::Held::new(crate::watchdog::ESP32_C6_WATCHDOGS);
    held.hold(&mut chip).unwrap();
    assert_eq!(chip.running(), [false; 4]);
    assert_eq!(held.let_go(&mut chip).unwrap(), None);
    let written: Vec<u32> = chip.watchdog_writes.iter().map(|(address, _)| *address).collect();
    assert!(!written.iter().any(|address| in_group(0, *address)), "nothing written to timer group 0: {written:#x?}");
    assert!(!written.iter().any(|address| PCR_WORDS.contains(address)), "no clock or reset bit written: {written:#x?}");
    assert_eq!((chip.watchdog_registers(), chip.pcr), (found, pcr));
    assert!(!chip.watchdog_fired);
}

/// **A TIMER GROUP WHOSE WATCHDOG COUNTS WHILE ITS REGISTERS ARE NOT CLOCKED IS CLOCKED, HELD, AND PUT
/// BACK WITH ITS CLOCK LAST**: the hold sets the registers' clock before it writes the group, so its
/// writes are not dropped and the watchdog stops; the put-back writes the watchdog's registers while
/// the group is still clocked, then the clock word as found. The watchdog's own clock is never set.
#[test]
fn a_timer_group_counting_while_its_registers_are_not_clocked_is_clocked_held_and_put_back_with_its_clock_last() {
    let mut chip = chip_with_watchdogs_running();
    chip.pcr[2] &= !1;
    let (found, pcr) = (chip.watchdog_registers(), chip.pcr);
    assert_eq!(chip.running(), [true; 4], "its watchdog counts with its registers' clock off");
    let mut held = watchdog::Held::new(crate::watchdog::ESP32_C6_WATCHDOGS);
    held.hold(&mut chip).unwrap();
    assert_eq!(chip.running(), [false; 4], "timer group 1's watchdog is stopped too");
    let held_writes = chip.watchdog_writes.len();
    let first_to_group = chip.watchdog_writes.iter().position(|(address, _)| in_group(1, *address)).unwrap();
    assert_eq!(chip.watchdog_writes[..first_to_group].last(), Some(&(PCR_WORDS[2], pcr[2] | 1)), "its registers clocked first");
    assert_eq!(held.let_go(&mut chip).unwrap(), None);
    let put_back = &chip.watchdog_writes[held_writes..];
    let last_to_group = put_back.iter().rposition(|(address, _)| in_group(1, *address)).unwrap();
    let clock_back = put_back.iter().position(|write| *write == (PCR_WORDS[2], pcr[2])).unwrap();
    assert!(clock_back > last_to_group, "the clock word goes back after the group's registers: {put_back:#x?}");
    let clock_writes: Vec<(u32, u32)> = chip.watchdog_writes.iter().filter(|(address, _)| PCR_WORDS.contains(address)).copied().collect();
    assert_eq!(clock_writes, [(PCR_WORDS[2], pcr[2] | 1), (PCR_WORDS[2], pcr[2])], "only the registers' clock, on and back; the watchdog's clock never");
    assert_eq!((chip.watchdog_registers(), chip.pcr), (found, pcr), "everything as found, the registers' clock off again");
    assert_eq!(chip.running(), [true; 4]);
    assert!(!chip.watchdog_fired);
}

/// The first 128 bytes of the SFDP of the flash on the ESP32-S31-Function-CoreBoard-1 (its
/// identification `46 40 18`): the header, three parameter headers, and the basic table of 16
/// dwords at 30h. Its erase types are 4 KiB by 20h, 32 KiB by 52h and 64 KiB by D8h (dwords 8 and
/// 9), with their times in dword 10, and its page program's in dword 11.
const S31_PART_SFDP: [u8; 0x80] = [
    0x53, 0x46, 0x44, 0x50, 0x06, 0x01, 0x02, 0xFF, 0x00, 0x06, 0x01, 0x10, 0x30, 0x00, 0x00, 0xFF, //
    0x46, 0x00, 0x01, 0x04, 0xD0, 0x00, 0x00, 0xFF, 0x84, 0x00, 0x01, 0x02, 0xC0, 0x00, 0x00, 0xFF, //
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, //
    0xE5, 0x20, 0xF9, 0xFF, 0xFF, 0xFF, 0xFF, 0x07, 0x44, 0xEB, 0x08, 0x6B, 0x08, 0x3B, 0x42, 0xBB, //
    0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0xFF, 0xFF, 0xFF, 0x42, 0xEB, 0x0C, 0x20, 0x0F, 0x52, //
    0x10, 0xD8, 0x00, 0xFF, 0x15, 0x32, 0xA5, 0x00, 0x83, 0xA3, 0x13, 0xC4, 0xCC, 0xA1, 0x76, 0x35, //
    0x7A, 0x75, 0x7A, 0x75, 0xF7, 0xB3, 0xD5, 0x5C, 0x19, 0xF6, 0x4D, 0xFF, 0xE9, 0x10, 0xC0, 0x80, //
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, //
];

/// The same 128 bytes of the XM25QH64C on the ESP32-C6-DevKitC-1: its basic table differs from
/// the part above in its density and in dword 11, whose page program maximum is shorter than the
/// part's datasheet gives.
const XM25QH64C_SFDP: [u8; 0x80] = [
    0x53, 0x46, 0x44, 0x50, 0x06, 0x01, 0x02, 0xFF, 0x00, 0x06, 0x01, 0x10, 0x30, 0x00, 0x00, 0xFF, //
    0x20, 0x00, 0x01, 0x04, 0xD0, 0x00, 0x00, 0xFF, 0x84, 0x00, 0x01, 0x02, 0xC0, 0x00, 0x00, 0xFF, //
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, //
    0xE5, 0x20, 0xF9, 0xFF, 0xFF, 0xFF, 0xFF, 0x03, 0x44, 0xEB, 0x08, 0x6B, 0x08, 0x3B, 0x42, 0xBB, //
    0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0xFF, 0xFF, 0xFF, 0x40, 0xEB, 0x0C, 0x20, 0x0F, 0x52, //
    0x10, 0xD8, 0x00, 0xFF, 0x15, 0x32, 0xA5, 0x00, 0x84, 0xA3, 0x13, 0xC2, 0xCC, 0xA1, 0x76, 0x35, //
    0x7A, 0x75, 0x7A, 0x75, 0xF7, 0xB3, 0xD5, 0x5C, 0x19, 0xF6, 0x4D, 0xFF, 0xE9, 0x10, 0xC0, 0x80, //
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, //
];

/// 256 bytes of SFDP as a part answers them from address 0: `first`, then FFh.
fn sfdp_from(first: &[u8]) -> [u8; 256] {
    let mut sfdp = [0xFF; 256];
    sfdp[..first.len()].copy_from_slice(first);
    sfdp
}

#[test]
fn a_parts_sfdp_gives_its_page_program_sector_erase_and_block_erase_maxima() {
    assert_eq!(
        sfdp_maxima(&sfdp_from(&S31_PART_SFDP)),
        [Some(Duration::from_micros(2048)), Some(Duration::from_millis(384)), Some(Duration::from_millis(1920))]
    );
    assert_eq!(
        sfdp_maxima(&sfdp_from(&XM25QH64C_SFDP)),
        [Some(Duration::from_micros(2560)), Some(Duration::from_millis(384)), Some(Duration::from_millis(1920))]
    );
    assert_eq!(sfdp_maxima(&[0xFF; 256]), [None; 3], "no signature, no maxima");
    let mut short = S31_PART_SFDP;
    short[11] = 9;
    assert_eq!(sfdp_maxima(&sfdp_from(&short)), [None; 3], "a basic table of 9 dwords gives no times");
    let mut no_block = S31_PART_SFDP;
    no_block[0x51] = 0xDC;
    assert_eq!(sfdp_maxima(&sfdp_from(&no_block))[2], None, "no 64 KiB erase type by D8h");
}

#[test]
fn each_limit_is_the_longer_of_the_fixed_tables_and_the_parts_sfdp_maximum() {
    let longer = Limits { page_program: PAGE_PROGRAM_TIME, sector_erase: SECTOR_ERASE_TIME, block_erase: Duration::from_millis(1920) };
    assert_eq!(Limits::from_sfdp(&sfdp_from(&S31_PART_SFDP)), longer, "the block erase from SFDP, the rest from the table");
    assert_eq!(
        Limits::from_sfdp(&sfdp_from(&XM25QH64C_SFDP)),
        longer,
        "a page program SFDP gives shorter than the table's is still the table's"
    );
    assert_eq!(Limits::from_sfdp(&[0xFF; 256]), Limits::FIXED);
    assert_eq!(
        Limits::FIXED,
        Limits { page_program: PAGE_PROGRAM_TIME, sector_erase: SECTOR_ERASE_TIME, block_erase: BLOCK_ERASE_TIME }
    );
}

#[test]
fn a_block_erase_a_part_takes_past_the_fixed_limit_is_waited_for_by_its_own_sfdp_maximum() {
    let mut chip = C6::new();
    chip.flash.sfdp[..0x80].copy_from_slice(&S31_PART_SFDP);
    chip.flash.takes = Some((BLOCK_ERASE, BLOCK_ERASE_TIME + Duration::from_millis(80)));
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    let started = Instant::now();
    flash.erase_block(0x1_0000).unwrap();
    assert!(started.elapsed() > BLOCK_ERASE_TIME, "the erase outlasted the fixed limit: {:?}", started.elapsed());
    flash.finish().unwrap();
    assert!(chip.flash.memory[0x1_0000..0x2_0000].iter().all(|byte| *byte == 0xFF), "and the block is erased");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn a_page_program_is_waited_for_by_the_fixed_limit_where_the_parts_sfdp_gives_a_shorter_one() {
    let mut chip = C6::new();
    chip.flash.sfdp[..0x80].copy_from_slice(&XM25QH64C_SFDP);
    chip.flash.takes = Some((PAGE_PROGRAM, Duration::from_micros(2800)));
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase_sector(0x3000).unwrap();
    flash.program_page(0x3000, &[0x5A; 16]).unwrap();
    flash.finish().unwrap();
    assert_eq!(chip.flash.memory[0x3000..0x3010], [0x5A; 16]);
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}

#[test]
fn the_session_reads_the_parts_sfdp_once_before_its_first_erase_or_program() {
    let mut chip = C6::new();
    let mut flash = SpiFlash::attach(&mut chip, &ESP32_C6, &c6_flash(window())).unwrap();
    flash.erase_sector(0x3000).unwrap();
    flash.erase(0x4000, 0x2000).unwrap();
    flash.program_page(0x3000, &[1, 2, 3]).unwrap();
    flash.program(0x4000, &pattern(0x300)).unwrap();
    flash.finish().unwrap();
    let opcodes = opcodes(&chip);
    assert_eq!(opcodes.iter().filter(|opcode| **opcode == READ_SFDP).count(), 1, "{opcodes:02x?}");
    assert_eq!(opcodes[..2], [READ_STATUS_1, READ_SFDP], "once a status read finds the flash idle: {opcodes:02x?}");
    assert_eq!(opcodes[2], WRITE_ENABLE, "and before the first Write Enable: {opcodes:02x?}");
    assert_eq!(chip.flash.commands[1][..5], [READ_SFDP, 0, 0, 0, 0], "from address 0");
    assert!(chip.violations.is_empty(), "{:?}", chip.violations);
}
