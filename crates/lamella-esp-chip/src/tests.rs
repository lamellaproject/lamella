use super::*;

/// A chain's IDCODEs, nearest TDO first.
fn idcodes(chip: &EspChip) -> Vec<u32> {
    chip.chain.iter().map(|tap| tap.idcode).collect()
}

/// **EVERY CHIP IS NAMED ONCE**, by its name and by its JTAG chain: a route that finds its chip by
/// either must find one row.
#[test]
fn every_chip_is_named_once_by_name_and_by_chain() {
    for (index, chip) in CHIPS.iter().enumerate() {
        for other in &CHIPS[index + 1..] {
            assert_ne!(chip.name, other.name, "two rows named {}", chip.name);
            assert_ne!(idcodes(chip), idcodes(other), "{} and {} read one chain", chip.name, other.name);
        }
    }
}

/// **A ROW's DEBUGGED TAP IS ONE OF ITS CHAIN's**, and every TAP has an instruction register.
#[test]
fn every_rows_debugged_tap_is_a_tap_of_its_chain() {
    for chip in CHIPS {
        assert!(usize::from(chip.debug_tap) < chip.chain.len(), "{}", chip.name);
        assert!(chip.chain.iter().all(|tap| tap.ir_len > 0), "{}", chip.name);
    }
}

/// **A CHIP IS FOUND BY ITS WHOLE CHAIN, IN ORDER, AND NOTHING ELSE**: the ESP32-C6 by its one TAP and
/// the ESP32-S31 by its two, each TAP's IDCODE in its place, with no TAP more or fewer, so neither a
/// chain's prefix nor its TAPs reordered or repeated names a row.
#[test]
fn a_chip_is_found_by_its_whole_chain_in_order_and_by_nothing_else() {
    let found = |chain: &[u32]| chip_by_chain(chain).map(|chip| chip.name);
    assert_eq!(found(&[0x0000_DC25]), Some("ESP32-C6"));
    assert_eq!(found(&[0x0000_3C25, 0x0002_0C25]), Some("ESP32-S31"));
    assert_eq!(found(&[0x0002_0C25, 0x0000_3C25]), None, "the S31's TAPs reversed");
    assert_eq!(found(&[0x0000_DC25, 0x0000_DC25]), None, "the C6's TAP twice");
    assert_eq!(found(&[0x0000_3C25]), None, "the S31's first TAP alone");
    assert_eq!(found(&[0x0002_0C25]), None, "the S31's second TAP alone");
    assert_eq!(found(&[0x0000_3C25, 0x0002_0C25, 0x0000_DC25]), None, "a TAP past the S31's chain");
    assert_eq!(found(&[]), None);
    for chip in CHIPS {
        assert_eq!(chip_by_chain(&idcodes(chip)), Some(chip));
    }
}

/// **A FLASH PIN's REGISTERS ARE AT ITS MANUAL's OFFSETS**: `IO_MUX_GPIOn_REG` at `0x0004 + 4n`
/// from the IO MUX (Register 7.20), `GPIO_FUNCn_OUT_SEL_CFG_REG` at `0x0554 + 4n` from the GPIO
/// matrix (Register 7.16).
#[test]
fn a_flash_pins_registers_are_at_its_manuals_offsets() {
    let pins = ESP32_C6.flash.unwrap().pins;
    assert_eq!(pins.io_mux_register(0), 0x6009_0004);
    assert_eq!(pins.io_mux_register(24), 0x6009_0064);
    assert_eq!(pins.out_sel_register(0), 0x6009_1554);
    assert_eq!(pins.out_sel_register(30), 0x6009_15CC);
}

/// **THE C6 LAYS OUT A PIN's REGISTERS AS ITS MANUAL DOES** (chapter 7): `GPIO_FUNCn_OUT_SEL` 128
/// selects the simple GPIO output (section 7.5.3) and `GPIO_FUNCn_OEN_SEL` is bit 9 (Register
/// 7.16); one group of pins, with `GPIO_OUT_REG`, its set and clear registers, `GPIO_ENABLE_REG`,
/// its set and clear registers and `GPIO_IN_REG` at `0x0004`, `0x0008`, `0x000C`, `0x0020`,
/// `0x0024`, `0x0028` and `0x003C` (Registers 7.1 to 7.6 and 7.8).
#[test]
fn the_c6_lays_out_a_pins_registers_as_its_manual_does() {
    let pins = ESP32_C6.flash.unwrap().pins;
    assert_eq!(pins.layout.simple_output, 128);
    assert_eq!(pins.layout.enable_select, 1 << 9);
    assert_eq!(pins.layout.groups.len(), 1, "one group holds every GPIO of the chip");
    for pin in [0, 24, 25, 30] {
        let bit = pins.bit(pin).unwrap();
        assert_eq!(bit.bit, pin);
        assert_eq!(bit.mask(), 1 << pin);
        assert_eq!(
            [bit.out, bit.out_set(), bit.out_clear(), bit.enable, bit.enable_set(), bit.enable_clear(), bit.input],
            [0x6009_1004, 0x6009_1008, 0x6009_100C, 0x6009_1020, 0x6009_1024, 0x6009_1028, 0x6009_103C],
            "GPIO{pin}"
        );
    }
    assert_eq!(pins.bit(32), None, "no pin past the group");
}

/// A layout with two groups of pins and each pin's IO MUX register at the base + 4n, as on the
/// ESP32-S31.
const TWO_GROUPS: FlashPins = FlashPins {
    io_mux: 0x2058_2000,
    gpio: 0x2058_3000,
    layout: PinLayout {
        io_mux_first: 0,
        out_sel_first: 0x0AF4,
        simple_output: 256,
        enable_select: 1 << 10,
        groups: &[
            PinGroup { out: 0x0004, enable: 0x0034, input: 0x0064 },
            PinGroup { out: 0x0010, enable: 0x0040, input: 0x0068 },
        ],
    },
    cs: 26,
    q: 27,
    wp: 28,
    hd: 30,
    clk: 31,
    d: 32,
};

/// **A PIN PAST THE FIRST 32 IS ITS NUMBER LESS 32 IN THE NEXT GROUP's REGISTERS**, and a pin past
/// every group has no bit: a row whose pins its layout does not reach is found before anything is
/// driven.
#[test]
fn a_pin_past_the_first_32_is_a_bit_of_the_next_groups_registers() {
    let pins = TWO_GROUPS;
    assert_eq!(pins.io_mux_register(0), 0x2058_2000);
    assert_eq!(pins.io_mux_register(26), 0x2058_2068);
    assert_eq!(pins.io_mux_register(32), 0x2058_2080);
    assert_eq!(pins.out_sel_register(26), 0x2058_3B5C);
    assert_eq!(pins.out_sel_register(32), 0x2058_3B74);
    let clock = pins.bit(31).unwrap();
    assert_eq!((clock.out, clock.enable, clock.input, clock.bit), (0x2058_3004, 0x2058_3034, 0x2058_3064, 31));
    assert_eq!(clock.mask(), 0x8000_0000);
    let data_in = pins.bit(32).unwrap();
    assert_eq!((data_in.out, data_in.enable, data_in.input, data_in.bit), (0x2058_3010, 0x2058_3040, 0x2058_3068, 0));
    assert_eq!(
        [data_in.out_set(), data_in.out_clear(), data_in.enable_set(), data_in.enable_clear()],
        [0x2058_3014, 0x2058_3018, 0x2058_3044, 0x2058_3048]
    );
    assert_eq!(pins.bit(63).map(|bit| bit.bit), Some(31));
    assert_eq!(pins.bit(64), None);
    assert_eq!(pins.pin_past_groups(), None);
    assert_eq!(FlashPins { d: 64, ..pins }.pin_past_groups(), Some(64));
    assert_eq!(FlashPins { cs: 70, d: 64, ..pins }.pin_past_groups(), Some(70), "the first in the six's order");
}

/// **EVERY ROW's FLASH PINS LIE IN ITS LAYOUT's GROUPS**: the routine reaches each of them through
/// the GPIO matrix's registers.
#[test]
fn every_rows_flash_pins_lie_in_its_layouts_groups() {
    for chip in CHIPS {
        if let Some(flash) = chip.flash {
            assert_eq!(flash.pins.pin_past_groups(), None, "{}", chip.name);
        }
    }
}

/// **THE SIX FLASH SIGNALS ARE SIX PINS, AND THE CHIP DRIVES ALL BUT THE FLASH's DATA OUTPUT.** A
/// row naming one pin twice would drive two signals from one pin.
#[test]
fn the_flash_signals_are_six_distinct_pins_and_the_chip_drives_all_but_data_out() {
    for (chip, pins) in CHIPS.iter().filter_map(|chip| chip.flash.map(|flash| (chip, flash.pins))) {
        let all = pins.all();
        for (index, pin) in all.iter().enumerate() {
            assert!(!all[index + 1..].contains(pin), "{}: GPIO{pin} carries two flash signals", chip.name);
        }
        let outputs = pins.outputs();
        assert!(!outputs.contains(&pins.q), "{}: the chip does not drive the flash's data output", chip.name);
        for pin in all.iter().filter(|pin| **pin != pins.q) {
            assert!(outputs.contains(pin), "{}: the chip drives GPIO{pin}", chip.name);
        }
    }
}

/// **THE ESP32-C6's REVISION IS WHERE ITS ERRATA PUTS IT**: in `EFUSE_RD_MAC_SPI_SYS_3_REG`, the
/// major number M in bits 23:22 and the minor number X in bits 21:18 (ESP32-C6 Series SoC Errata,
/// version 1.3, section 1.2, Table 1.1). A word holding v1.3 by those positions reads as (1, 3).
#[test]
fn the_c6_revision_is_where_its_errata_puts_it() {
    let field = ESP32_C6.revision;
    assert_eq!(field.register, 0x600B_0800 + 0x50);
    let word: u32 = (1 << 22) | (3 << 18) | (1 << 17) | (1 << 24);
    assert_eq!(field.decode(word), (1, 3));
}

/// **A MAC ADDRESS IS READ MOST SIGNIFICANT BYTE FIRST**, its high 16 bits from bits 15:0 of the
/// high word and the rest from the low word, as the controller's USB serial number gives it; the
/// high word's upper bits are not the MAC's.
#[test]
fn a_mac_address_is_read_most_significant_byte_first() {
    assert_eq!(ESP32_C6.mac(0x0143_DDC8, 0xFFFF_9CCC), [0x9C, 0xCC, 0x01, 0x43, 0xDD, 0xC8]);
}

/// **A ROM's STATUS IS TWO BYTES OR FOUR**, the protocol's two forms; any other length would
/// mis-slice every response that carries a payload.
#[test]
fn a_roms_status_is_two_bytes_or_four() {
    for (chip, rom) in CHIPS.iter().filter_map(|chip| chip.rom_serial.map(|rom| (chip, rom))) {
        assert!(matches!(rom.status_bytes, 2 | 4), "{}: {} status bytes", chip.name, rom.status_bytes);
    }
}

/// **A SPAN HOLDS WHAT LIES WHOLLY INSIDE IT**, up to its last byte and not one past, without
/// wrapping at the top of the address space.
#[test]
fn a_span_holds_what_lies_wholly_inside_it() {
    let span = Span { base: 0x4080_0000, len: 0x8_0000 };
    assert!(span.holds(0x4080_0000, 0x8_0000));
    assert!(span.holds(0x4087_FFFC, 4));
    assert!(!span.holds(0x4087_FFFC, 5));
    assert!(!span.holds(0x407F_FFFC, 8));
    assert!(!span.holds(0xFFFF_FFF0, 0x20));
    assert!(!Span { base: 0xFFFF_0000, len: 0x1_0000 }.holds(0xFFFF_FFF0, 0x20));
}

/// **A DIRECT-BOOT ENTRY IS IN THE FLASH WINDOW, PAST THE TWO WORDS THAT SELECT DIRECT BOOT**, and
/// the window and the RAM a ROM loads into are apart.
#[test]
fn a_direct_boot_entry_is_in_the_flash_window_past_the_two_words() {
    for (chip, boot) in CHIPS.iter().filter_map(|chip| chip.boot.map(|boot| (chip, boot))) {
        if let Some(direct) = boot.direct_boot {
            assert!(boot.flash_window.holds(direct.entry, 4), "{}: the entry {:#x}", chip.name, direct.entry);
            assert!(direct.entry >= boot.flash_window.base + 8, "{}: the entry overlaps the two words", chip.name);
        }
        let (window, sram) = (boot.flash_window, boot.sram);
        assert!(window.base >= sram.base + sram.len || sram.base >= window.base + window.len, "{}: the window and the RAM overlap", chip.name);
    }
}

/// **THE ESP32-C6 BOOTS AS ITS DOCUMENTS AND ITS ROM SAY**: the image at offset 0, its chip ID 13,
/// revisions to v0.99, the window at `0x4200_0000` for 16 MB, the HP SRAM's 512 KB from
/// `0x4080_0000`, direct boot by `0xAEDB_041D` entering at `0x4200_0008`, and the codes an image's
/// header gives the flash clock: 0 for 80 MHz and for 40 MHz, 2 for 20 MHz.
#[test]
fn the_c6_boots_as_its_documents_and_its_rom_say() {
    let boot = ESP32_C6.boot.unwrap();
    assert_eq!((boot.chip_id, boot.flash_offset, boot.max_revision_full, boot.elf_machine), (13, 0, 99, 243));
    assert_eq!(boot.flash_window, Span { base: 0x4200_0000, len: 16 << 20 });
    assert_eq!(boot.sram, Span { base: 0x4080_0000, len: 512 << 10 });
    assert_eq!(boot.direct_boot, Some(DirectBoot { magic: 0xAEDB_041D, entry: 0x4200_0008 }));
    assert_eq!(
        boot.flash_frequencies,
        [FlashFrequency { mhz: 80, code: 0 }, FlashFrequency { mhz: 40, code: 0 }, FlashFrequency { mhz: 20, code: 2 }]
    );
}

/// **THE ESP32-S31 BOOTS AS ITS DOCUMENTS AND ITS ROM SAY**: the image at offset `0x2000`, its chip ID
/// 32, revisions to v0.99, the window at `0x4000_0000` for 256 MB, the HP SRAM's 512 KB from
/// `0x2F00_0000`, no direct boot, and the codes an image's header gives the flash clock: `0xF` for
/// 80 MHz, 0 for 40 MHz and 2 for 20 MHz.
#[test]
fn the_s31_boots_as_its_documents_and_its_rom_say() {
    let boot = ESP32_S31.boot.unwrap();
    assert_eq!(boot, ESP32_S31_BOOT);
    assert_eq!((boot.chip_id, boot.flash_offset, boot.max_revision_full, boot.elf_machine), (32, 0x2000, 99, 243));
    assert_eq!(boot.flash_window, Span { base: 0x4000_0000, len: 256 << 20 });
    assert_eq!(boot.sram, Span { base: 0x2F00_0000, len: 512 << 10 });
    assert_eq!(boot.direct_boot, None);
    assert_eq!(
        boot.flash_frequencies,
        [FlashFrequency { mhz: 80, code: 0xF }, FlashFrequency { mhz: 40, code: 0 }, FlashFrequency { mhz: 20, code: 2 }]
    );
}

/// **EACH FLASH CLOCK A ROW GIVES IS LISTED ONCE, AND EACH CODE FITS THE HEADER's FOUR BITS**, on every
/// row with a boot group. The image builder finds a clock by its MHz, so a second entry for one clock
/// could never be reached, and a code wider than four bits would spill into the bits that give the
/// flash's size.
#[test]
fn each_flash_clock_a_row_gives_is_listed_once_and_its_code_fits_four_bits() {
    for (chip, boot) in CHIPS.iter().filter_map(|chip| chip.boot.map(|boot| (chip, boot))) {
        for (index, frequency) in boot.flash_frequencies.iter().enumerate() {
            assert!(frequency.code <= 0xF, "{}: the code {:#x} for {} MHz", chip.name, frequency.code, frequency.mhz);
            assert!(
                !boot.flash_frequencies[index + 1..].iter().any(|other| other.mhz == frequency.mhz),
                "{}: {} MHz is listed twice",
                chip.name,
                frequency.mhz
            );
        }
    }
}

/// **A ROW WITH DIRECT BOOT BOOTS FROM FLASH OFFSET 0**. The direct-boot layout puts the image's byte k
/// at the window's base plus k, which shows the flash's own byte k only when the image starts at
/// offset 0.
#[test]
fn a_row_with_direct_boot_boots_from_flash_offset_0() {
    for (chip, boot) in CHIPS.iter().filter_map(|chip| chip.boot.map(|boot| (chip, boot))) {
        if boot.direct_boot.is_some() {
            assert_eq!(boot.flash_offset, 0, "{}: direct boot from {:#x}", chip.name, boot.flash_offset);
        }
    }
}

/// **A ROW's ROUTINE RAM LIES INSIDE THE RAM ITS ROM LOADS IMAGES INTO**, on every row that holds both
/// the flash group and the boot group: the flash routines run in the chip's own HP SRAM.
#[test]
fn a_rows_routine_ram_lies_inside_the_ram_its_rom_loads_images_into() {
    for chip in CHIPS {
        if let (Some(flash), Some(boot)) = (chip.flash, chip.boot) {
            let ram = flash.routine_ram;
            assert!(boot.sram.holds(ram.base, ram.len), "{}: {ram:x?} is outside {:x?}", chip.name, boot.sram);
        }
    }
}

/// **THE ESP32-C6's ROW HOLDS EVERY GROUP, EACH WITH THE VALUES IT HAD**: the flash route over JTAG
/// reaches its flash through [`ESP32_C6_FLASH_PINS`] with its routines in 64 KiB from `0x4086_0000`;
/// its ROM boots as [`ESP32_C6_BOOT`] says; and it answers with four status bytes, its flash-write
/// declaration taking the fifth word.
#[test]
fn the_c6_row_holds_every_group_with_the_values_it_had() {
    assert_eq!(ESP32_C6.flash, Some(ESP32_C6_JTAG_FLASH));
    assert_eq!(ESP32_C6_JTAG_FLASH, JtagFlash { pins: ESP32_C6_FLASH_PINS, routine_ram: Span { base: 0x4086_0000, len: 0x1_0000 } });
    assert_eq!(ESP32_C6.boot, Some(ESP32_C6_BOOT));
    assert_eq!(ESP32_C6.rom_serial, Some(RomSerial { status_bytes: 4, flash_begin_takes_fifth_word: true }));
}

/// **A REVISION FIELD LIES INSIDE ITS REGISTER**, each number at least one bit wide.
#[test]
fn a_revision_field_lies_inside_its_register() {
    for chip in CHIPS {
        for (shift, width) in [chip.revision.major, chip.revision.minor] {
            assert!(width >= 1 && u32::from(shift) + u32::from(width) <= 32, "{}: bits {shift}+{width}", chip.name);
        }
    }
}

/// **THE ESP32-C6's TIMER GROUPS ARE CLOCKED AND RESET WHERE ITS MANUAL PUTS THE BITS**: in the PCR
/// registers from `0x6009_6000`, `PCR_TGn_CLK_EN` in bit 0 and `PCR_TGn_RST_EN` in bit 1 of
/// `PCR_TIMERGROUPn_CONF_REG` (`0x003C`, `0x0048`), and `PCR_TGn_WDT_CLK_EN` in bit 22 of
/// `PCR_TIMERGROUPn_WDT_CLK_CONF_REG` (`0x0044`, `0x0050`): Registers 8.14, 8.16, 8.17 and 8.19.
#[test]
fn the_c6_timer_groups_are_clocked_and_reset_where_its_manual_puts_the_bits() {
    const PCR: u32 = 0x6009_6000;
    let [first, second] = ESP32_C6.watchdogs.timer_groups;
    let bits = |group: TimerGroup| [group.registers_clock, group.reset, group.watchdog_clock];
    assert_eq!(first.base, 0x6000_8000);
    assert_eq!(
        bits(first),
        [
            RegisterBit { register: PCR + 0x3C, bit: 0 },
            RegisterBit { register: PCR + 0x3C, bit: 1 },
            RegisterBit { register: PCR + 0x44, bit: 22 }
        ]
    );
    assert_eq!(second.base, 0x6000_9000);
    assert_eq!(
        bits(second),
        [
            RegisterBit { register: PCR + 0x48, bit: 0 },
            RegisterBit { register: PCR + 0x48, bit: 1 },
            RegisterBit { register: PCR + 0x50, bit: 22 }
        ]
    );
}

/// **THE ESP32-S31 IS NAMED WHERE ITS DOCUMENTS AND ITS PART PUT ITS FACTS**: its chain of two TAPs,
/// `0x0000_3C25` nearest TDO and then `0x0002_0C25`, each with a 5-bit instruction register, its HP
/// harts' Debug Module behind the second; its MAC address in the words at `0x0050` and `0x0054` of the
/// eFuse controller at `0x2071_5000` (Table 5.3-2); its revision in `EFUSE_RD_MAC_SYS3_REG` at
/// `0x005C`, M in bits 23:22 and X in bits 21:18 (ESP32-S31 Series SoC Errata, version 0.2, Table
/// 1.1), so that a word holding v1.3 by those positions reads as (1, 3); and its hart halted after a
/// reset at `0x2F80_0000`, the first word of its ROM (Table 5.3-1).
#[test]
fn the_s31_is_named_where_its_documents_and_its_part_put_its_facts() {
    const EFUSE: u32 = 0x2071_5000;
    assert_eq!(ESP32_S31.name, "ESP32-S31");
    assert_eq!(ESP32_S31.chain, [ChainTap { idcode: 0x0000_3C25, ir_len: 5 }, ChainTap { idcode: 0x0002_0C25, ir_len: 5 }]);
    assert_eq!(ESP32_S31.debug_tap, 1);
    assert_eq!((ESP32_S31.mac_low, ESP32_S31.mac_high), (EFUSE + 0x50, EFUSE + 0x54));
    assert_eq!(ESP32_S31.revision, RevisionField { register: EFUSE + 0x5C, major: (22, 2), minor: (18, 4) });
    assert_eq!(ESP32_S31.revision.decode((1 << 22) | (3 << 18) | (1 << 17) | (1 << 24)), (1, 3));
    assert_eq!(ESP32_S31.reset_vector, 0x2F80_0000);
    assert_eq!(ESP32_S31.watchdogs, ESP32_S31_WATCHDOGS);
}

/// **THE ESP32-S31's ROW HOLDS ALL THREE GROUPS A ROUTE NEEDS**: what the flash route over JTAG
/// reaches its flash with, how its ROM boots an image, and how its ROM speaks the serial download
/// protocol. Its ROM ends every answer with four status bytes, as the ESP32-C6's does, and accepts a
/// flash write's declaration with the fifth argument word that Espressif's serial protocol document
/// gives for this chip.
#[test]
fn the_s31_row_holds_the_jtag_flash_boot_and_serial_groups() {
    assert_eq!(
        (ESP32_S31.flash, ESP32_S31.boot, ESP32_S31.rom_serial),
        (
            Some(ESP32_S31_JTAG_FLASH),
            Some(ESP32_S31_BOOT),
            Some(RomSerial { status_bytes: 4, flash_begin_takes_fifth_word: true })
        )
    );
}

/// **THE ESP32-S31's FLASH PINS ARE WHERE ITS DATASHEET AND ITS PART PUT THEM**: chip select GPIO26,
/// data out GPIO27, write protect GPIO28, hold GPIO30, the clock GPIO31 and data in GPIO32 (its
/// datasheet's Table 2-3), with its IO MUX at `0x2058_2000` and its GPIO matrix at `0x2058_3000` (its
/// manual's Table 5.3-2). A pin's IO MUX register is at the base + 4n and its output selection
/// register at `0x0AF4 + 4n`; GPIO26 is bit 26 of the first group's registers and GPIO32 bit 0 of the
/// second's.
#[test]
fn the_s31_flash_pins_are_where_its_datasheet_and_its_part_put_them() {
    let pins = ESP32_S31_JTAG_FLASH.pins;
    assert_eq!((pins.cs, pins.q, pins.wp, pins.hd, pins.clk, pins.d), (26, 27, 28, 30, 31, 32));
    assert_eq!((pins.io_mux, pins.gpio), (0x2058_2000, 0x2058_3000));
    assert_eq!(pins.io_mux_register(26), 0x2058_2068);
    assert_eq!(pins.io_mux_register(32), 0x2058_2080);
    assert_eq!(pins.out_sel_register(26), 0x2058_3000 + 0x0AF4 + 4 * 26);
    assert_eq!((pins.layout.simple_output, pins.layout.enable_select), (0x100, 1 << 10));
    let first = pins.bit(26).unwrap();
    assert_eq!((first.out, first.enable, first.input, first.bit), (0x2058_3004, 0x2058_3034, 0x2058_3064, 26));
    let second = pins.bit(32).unwrap();
    assert_eq!((second.out, second.enable, second.input, second.bit), (0x2058_3010, 0x2058_3040, 0x2058_3068, 0));
}

/// **THE ESP32-S31's FLASH GROUP HOLDS TOGETHER**: every flash pin lies in one of its layout's groups,
/// and no register of one group (its output, output enable and input registers, and their set and
/// clear registers) is a register of another. Its routines' RAM is checked against its boot group's
/// HP SRAM with every other row's.
#[test]
fn the_s31_flash_group_holds_together() {
    let flash = ESP32_S31_JTAG_FLASH;
    assert_eq!(flash.pins.pin_past_groups(), None);
    let mut groups: Vec<[u32; 7]> = Vec::new();
    for pin in flash.pins.all() {
        let bit = flash.pins.bit(pin).unwrap();
        let registers =
            [bit.out, bit.out_set(), bit.out_clear(), bit.enable, bit.enable_set(), bit.enable_clear(), bit.input];
        if !groups.contains(&registers) {
            groups.push(registers);
        }
    }
    assert_eq!(groups.len(), 2, "the flash pins lie in two groups: {groups:x?}");
    let all: Vec<u32> = groups.iter().flatten().copied().collect();
    for (index, register) in all.iter().enumerate() {
        assert!(!all[index + 1..].contains(register), "{register:#x} is a register of two groups: {groups:x?}");
    }
}

/// **THE ESP32-S31's TIMER GROUPS ARE AT ITS MANUAL's BASES, EACH CLOCKED AND RESET BY ONE CONTROL
/// WORD**: timer group 0 at `0x2058_0000` and timer group 1 at `0x2058_1000`, the RTC watchdog at
/// `0x2080_1000` (Table 5.3-2), and each group's registers' clock, reset and watchdog clock in bits 0,
/// 1 and 11 of its word in the HP clock and reset block from `0x2058_7000`: the word at `0x0114` for
/// timer group 0, at `0x011C` for timer group 1.
#[test]
fn the_s31_timer_groups_are_at_its_manuals_bases_each_clocked_and_reset_by_one_control_word() {
    const HP_CLKRST: u32 = 0x2058_7000;
    let bits = |group: TimerGroup| [group.registers_clock, group.reset, group.watchdog_clock];
    let word = |register: u32| [RegisterBit { register, bit: 0 }, RegisterBit { register, bit: 1 }, RegisterBit { register, bit: 11 }];
    let [first, second] = ESP32_S31_WATCHDOGS.timer_groups;
    assert_eq!((first.base, bits(first)), (0x2058_0000, word(HP_CLKRST + 0x114)));
    assert_eq!((second.base, bits(second)), (0x2058_1000, word(HP_CLKRST + 0x11C)));
    assert_eq!(ESP32_S31_WATCHDOGS.rtc, 0x2080_1000);
}

/// **A REGISTER BIT IS ONE BIT OF ITS WORD**, counted from 0 at the least significant.
#[test]
fn a_register_bit_is_one_bit_of_its_word() {
    let bit = RegisterBit { register: 0x6009_6044, bit: 22 };
    assert_eq!(bit.mask(), 0x0040_0000);
    assert!(bit.is_set(0x0040_0000));
    assert!(bit.is_set(u32::MAX));
    assert!(!bit.is_set(!0x0040_0000));
    assert!(RegisterBit { register: 0, bit: 0 }.is_set(1));
    assert!(RegisterBit { register: 0, bit: 31 }.is_set(0x8000_0000));
}

/// **A TIMER GROUP's THREE CONTROL BITS ARE THREE BITS OF THEIR WORDS**: each inside a word, and none
/// two where they share a register, so that setting one never sets another.
#[test]
fn a_timer_groups_three_control_bits_are_three_bits_of_their_words() {
    for chip in CHIPS {
        for group in chip.watchdogs.timer_groups {
            let bits = [group.registers_clock, group.reset, group.watchdog_clock];
            for (index, bit) in bits.iter().enumerate() {
                assert!(bit.bit < 32, "{}: bit {} of {:#010x}", chip.name, bit.bit, bit.register);
                for other in &bits[index + 1..] {
                    assert_ne!(bit, other, "{}: one bit named twice in the group at {:#010x}", chip.name, group.base);
                }
            }
        }
    }
}

/// **A MAC ADDRESS READS AS THE CONTROLLER's USB SERIAL NUMBER GIVES IT, AND BACK**: six bytes in
/// upper-case hexadecimal separated by colons. A serial number in either case is that address, and
/// anything else is no address: a field of another width, a seventh field, a missing one, or a byte
/// that is not two hexadecimal digits.
#[test]
fn a_mac_address_reads_as_the_usb_serial_number_gives_it_and_back() {
    let mac = Mac([0x9C, 0xCC, 0x01, 0x43, 0xDD, 0xC8]);
    assert_eq!(format!("{mac}"), "9C:CC:01:43:DD:C8");
    assert_eq!(mac.value(), 0x9CCC_0143_DDC8);
    assert_eq!(Mac::from_usb_serial("9C:CC:01:43:DD:C8"), Some(mac));
    assert_eq!(Mac::from_usb_serial("9c:cc:01:43:dd:c8"), Some(mac));
    for not_one in ["", "9C:CC:01:43:DD", "9C:CC:01:43:DD:C8:00", "9C:CC:01:43:DD:C", "9C:CC:01:43:DD:C80", "9C:CC:01:43:DD:G8", "9C:CC:01:43:DD:+8", "9CCC0143DDC8", "9C-CC-01-43-DD-C8"] {
        assert_eq!(Mac::from_usb_serial(not_one), None, "{not_one:?}");
    }
}

/// **THE ESP32-S31 RUNS A PROGRAM IN PLACE THROUGH A FIRST STAGE, AND ITS ROW SAYS HOW**: the program
/// starts at flash offset `0x3000`, and the ROM loads the first stage at `0x2F06_A2B0`. The MMU's
/// index, content and page-size registers are at `0x2050_0380`, `0x2050_037C` and `0x2050_0384`; its
/// pages are 64 KiB (code 2 in bits 4:3), it has 1024 entries, and bit 12 marks an entry valid. The
/// cache's invalidate takes its caches, address and size at `0x2C00_00A0` to `0x2C00_00A8`, starts at
/// bit 0 of `0x2C00_009C` and is done at bit 4. The ROM leaves an image the HP SRAM up to its own
/// stack at `0x2F07_AFB0`.
#[test]
fn the_s31_starts_a_program_in_place_through_our_first_stage() {
    let boot = ESP32_S31.boot.unwrap();
    assert_eq!(boot.image_ram, Span { base: 0x2F00_0000, len: 0x7_AFB0 });
    assert_eq!(boot.direct_boot, None);
    let mmu = FlashMmu {
        index: 0x2050_0380,
        content: 0x2050_037C,
        page_size_register: 0x2050_0384,
        page_size_field: (3, 2),
        page_size_code: 2,
        page_size: 0x1_0000,
        entries: 1024,
        valid: 1 << 12,
    };
    let invalidate = CacheInvalidate {
        control: 0x2C00_009C,
        map: 0x2C00_00A0,
        address: 0x2C00_00A4,
        size: 0x2C00_00A8,
        every_cache: 0x13,
        start: 1,
        done: 1 << 4,
    };
    let stage = FirstStage { program_offset: 0x3000, load_address: 0x2F06_A2B0, magic: 0xAEDB_041D, mmu, invalidate };
    assert_eq!(boot.first_stage, Some(stage));
}

/// **THE ESP32-C6's ROM STARTS A PROGRAM IN PLACE ITSELF**, so its row holds no first stage. Its ROM
/// leaves an image the HP SRAM up to its own stack at `0x4087_C610`.
#[test]
fn the_c6s_rom_starts_a_program_in_place_itself() {
    let boot = ESP32_C6.boot.unwrap();
    assert_eq!(boot.image_ram, Span { base: 0x4080_0000, len: 0x7_C610 });
    assert_eq!(boot.first_stage, None);
    assert!(boot.direct_boot.is_some());
}

/// **EVERY ROW's IMAGE RAM LIES IN ITS SRAM, AND EVERY ROW STARTS A PROGRAM IN PLACE IN ONE WAY AT
/// MOST**: through the ROM's direct boot or through a first stage, never both.
#[test]
fn every_rows_image_ram_lies_in_its_sram_and_it_starts_a_program_in_one_way_at_most() {
    for chip in CHIPS {
        let Some(boot) = chip.boot else { continue };
        assert!(boot.sram.holds(boot.image_ram.base, boot.image_ram.len), "{}", chip.name);
        assert!(boot.direct_boot.is_none() || boot.first_stage.is_none(), "{}", chip.name);
    }
}

/// **EVERY FIRST STAGE FITS ITS ROW**: the program starts on a 4 KiB sector past the offset the ROM
/// boots from; the first stage loads on a word, inside the RAM the ROM leaves an image; the MMU's map
/// lies inside the window; a page number written into an entry stays below the valid bit; the
/// page-size code fits its field; and the invalidate's start and done bits are two single bits.
#[test]
fn every_first_stage_fits_its_row() {
    for chip in CHIPS {
        let Some(boot) = chip.boot else { continue };
        let Some(stage) = boot.first_stage else { continue };
        let name = chip.name;
        assert!(stage.program_offset.is_multiple_of(0x1000) && stage.program_offset > boot.flash_offset, "{name}");
        assert!(stage.load_address.is_multiple_of(4) && boot.image_ram.holds(stage.load_address, 4), "{name}");
        let mmu = stage.mmu;
        assert!(mmu.page_size.is_power_of_two(), "{name}");
        assert!(u64::from(mmu.entries) * u64::from(mmu.page_size) <= u64::from(boot.flash_window.len), "{name}");
        assert!(mmu.valid.is_power_of_two() && mmu.valid >= mmu.entries.next_power_of_two(), "{name}");
        let (_, width) = mmu.page_size_field;
        assert!(mmu.page_size_code < (1 << width), "{name}");
        let invalidate = stage.invalidate;
        assert!(invalidate.start.is_power_of_two() && invalidate.done.is_power_of_two(), "{name}");
        assert_ne!(invalidate.start, invalidate.done, "{name}");
    }
}

/// **THE ESP32-C6's HARTS IMPLEMENT RV32IMAC AND NO MORE** (the ESP32-C6 Series Datasheet, section
/// 4.1.1.1), so a listing of its code reads no instruction of another extension.
#[test]
fn the_c6s_harts_implement_rv32imac_and_no_more() {
    assert_eq!(
        ESP32_C6.extensions,
        Extensions { f: false, zcb: false, zcmp: false, zcmt: false, zba: false, zbb: false, zbc: false, zbs: false }
    );
}

/// **THE ESP32-S31's HARTS IMPLEMENT F, Zcb, Zcmp AND Zcmt, AND Zba, Zbb AND Zbs.** Its datasheet's
/// section 4.1.1.1 names RV32IMAFC, the Zc extensions Zcb, Zcmp and Zcmt, and "Zb extensions" without
/// saying which. The hart's `misa` sets B, which is Zba, Zbb and Zbs together. Zbc is not part of B
/// and no document names it, so a listing reads its instructions as data.
#[test]
fn the_s31s_harts_implement_f_zcb_zcmp_zcmt_zba_zbb_and_zbs_and_not_zbc() {
    assert_eq!(
        ESP32_S31.extensions,
        Extensions { f: true, zcb: true, zcmp: true, zcmt: true, zba: true, zbb: true, zbc: false, zbs: true }
    );
}

/// **EACH ROW's EXTENSIONS AGREE WITH THE `misa` ITS HART ANSWERED.** The hart is a 32-bit one with I,
/// M, A and C, which every listing reads. A row has F where `misa` sets F, and Zba, Zbb and Zbs together
/// where it sets B (the RISC-V Privileged Architecture, section 3.1.1; B is the RISC-V Unprivileged ISA's
/// Chapter 29, version 20250508). A row has Zcmp or Zcmt only for a hart without D, because a hart with
/// D stores a double with the same compressed encodings.
#[test]
fn each_rows_extensions_agree_with_the_misa_its_hart_answered() {
    let letter = |letter: u8| 1u32 << (letter - b'A');
    for (name, misa) in [("ESP32-C6", 0x4090_3105_u32), ("ESP32-S31", 0x4094_3127)] {
        let chip = CHIPS.iter().find(|chip| chip.name == name).unwrap_or_else(|| panic!("{name} has a row"));
        let extensions = chip.extensions;
        assert_eq!(misa >> 30, 1, "{name}: a 32-bit hart");
        let base = letter(b'I') | letter(b'M') | letter(b'A') | letter(b'C');
        assert_eq!(misa & base, base, "{name}: I, M, A and C");
        assert_eq!(extensions.f, misa & letter(b'F') != 0, "{name}: F");
        assert_eq!(extensions.zba && extensions.zbb && extensions.zbs, misa & letter(b'B') != 0, "{name}: B");
        assert!(!(extensions.zcmp || extensions.zcmt) || misa & letter(b'D') == 0, "{name}: Zcmp or Zcmt with D");
    }
}
